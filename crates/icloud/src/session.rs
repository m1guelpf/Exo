//! A signed-in IMAP session (RFC 3501): one connection, one command at a time.

use std::collections::HashSet;
use std::sync::Arc;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use jiff::Timestamp;

use crate::endpoints::{Security, Server};
use crate::error::Error;
use crate::names;
use crate::net::{CHUNK, Stream};
use crate::structure::{self, Part};
use crate::wire::{self, Value};

/// The flags every IMAP server keeps, `\Recent` aside.
pub const SYSTEM_FLAGS: [&str; 5] = ["\\Seen", "\\Answered", "\\Flagged", "\\Deleted", "\\Draft"];

/// Told how many of how many bytes have moved.
pub type Progress = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// A command being written: its text, with the strings that need it sent as literals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Command {
    /// The text before each literal, with the literal.
    literals: Vec<(String, Vec<u8>)>,
    /// The text after the last one.
    tail: String,
}

impl Command {
    /// A command starting with `text`, sent as it is.
    #[must_use]
    pub fn new(text: &str) -> Self {
        Self::default().raw(text)
    }

    /// Adds `text` as it is.
    #[must_use]
    pub fn raw(mut self, text: &str) -> Self {
        self.tail.push_str(text);
        self
    }

    /// Adds `value` as a string: quoted when that can carry it, a literal otherwise.
    #[must_use]
    pub fn string(mut self, value: &str) -> Self {
        let quotable = value.len() <= 1000
            && value
                .bytes()
                .all(|byte| byte.is_ascii() && !byte.is_ascii_control());
        if quotable {
            self.tail.push('"');
            for character in value.chars() {
                if matches!(character, '"' | '\\') {
                    self.tail.push('\\');
                }
                self.tail.push(character);
            }
            self.tail.push('"');
            self
        } else {
            self.literal(value.as_bytes().to_vec())
        }
    }

    /// Adds `bytes` as a literal.
    #[must_use]
    pub fn literal(mut self, bytes: Vec<u8>) -> Self {
        let before = std::mem::take(&mut self.tail);
        self.literals.push((before, bytes));
        self
    }

    /// Adds everything `other` says.
    #[must_use]
    pub fn then(mut self, other: Self) -> Self {
        for (before, bytes) in other.literals {
            self = self.raw(&before).literal(bytes);
        }
        self.raw(&other.tail)
    }

    /// Whether it says nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.literals.is_empty() && self.tail.is_empty()
    }

    /// Whether every string in it is ASCII, so that a search needs no `CHARSET`.
    #[must_use]
    pub fn is_ascii(&self) -> bool {
        self.literals.iter().all(|(_, bytes)| bytes.is_ascii())
    }

    /// The command as text, literals quoted in place, for logs and tests.
    #[must_use]
    pub fn shown(&self) -> String {
        let mut shown = String::new();
        for (before, bytes) in &self.literals {
            shown.push_str(before);
            shown.push('"');
            shown.push_str(&String::from_utf8_lossy(bytes));
            shown.push('"');
        }
        shown + &self.tail
    }
}

/// A folder of the mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// Its name as the server has it, which every command takes.
    pub name: String,
    /// Its name as people read it, its parents' included.
    pub title: String,
    /// What separates its parents' names from its own.
    pub delimiter: Option<char>,
    /// Its attributes (`\Sent`, `\Noselect`).
    pub attributes: Vec<String>,
}

impl Folder {
    /// Whether it has `attribute`, in any case.
    #[must_use]
    pub fn has(&self, attribute: &str) -> bool {
        self.attributes
            .iter()
            .any(|has| has.eq_ignore_ascii_case(attribute))
    }
}

/// A folder's counters (`STATUS`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Status {
    /// How many messages it holds.
    pub messages: u32,
    /// How many of them are unread.
    pub unseen: u32,
    /// The UID its next message gets at the earliest.
    pub uid_next: u32,
    /// Changes when the folder's UIDs start over.
    pub uid_validity: u32,
    /// Grows with every change to the folder, on servers with `CONDSTORE`.
    pub highest_modseq: Option<u64>,
}

/// What selecting a folder said about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selected {
    /// How many messages it holds.
    pub messages: u32,
    /// Changes when the folder's UIDs start over.
    pub uid_validity: u32,
    /// The UID its next message gets at the earliest, when the server says.
    pub uid_next: Option<u32>,
    /// Grows with every change to the folder, on servers with `CONDSTORE`.
    pub highest_modseq: Option<u64>,
    /// The server keeps any keyword given to a message, not only [`SYSTEM_FLAGS`].
    pub keywords: bool,
}

/// What a `FETCH` said about a message. Only what was asked for is there.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Fetched {
    /// The message's UID in the selected folder.
    pub uid: u32,
    /// Its flags and keywords.
    pub flags: Option<Vec<String>>,
    /// When the mailbox received it.
    pub date: Option<Timestamp>,
    /// Its size in bytes.
    pub size: Option<u32>,
    /// Its parts.
    pub parts: Option<Vec<Part>>,
    /// The sections asked for, by name (`HEADER`, `1.2`).
    sections: Vec<(String, Vec<u8>)>,
}

impl Fetched {
    /// The bytes of `section` (`1.2`, `HEADER`, or nothing for the whole message). A header asked
    /// for by its fields is `HEADER.FIELDS`.
    #[must_use]
    pub fn section(&self, section: &str) -> Option<&[u8]> {
        self.sections
            .iter()
            .find(|(name, _)| name == section)
            .map(|(_, bytes)| bytes.as_slice())
    }
}

/// Where a message that was copied, moved or added is now, when the server says (`UIDPLUS`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Placed(pub Vec<(u32, u32)>);

impl Placed {
    /// Where the message that was `uid` is. An added message was 0.
    #[must_use]
    pub fn of(&self, uid: u32) -> Option<u32> {
        self.0
            .iter()
            .find(|(from, _)| *from == uid)
            .map(|(_, to)| *to)
    }
}

/// A connection to the mailbox.
pub struct Session {
    stream: Stream,
    tag: u32,
    capabilities: HashSet<String>,
    /// The folder selected, and what selecting it said.
    selected: Option<(String, Selected)>,
    /// A command is under way. Still set when the next one starts, it means the last was dropped
    /// halfway, so the session can't be used any more.
    busy: bool,
}

/// A command's outcome.
struct Answer {
    /// The untagged responses, without their `*`.
    untagged: Vec<Vec<Value>>,
    /// The tagged response's code (`APPENDUID 1 2`).
    code: Vec<Value>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("selected", &self.selected)
            .field("busy", &self.busy)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Connects to `server` and reads its greeting.
    ///
    /// # Errors
    /// When the server can't be reached, or turns the connection away.
    pub async fn connect(server: &Server) -> Result<Self, Error> {
        let stream = Stream::connect(server).await?;
        let mut session = Self {
            stream,
            tag: 0,
            capabilities: HashSet::new(),
            selected: None,
            busy: false,
        };
        let greeting = session.response(None).await?;
        if !greeting.get(1).is_some_and(|word| word.is("OK")) {
            return Err(Error::Closed(words(greeting.get(1..).unwrap_or_default())));
        }
        if server.security == Security::StartTls {
            session.run("STARTTLS", Command::new("STARTTLS")).await?;
            session.stream = session.stream.secure(&server.host).await?;
        }
        Ok(session)
    }

    /// Signs in with `user` and `password`, and reads what the server can do.
    ///
    /// # Errors
    /// [`Error::Unauthorized`] when they're refused.
    pub async fn sign_in(&mut self, user: &str, password: &str) -> Result<(), Error> {
        self.read_capabilities().await?;
        let refused = |error| match error {
            // Too many sessions or an outage, which says nothing about the password.
            Error::Refused { code, text, .. }
                if !matches!(
                    code.as_deref(),
                    Some("UNAVAILABLE" | "INUSE" | "LIMIT" | "SERVERBUG" | "CONTACTADMIN")
                ) =>
            {
                Error::Unauthorized(text)
            }
            error => error,
        };
        if self.can("AUTH=PLAIN") && self.can("SASL-IR") {
            let secret = BASE64_STANDARD.encode(format!("\0{user}\0{password}"));
            let command = Command::new("AUTHENTICATE PLAIN ").raw(&secret);
            self.run("AUTHENTICATE", command).await.map_err(refused)?;
        } else {
            let command = Command::new("LOGIN ")
                .string(user)
                .raw(" ")
                .string(password);
            self.run("LOGIN", command).await.map_err(refused)?;
        }
        // What it offers changes once signed in.
        self.read_capabilities().await
    }

    async fn read_capabilities(&mut self) -> Result<(), Error> {
        let answer = self.run("CAPABILITY", Command::new("CAPABILITY")).await?;
        self.capabilities = answer
            .untagged
            .iter()
            .filter(|response| response.first().is_some_and(|word| word.is("CAPABILITY")))
            .flat_map(|response| response[1..].iter().filter_map(Value::text))
            .map(|capability| capability.to_ascii_uppercase())
            .collect();
        Ok(())
    }

    /// Whether the server offers `capability`, given in capitals.
    #[must_use]
    pub fn can(&self, capability: &str) -> bool {
        self.capabilities.contains(capability)
    }

    /// Whether the session is good for another command.
    #[must_use]
    pub fn is_usable(&self) -> bool {
        !self.busy
    }

    /// Asks for nothing, to see whether the server still answers.
    ///
    /// # Errors
    /// When it doesn't.
    pub async fn noop(&mut self) -> Result<(), Error> {
        self.run("NOOP", Command::new("NOOP")).await.map(drop)
    }

    /// The mailbox's folders.
    ///
    /// # Errors
    /// When the server can't be reached or refuses.
    pub async fn folders(&mut self) -> Result<Vec<Folder>, Error> {
        let command = if self.can("SPECIAL-USE") && self.can("LIST-EXTENDED") {
            r#"LIST "" "*" RETURN (SPECIAL-USE)"#
        } else {
            r#"LIST "" "*""#
        };
        let answer = self.run("LIST", Command::new(command)).await?;
        Ok(answer
            .untagged
            .iter()
            .filter(|response| response.first().is_some_and(|word| word.is("LIST")))
            .filter_map(|response| {
                let name = response.get(3)?.text()?;
                Some(Folder {
                    title: names::decode(&name),
                    name,
                    delimiter: response.get(2)?.text().and_then(|text| text.chars().next()),
                    attributes: strings(response.get(1)?),
                })
            })
            .collect())
    }

    /// The counters of each of `folders`, asked for at once. A folder the server won't count is
    /// `None`.
    ///
    /// # Errors
    /// When the server can't be reached.
    pub async fn statuses(&mut self, folders: &[String]) -> Result<Vec<Option<Status>>, Error> {
        let mut items = "MESSAGES UNSEEN UIDNEXT UIDVALIDITY".to_owned();
        if self.can("CONDSTORE") {
            items.push_str(" HIGHESTMODSEQ");
        }
        self.start()?;
        let mut tags = Vec::with_capacity(folders.len());
        let mut early = Vec::with_capacity(folders.len());
        for folder in folders {
            let command = Command::new("STATUS ")
                .string(folder)
                .raw(&format!(" ({items})"));
            let tag = self.next_tag();
            // Only a name that needs a literal waits for the server here.
            let waits = !command.literals.is_empty();
            if waits {
                // Nothing may be on its way when the server is asked to take a literal.
                while early.len() < tags.len() {
                    let tag: &String = &tags[early.len()];
                    early.push(self.finish("STATUS", tag).await);
                }
            }
            match self.send("STATUS", &tag, command).await {
                Ok(()) => tags.push(tag),
                Err(error @ Error::Refused { .. }) => {
                    tags.push(tag);
                    early.push(Err(error));
                }
                Err(error) => return Err(error),
            }
        }
        while early.len() < tags.len() {
            let tag = &tags[early.len()];
            early.push(self.finish("STATUS", tag).await);
        }
        let mut statuses = Vec::with_capacity(folders.len());
        for answer in early {
            statuses.push(match answer {
                Ok(answer) => answer.untagged.iter().find_map(|response| status(response)),
                Err(Error::Refused { text, .. }) => {
                    log::debug!("a folder can't be counted: {text}");
                    None
                }
                Err(error) => return Err(error),
            });
        }
        self.busy = false;
        Ok(statuses)
    }

    /// Selects `folder`, reading it as it is now.
    ///
    /// # Errors
    /// [`Error::Refused`] when there's no such folder.
    pub async fn select(&mut self, folder: &str) -> Result<Selected, Error> {
        self.selected = None;
        let mut command = Command::new("SELECT ").string(folder);
        if self.can("CONDSTORE") {
            command = command.raw(" (CONDSTORE)");
        }
        let answer = self.run("SELECT", command).await?;
        let mut selected = Selected::default();
        for response in &answer.untagged {
            if response.get(1).is_some_and(|word| word.is("EXISTS")) {
                selected.messages = response[0].number().unwrap_or_default();
                continue;
            }
            let Some(code) = code(response.get(1)) else {
                continue;
            };
            let number = code.get(1);
            match code.first().and_then(Value::text).as_deref() {
                Some("UIDVALIDITY") => {
                    selected.uid_validity = number.and_then(Value::number).unwrap_or_default();
                }
                Some("UIDNEXT") => selected.uid_next = number.and_then(Value::number),
                Some("HIGHESTMODSEQ") => selected.highest_modseq = number.and_then(Value::number),
                Some("PERMANENTFLAGS") => {
                    selected.keywords = number.is_some_and(|flags| {
                        flags
                            .list()
                            .is_some_and(|flags| flags.iter().any(|flag| flag.is("\\*")))
                    });
                }
                _ => {}
            }
        }
        self.selected = Some((folder.to_owned(), selected.clone()));
        Ok(selected)
    }

    /// Has `folder` selected, whenever it was read. UIDs are good for as long as the folder's
    /// `uid_validity` is.
    ///
    /// # Errors
    /// [`Error::Refused`] when there's no such folder.
    pub async fn open(&mut self, folder: &str) -> Result<Selected, Error> {
        match &self.selected {
            Some((name, selected)) if name == folder => Ok(selected.clone()),
            _ => self.select(folder).await,
        }
    }

    /// Fetches `items` (`UID FLAGS`) of the messages `uids` ([`uid_set`]) of the selected
    /// folder, or only those that changed since `since` (a [`Selected::highest_modseq`]).
    ///
    /// # Errors
    /// When the server can't be reached or refuses.
    pub async fn fetch(
        &mut self,
        uids: &str,
        items: &str,
        since: Option<u64>,
    ) -> Result<Vec<Fetched>, Error> {
        self.fetch_with(uids, items, since, None).await
    }

    /// [`fetch`](Self::fetch), telling `progress` how much of a big section has arrived.
    ///
    /// # Errors
    /// When the server can't be reached or refuses.
    pub async fn fetch_with(
        &mut self,
        uids: &str,
        items: &str,
        since: Option<u64>,
        progress: Option<&Progress>,
    ) -> Result<Vec<Fetched>, Error> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let mut command = Command::new(&format!("UID FETCH {uids} ({items})"));
        if let Some(since) = since {
            command = command.raw(&format!(" (CHANGEDSINCE {since})"));
        }
        let answer = self.run_with("FETCH", command, progress).await?;
        Ok(answer.untagged.into_iter().filter_map(fetched).collect())
    }

    /// The UIDs of the selected folder's messages that match `criteria`.
    ///
    /// # Errors
    /// When the server can't be reached or refuses the search.
    pub async fn search(&mut self, criteria: Command) -> Result<Vec<u32>, Error> {
        let command = Command::new(if criteria.is_ascii() {
            "UID SEARCH "
        } else {
            "UID SEARCH CHARSET UTF-8 "
        })
        .then(criteria);
        let answer = self.run("SEARCH", command).await?;
        Ok(answer
            .untagged
            .iter()
            .filter(|response| response.first().is_some_and(|word| word.is("SEARCH")))
            .flat_map(|response| response[1..].iter().filter_map(Value::number))
            .collect())
    }

    /// Gives messages `uids` of the selected folder `flags`, or takes them away.
    ///
    /// # Errors
    /// When the server can't be reached or refuses.
    pub async fn store(&mut self, uids: &str, add: bool, flags: &[&str]) -> Result<(), Error> {
        if uids.is_empty() || flags.is_empty() {
            return Ok(());
        }
        let sign = if add { '+' } else { '-' };
        let command = format!("UID STORE {uids} {sign}FLAGS.SILENT ({})", flags.join(" "));
        self.run("STORE", Command::new(&command)).await.map(drop)
    }

    /// Moves messages `uids` of the selected folder to `folder`.
    ///
    /// # Errors
    /// [`Error::Refused`] when there's no such folder.
    pub async fn relocate(&mut self, uids: &str, folder: &str) -> Result<Placed, Error> {
        if uids.is_empty() {
            return Ok(Placed::default());
        }
        let command = |verb: &str| Command::new(&format!("UID {verb} {uids} ")).string(folder);
        if self.can("MOVE") {
            let answer = self.run("MOVE", command("MOVE")).await?;
            return Ok(placed(&answer));
        }
        let answer = self.run("COPY", command("COPY")).await?;
        self.expunge(uids).await?;
        Ok(placed(&answer))
    }

    /// Deletes messages `uids` of the selected folder for good.
    ///
    /// # Errors
    /// When the server can't be reached or refuses.
    pub async fn expunge(&mut self, uids: &str) -> Result<(), Error> {
        if uids.is_empty() {
            return Ok(());
        }
        self.store(uids, true, &["\\Deleted"]).await?;
        if self.can("UIDPLUS") {
            let command = Command::new(&format!("UID EXPUNGE {uids}"));
            return self.run("EXPUNGE", command).await.map(drop);
        }
        // A plain EXPUNGE also takes what another app marked deleted, which those apps hide and
        // which is about to go the same way.
        self.run("EXPUNGE", Command::new("EXPUNGE")).await.map(drop)
    }

    /// Makes the folder people read as `title`, whose levels the server's delimiter separates.
    /// Returns its name as the server spells it. One that's there already stays as it is.
    ///
    /// # Errors
    /// When the server can't be reached or refuses.
    pub async fn create_titled(&mut self, title: &str) -> Result<String, Error> {
        let name = crate::names::encode(title);
        self.create(&name).await?;
        Ok(name)
    }

    /// Makes `folder`. One that's there already stays as it is.
    ///
    /// # Errors
    /// When the server can't be reached or refuses.
    pub async fn create(&mut self, folder: &str) -> Result<(), Error> {
        let command = Command::new("CREATE ").string(folder);
        match self.run("CREATE", command).await {
            Err(error) if error.code() == Some("ALREADYEXISTS") => Ok(()),
            other => other.map(drop),
        }
    }

    /// Adds `message` to `folder` with `flags`, received at `date`. Returns its UID there, when
    /// the server says.
    ///
    /// # Errors
    /// [`Error::Refused`] when there's no such folder, or the mailbox is full (`OVERQUOTA`).
    pub async fn append(
        &mut self,
        folder: &str,
        flags: &[&str],
        date: Option<Timestamp>,
        message: Vec<u8>,
        progress: Option<&Progress>,
    ) -> Result<Option<u32>, Error> {
        let mut command = Command::new("APPEND ")
            .string(folder)
            .raw(&format!(" ({}) ", flags.join(" ")));
        if let Some(date) = date {
            let date = date.strftime("%d-%b-%Y %H:%M:%S +0000").to_string();
            command = command.string(&date).raw(" ");
        }
        let answer = self
            .run_with("APPEND", command.literal(message), progress)
            .await?;
        Ok(answer
            .code
            .first()
            .filter(|word| word.is("APPENDUID"))
            .and_then(|_| answer.code.get(2)?.number()))
    }

    /// Ends the session.
    pub async fn sign_out(mut self) {
        // The server hangs up either way.
        let _ = self.run("LOGOUT", Command::new("LOGOUT")).await;
    }

    async fn run(&mut self, name: &'static str, command: Command) -> Result<Answer, Error> {
        self.run_with(name, command, None).await
    }

    /// Runs `command`, telling `progress` as a literal goes or comes.
    async fn run_with(
        &mut self,
        name: &'static str,
        command: Command,
        progress: Option<&Progress>,
    ) -> Result<Answer, Error> {
        self.start()?;
        let tag = self.next_tag();
        let answer = match self.send_with(name, &tag, command, progress).await {
            Ok(()) => self.finish_with(name, &tag, progress).await,
            Err(error) => Err(error),
        };
        // A refusal ends the command and nothing else. Any other failure leaves the connection
        // in the middle of something.
        if matches!(answer, Ok(_) | Err(Error::Refused { .. })) {
            self.busy = false;
        }
        answer
    }

    fn start(&mut self) -> Result<(), Error> {
        if std::mem::replace(&mut self.busy, true) {
            return Err(std::io::Error::from(std::io::ErrorKind::NotConnected).into());
        }
        Ok(())
    }

    fn next_tag(&mut self) -> String {
        self.tag += 1;
        format!("E{}", self.tag)
    }

    async fn send(&mut self, name: &'static str, tag: &str, command: Command) -> Result<(), Error> {
        self.send_with(name, tag, command, None).await
    }

    async fn send_with(
        &mut self,
        name: &'static str,
        tag: &str,
        command: Command,
        progress: Option<&Progress>,
    ) -> Result<(), Error> {
        let mut line = format!("{tag} ");
        for (before, bytes) in command.literals {
            line.push_str(&before);
            line.push_str(&format!("{{{}}}\r\n", bytes.len()));
            self.stream.write(line.as_bytes()).await?;
            self.stream.flush().await?;
            line.clear();
            // The server says when it's ready for the bytes, or refuses the command.
            loop {
                let response = self.response(None).await?;
                match response.first() {
                    Some(word) if word.is("+") => break,
                    Some(word) if word.is(tag) => return answer(name, response, vec![]).map(drop),
                    _ => {}
                }
            }
            let total = bytes.len() as u64;
            for (index, chunk) in bytes.chunks(CHUNK).enumerate() {
                self.stream.write(chunk).await?;
                self.stream.flush().await?;
                if let Some(progress) = progress {
                    progress((index * CHUNK + chunk.len()) as u64, total);
                }
            }
        }
        line.push_str(&command.tail);
        line.push_str("\r\n");
        self.stream.write(line.as_bytes()).await?;
        self.stream.flush().await
    }

    async fn finish(&mut self, name: &'static str, tag: &str) -> Result<Answer, Error> {
        self.finish_with(name, tag, None).await
    }

    /// Reads responses until `tag`'s.
    async fn finish_with(
        &mut self,
        name: &'static str,
        tag: &str,
        progress: Option<&Progress>,
    ) -> Result<Answer, Error> {
        let mut untagged = Vec::new();
        loop {
            let mut response = self.response(progress).await?;
            match response.first() {
                Some(word) if word.is(tag) => return answer(name, response, untagged),
                Some(word) if word.is("*") => {
                    response.remove(0);
                    if name != "LOGOUT" && response.first().is_some_and(|word| word.is("BYE")) {
                        return Err(Error::Closed(words(&response[1..])));
                    }
                    untagged.push(response);
                }
                // The server asks for more, which happens when it refuses a sign-in in two steps:
                // an empty line lets it say so.
                Some(word) if word.is("+") => {
                    self.stream.write(b"\r\n").await?;
                    self.stream.flush().await?;
                }
                _ => {}
            }
        }
    }

    /// The next response, literals and all.
    async fn response(&mut self, progress: Option<&Progress>) -> Result<Vec<Value>, Error> {
        let mut bytes = Vec::new();
        loop {
            let line = bytes.len();
            self.stream.read_line(&mut bytes).await?;
            let Some(length) = wire::literal_length(&bytes[line..]) else {
                break;
            };
            self.stream
                .read_exact(length, &mut bytes, |done| {
                    if let Some(progress) = progress.filter(|_| length > CHUNK) {
                        progress(done as u64, length as u64);
                    }
                })
                .await?;
        }
        wire::parse(&bytes)
    }
}

/// `uids` as a sequence set (`1:4,7`), or an empty string for none.
#[must_use]
pub fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for uid in sorted {
        match ranges.last_mut() {
            Some((_, end)) if *end + 1 == uid => *end = uid,
            _ => ranges.push((uid, uid)),
        }
    }
    let ranges: Vec<String> = ranges
        .into_iter()
        .map(|(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}:{end}")
            }
        })
        .collect();
    ranges.join(",")
}

/// The UIDs a sequence set names, in its order.
fn expand(set: &str) -> Vec<u32> {
    // A set is the server's word, so a range that would name more messages than a folder holds
    // names none.
    const MOST: u32 = 1_000_000;
    set.split(',')
        .filter_map(|range| {
            let (start, end) = range.split_once(':').unwrap_or((range, range));
            let (start, end): (u32, u32) = (start.parse().ok()?, end.parse().ok()?);
            let (start, end) = (start.min(end), start.max(end));
            (end - start < MOST).then_some(start..=end)
        })
        .flatten()
        .collect()
}

/// The tagged `response` to command `name`.
fn answer(
    name: &'static str,
    response: Vec<Value>,
    untagged: Vec<Vec<Value>>,
) -> Result<Answer, Error> {
    let code = code(response.get(2)).unwrap_or_default();
    if response.get(1).is_some_and(|word| word.is("OK")) {
        return Ok(Answer { untagged, code });
    }
    Err(Error::Refused {
        command: name,
        code: code
            .first()
            .and_then(Value::text)
            .map(|code| code.to_ascii_uppercase()),
        text: words(response.get(1..).unwrap_or_default()),
    })
}

/// The response code in `value` (`[UIDNEXT 5]`), as its words.
fn code(value: Option<&Value>) -> Option<Vec<Value>> {
    let Value::Atom(atom) = value? else {
        return None;
    };
    let inside = atom.strip_prefix('[')?.strip_suffix(']')?;
    let mut words = wire::parse(inside.as_bytes()).ok()?;
    if let Some(Value::Atom(name)) = words.first_mut() {
        name.make_ascii_uppercase();
    }
    Some(words)
}

/// What a response says, as text.
fn words(values: &[Value]) -> String {
    let words: Vec<String> = values.iter().filter_map(Value::text).collect();
    words.join(" ")
}

fn strings(list: &Value) -> Vec<String> {
    list.list()
        .unwrap_or_default()
        .iter()
        .filter_map(Value::text)
        .collect()
}

/// `STATUS name (MESSAGES 5 UNSEEN 1)`.
fn status(response: &[Value]) -> Option<Status> {
    if !response.first()?.is("STATUS") {
        return None;
    }
    let mut status = Status::default();
    for [name, value] in response.last()?.list()?.as_chunks().0 {
        if name.is("MESSAGES") {
            status.messages = value.number()?;
        } else if name.is("UNSEEN") {
            status.unseen = value.number()?;
        } else if name.is("UIDNEXT") {
            status.uid_next = value.number()?;
        } else if name.is("UIDVALIDITY") {
            status.uid_validity = value.number()?;
        } else if name.is("HIGHESTMODSEQ") {
            status.highest_modseq = value.number();
        }
    }
    Some(status)
}

/// `12 FETCH (UID 40 FLAGS (\Seen))`. One without a UID is the server telling of a change on
/// its own, which the next sync finds.
fn fetched(response: Vec<Value>) -> Option<Fetched> {
    let mut response = response.into_iter().skip(1);
    if !response.next()?.is("FETCH") {
        return None;
    }
    let Value::List(items) = response.next()? else {
        return None;
    };
    let mut fetched = Fetched::default();
    let mut items = items.into_iter();
    while let (Some(name), Some(value)) = (items.next(), items.next()) {
        let Value::Atom(name) = name else { continue };
        let name = name.to_ascii_uppercase();
        match name.as_str() {
            "UID" => fetched.uid = value.number()?,
            "FLAGS" => fetched.flags = Some(strings(&value)),
            "INTERNALDATE" => fetched.date = value.text().as_deref().and_then(internal_date),
            "RFC822.SIZE" => fetched.size = value.number(),
            "BODYSTRUCTURE" => fetched.parts = Some(structure::parts(&value)),
            _ => {
                if let Some((section, _)) = name
                    .strip_prefix("BODY[")
                    .and_then(|section| section.split_once(']'))
                {
                    let section = section.split(' ').next().unwrap_or_default().to_owned();
                    fetched
                        .sections
                        .push((section, value.into_bytes().unwrap_or_default()));
                }
            }
        }
    }
    (fetched.uid != 0).then_some(fetched)
}

/// `17-Jul-1996 02:44:25 -0700`, whose day may be padded with a space.
fn internal_date(text: &str) -> Option<Timestamp> {
    Timestamp::strptime("%d-%b-%Y %H:%M:%S %z", text.trim()).ok()
}

/// The UIDs a `COPYUID` pairs, in the tagged answer or, for `MOVE`, in an untagged one.
fn placed(answer: &Answer) -> Placed {
    let untagged = answer
        .untagged
        .iter()
        .filter_map(|response| code(response.get(1)));
    let copied = std::iter::once(answer.code.clone())
        .chain(untagged)
        .find(|code| code.first().is_some_and(|word| word.is("COPYUID")));
    let pairs = copied.and_then(|code| {
        let (from, to) = (expand(&code.get(2)?.text()?), expand(&code.get(3)?.text()?));
        (from.len() == to.len()).then(|| from.into_iter().zip(to).collect())
    });
    Placed(pairs.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(response: &str) -> Vec<Value> {
        let mut values = wire::parse(response.as_bytes()).unwrap();
        values.remove(0);
        values
    }

    #[test]
    fn writes_uids_as_ranges_and_reads_them_back() {
        assert_eq!(uid_set(&[7, 1, 3, 2, 2, 4]), "1:4,7");
        assert_eq!(uid_set(&[]), "");
        assert_eq!(expand("1:4,7"), [1, 2, 3, 4, 7]);
        assert_eq!(expand("4:2,9"), [2, 3, 4, 9]);
        assert_eq!(expand("1:4294967295"), [] as [u32; 0]);
    }

    #[test]
    fn quotes_what_it_can_and_sends_the_rest_as_literals() {
        let command = Command::new("SEARCH SUBJECT ")
            .string(r#"a "b" \c"#)
            .raw(" FROM ")
            .string("Zoé");
        assert_eq!(command.literals.len(), 1);
        assert_eq!(
            command.shown(),
            r#"SEARCH SUBJECT "a \"b\" \\c" FROM "Zoé""#
        );
        assert!(!command.is_ascii());
        // A line break can't end the command early.
        let command = Command::new("LOGIN ").string("a\r\nE9 DELETE INBOX");
        assert_eq!(command.literals.len(), 1);
    }

    #[test]
    fn reads_a_fetch() {
        let fetched = fetched(parsed(
            "* 3 FETCH (UID 40 FLAGS (\\Seen $Exo) INTERNALDATE \" 7-Jul-2026 02:44:25 -0700\" \
             RFC822.SIZE 900 BODY[HEADER.FIELDS (\"FROM\")] {5}\r\nFrom: BODY[1.2]<0> \"hi\")\r\n",
        ))
        .unwrap();
        assert_eq!(fetched.uid, 40);
        assert_eq!(fetched.flags.as_deref().unwrap(), ["\\Seen", "$Exo"]);
        assert_eq!(
            fetched.date.unwrap(),
            "2026-07-07T09:44:25Z".parse().unwrap()
        );
        assert_eq!(fetched.size, Some(900));
        assert_eq!(fetched.section("HEADER.FIELDS"), Some(&b"From:"[..]));
        assert_eq!(fetched.section("1.2"), Some(&b"hi"[..]));
    }

    #[test]
    fn leaves_out_a_change_the_server_tells_of_without_a_uid() {
        assert_eq!(fetched(parsed("* 3 FETCH (FLAGS (\\Seen))\r\n")), None);
        assert_eq!(fetched(parsed("* 3 EXISTS\r\n")), None);
    }

    #[test]
    fn finds_where_moved_messages_went() {
        let response = parsed("E1 OK [COPYUID 38505 304,319:320 3956:3958] Done\r\n");
        let answer = Answer {
            untagged: vec![],
            code: code(response.get(1)).unwrap(),
        };
        let placed = placed(&answer);
        assert_eq!(placed.of(319), Some(3957));
        assert_eq!(placed.of(1), None);
    }

    #[test]
    fn reads_a_status() {
        let status = status(&parsed(
            "* STATUS \"Sent Messages\" (MESSAGES 231 UIDNEXT 44292 HIGHESTMODSEQ 7011231777)\r\n",
        ))
        .unwrap();
        assert_eq!((status.messages, status.uid_next), (231, 44292));
        assert_eq!(status.highest_modseq, Some(7_011_231_777));
    }
}
