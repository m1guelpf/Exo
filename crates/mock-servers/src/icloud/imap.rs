//! The incoming server (RFC 3501), with the extensions Exo uses.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use jiff::Timestamp;
use mail_parser::MessageParser;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

use super::mailbox::{Folder, Message};
use super::structure::{quoted, section, structure};
use super::{Extensions, Failure, Shared, State, lock, plain};

/// A word of a command.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Word {
    /// An atom, or a string, which mean the same wherever Exo writes one.
    Text(Vec<u8>),
    List(Vec<Word>),
}

impl Word {
    fn text(&self) -> String {
        match self {
            Self::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            Self::List(_) => String::new(),
        }
    }

    fn texts(&self) -> Vec<String> {
        match self {
            Self::Text(_) => vec![self.text()],
            Self::List(words) => words.iter().map(Self::text).collect(),
        }
    }
}

/// What a command answers: its untagged responses, then what follows the tag.
struct Reply {
    untagged: Vec<u8>,
    tagged: String,
}

impl Reply {
    fn ok(text: &str) -> Self {
        Self {
            untagged: Vec::new(),
            tagged: format!("OK {text}"),
        }
    }

    fn no(text: &str) -> Self {
        Self {
            untagged: Vec::new(),
            tagged: format!("NO {text}"),
        }
    }

    fn bad(text: &str) -> Self {
        Self {
            untagged: Vec::new(),
            tagged: format!("BAD {text}"),
        }
    }

    fn line(mut self, line: &str) -> Self {
        self.untagged.extend_from_slice(b"* ");
        self.untagged.extend_from_slice(line.as_bytes());
        self.untagged.extend_from_slice(b"\r\n");
        self
    }
}

/// Serves one connection.
pub(super) async fn serve(stream: TcpStream, state: Shared) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut admitted = false;
    let mut selected: Option<String> = None;
    writer.write_all(b"* OK IMAP4 ready\r\n").await?;
    while let Some(bytes) = command(&mut reader, &mut writer).await? {
        let mut words = words(&bytes).into_iter();
        let tag = words.next().map(|word| word.text()).unwrap_or_default();
        let mut name = words
            .next()
            .map(|word| word.text().to_ascii_uppercase())
            .unwrap_or_default();
        let by_uid = name == "UID";
        if by_uid {
            name = words
                .next()
                .map(|word| word.text().to_ascii_uppercase())
                .unwrap_or_default();
        }
        let words: Vec<Word> = words.collect();
        let failure = {
            let mut state = lock(&state);
            state.commands.push(shown(&name, by_uid, &words));
            state.failure(&name)
        };
        let reply = match &failure {
            Some(Failure::HungUp) => return Ok(()),
            Some(Failure::Refused(text)) => Reply::no(text),
            _ => {
                let mut state = lock(&state);
                run(
                    &mut state,
                    &mut admitted,
                    &mut selected,
                    &name,
                    by_uid,
                    &words,
                )
            }
        };
        if failure == Some(Failure::AnswerLost) {
            return Ok(());
        }
        let mut answer = reply.untagged;
        answer.extend_from_slice(format!("{tag} {}\r\n", reply.tagged).as_bytes());
        writer.write_all(&answer).await?;
        if name == "LOGOUT" {
            return Ok(());
        }
    }
    Ok(())
}

/// The next command, its literals in it, or `None` once the client is gone.
async fn command(
    reader: &mut BufReader<OwnedReadHalf>,
    writer: &mut OwnedWriteHalf,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    loop {
        let start = bytes.len();
        if reader.read_until(b'\n', &mut bytes).await? == 0 {
            return Ok(None);
        }
        let Some(length) = literal(&bytes[start..]) else {
            return Ok(Some(bytes));
        };
        writer.write_all(b"+ Ready\r\n").await?;
        let start = bytes.len();
        bytes.resize(start + length, 0);
        reader.read_exact(&mut bytes[start..]).await?;
    }
}

/// The length a line ending in `{12}` announces.
fn literal(line: &[u8]) -> Option<usize> {
    let line = std::str::from_utf8(line).ok()?.trim_end();
    let (_, length) = line.strip_suffix('}')?.rsplit_once('{')?;
    length.parse().ok()
}

fn words(bytes: &[u8]) -> Vec<Word> {
    let mut at = 0;
    list(bytes, &mut at)
}

/// Words until the list or the command ends.
fn list(bytes: &[u8], at: &mut usize) -> Vec<Word> {
    let mut words = Vec::new();
    while let Some(byte) = bytes.get(*at) {
        match byte {
            b' ' | b'\r' | b'\n' => *at += 1,
            b')' => {
                *at += 1;
                return words;
            }
            b'(' => {
                *at += 1;
                words.push(Word::List(list(bytes, at)));
            }
            b'"' => {
                *at += 1;
                let mut text = Vec::new();
                while let Some(byte) = bytes.get(*at) {
                    *at += 1;
                    match byte {
                        b'"' => break,
                        b'\\' => {
                            text.extend(bytes.get(*at));
                            *at += 1;
                        }
                        byte => text.push(*byte),
                    }
                }
                words.push(Word::Text(text));
            }
            b'{' => {
                let line = bytes[*at..].split_inclusive(|byte| *byte == b'\n').next();
                let line = line.unwrap_or_default();
                let start = *at + line.len();
                let end = (start + literal(line).unwrap_or_default()).min(bytes.len());
                words.push(Word::Text(bytes[start..end].to_vec()));
                *at = end;
            }
            _ => {
                let start = *at;
                let mut inside = false;
                while let Some(byte) = bytes.get(*at) {
                    match byte {
                        b'[' => inside = true,
                        b']' => inside = false,
                        b'\r' | b'\n' => break,
                        b' ' | b'(' | b')' if !inside => break,
                        _ => {}
                    }
                    *at += 1;
                }
                words.push(Word::Text(bytes[start..*at].to_vec()));
            }
        }
    }
    words
}

/// A command as the log keeps it.
fn shown(name: &str, by_uid: bool, words: &[Word]) -> String {
    let mut shown = if by_uid {
        format!("UID {name}")
    } else {
        name.to_owned()
    };
    if !matches!(name, "AUTHENTICATE" | "LOGIN" | "APPEND") {
        for word in words {
            match word {
                Word::Text(_) => shown.push_str(&format!(" {}", word.text())),
                Word::List(_) => shown.push_str(&format!(" ({})", word.texts().join(" "))),
            }
        }
    }
    shown
}

fn run(
    state: &mut State,
    admitted: &mut bool,
    selected: &mut Option<String>,
    name: &str,
    by_uid: bool,
    words: &[Word],
) -> Reply {
    let first = words.first().map(Word::text).unwrap_or_default();
    let all = state.extensions == Extensions::All;
    match name {
        "CAPABILITY" => {
            return Reply::ok("CAPABILITY completed").line(match (*admitted, all) {
                (false, _) => {
                    "CAPABILITY XAPPLEPUSHSERVICE IMAP4 IMAP4rev1 SASL-IR AUTH=ATOKEN AUTH=PLAIN"
                }
                (true, true) => {
                    "CAPABILITY IMAP4rev1 CONDSTORE LIST-EXTENDED MOVE SPECIAL-USE UIDPLUS"
                }
                (true, false) => "CAPABILITY IMAP4rev1",
            });
        }
        "NOOP" => return Reply::ok("NOOP completed"),
        "LOGOUT" => return Reply::ok("LOGOUT completed").line("BYE"),
        "AUTHENTICATE" | "LOGIN" => {
            let second = words.get(1).map(Word::text).unwrap_or_default();
            let given = if name == "LOGIN" {
                Some((first, second))
            } else {
                plain(&second)
            };
            *admitted = given.is_some_and(|(user, password)| state.admits(&user, &password));
            return if *admitted {
                Reply::ok("signed in")
            } else {
                Reply::no("[AUTHENTICATIONFAILED] Authentication Failed")
            };
        }
        _ if !*admitted => return Reply::bad("sign in first"),
        "LIST" => {
            let special = words.iter().any(|word| word.text() == "RETURN");
            return state.mailbox.folders().iter().fold(
                Reply::ok("LIST completed"),
                |reply, folder| {
                    let attribute = if special && all { folder.attribute } else { "" };
                    reply.line(&format!(
                        "LIST (\\HasNoChildren {attribute}) \"/\" {}",
                        quoted(&folder.name)
                    ))
                },
            );
        }
        "STATUS" => {
            let Some(folder) = state.mailbox.folder(&first) else {
                return Reply::no("[NONEXISTENT] Mailbox does not exist");
            };
            let mut items = Vec::new();
            for item in words.get(1).map(Word::texts).unwrap_or_default() {
                let value = match item.as_str() {
                    "MESSAGES" => folder.messages.len() as u64,
                    "UNSEEN" => unseen(folder) as u64,
                    "UIDNEXT" => u64::from(folder.uid_next),
                    "UIDVALIDITY" => u64::from(folder.uid_validity),
                    "HIGHESTMODSEQ" if all => folder.modseq,
                    _ => return Reply::bad("unknown STATUS item"),
                };
                items.push(format!("{item} {value}"));
            }
            return Reply::ok("STATUS completed").line(&format!(
                "STATUS {} ({})",
                quoted(&folder.name),
                items.join(" ")
            ));
        }
        "SELECT" => {
            *selected = None;
            let Some(folder) = state.mailbox.folder(&first) else {
                return Reply::no("[NONEXISTENT] Mailbox does not exist");
            };
            *selected = Some(folder.name.clone());
            let mut reply = Reply::ok("[READ-WRITE] SELECT completed")
                .line(&format!("{} EXISTS", folder.messages.len()))
                .line("0 RECENT")
                .line("FLAGS (\\Answered \\Flagged \\Deleted \\Seen \\Draft)")
                .line("OK [PERMANENTFLAGS (\\Answered \\Flagged \\Deleted \\Seen \\Draft \\*)] Ok")
                .line(&format!("OK [UIDVALIDITY {}] Ok", folder.uid_validity))
                .line(&format!("OK [UIDNEXT {}] Ok", folder.uid_next));
            if all {
                reply = reply.line(&format!("OK [HIGHESTMODSEQ {}] Ok", folder.modseq));
            }
            return reply;
        }
        "CREATE" => {
            return if state.mailbox.create(&first) {
                Reply::ok("CREATE completed")
            } else {
                Reply::no("[ALREADYEXISTS] Mailbox already exists")
            };
        }
        "APPEND" => return append(state, &first, words),
        _ => {}
    }
    let Some(folder) = selected.clone() else {
        return Reply::bad("select a mailbox first");
    };
    if name == "EXPUNGE" {
        let named = by_uid.then(|| numbers(state, &folder, &first));
        let gone: Vec<u32> = state
            .mailbox
            .folder(&folder)
            .into_iter()
            .flat_map(|folder| &folder.messages)
            .filter(|message| message.flags.contains("\\Deleted"))
            .map(|message| message.uid)
            .filter(|uid| named.as_ref().is_none_or(|named| named.contains(uid)))
            .collect();
        if by_uid && !all {
            return Reply::bad("unknown command");
        }
        state.mailbox.remove(&folder, &gone);
        return Reply::ok("EXPUNGE completed");
    }
    if !by_uid {
        return Reply::bad("unknown command");
    }
    match name {
        "FETCH" => fetch(state, &folder, &first, words),
        "SEARCH" => search(state, &folder, words),
        "STORE" => {
            let uids = numbers(state, &folder, &first);
            let item = words.get(1).map(Word::text).unwrap_or_default();
            let flags = words.get(2).map(Word::texts).unwrap_or_default();
            state
                .mailbox
                .flag(&folder, &uids, &flags, item.starts_with('+'));
            Reply::ok("STORE completed")
        }
        "COPY" | "MOVE" => {
            if name == "MOVE" && !all {
                return Reply::bad("unknown command");
            }
            let to = words.get(1).map(Word::text).unwrap_or_default();
            let Some(validity) = state.mailbox.folder(&to).map(|folder| folder.uid_validity) else {
                return Reply::no("[TRYCREATE] Mailbox does not exist");
            };
            let uids = numbers(state, &folder, &first);
            let placed = state.mailbox.copy(&folder, &uids, &to);
            let set = |uids: Vec<u32>| {
                let uids: Vec<String> = uids.iter().map(ToString::to_string).collect();
                uids.join(",")
            };
            let code = format!(
                "[COPYUID {validity} {} {}]",
                set(placed.iter().map(|(from, _)| *from).collect()),
                set(placed.iter().map(|(_, to)| *to).collect()),
            );
            if name == "MOVE" {
                state.mailbox.remove(&folder, &uids);
                let reply = Reply::ok("MOVE completed");
                return if placed.is_empty() {
                    reply
                } else {
                    reply.line(&format!("OK {code} Moved"))
                };
            }
            if all && !placed.is_empty() {
                Reply::ok(&format!("{code} COPY completed"))
            } else {
                Reply::ok("COPY completed")
            }
        }
        _ => Reply::bad("unknown command"),
    }
}

fn unseen(folder: &Folder) -> usize {
    let unread = |message: &&Message| !message.flags.contains("\\Seen");
    folder.messages.iter().filter(unread).count()
}

/// `APPEND folder (flags) "date" {message}`.
fn append(state: &mut State, folder: &str, words: &[Word]) -> Reply {
    let Some(validity) = state
        .mailbox
        .folder(folder)
        .map(|folder| folder.uid_validity)
    else {
        return Reply::no("[TRYCREATE] Mailbox does not exist");
    };
    let mut flags = BTreeSet::new();
    let mut date = Timestamp::now();
    if let Some(list @ Word::List(_)) = words.get(1) {
        flags.extend(list.texts());
    }
    if words.len() > 3 {
        let text = words[2].text();
        match Timestamp::strptime("%d-%b-%Y %H:%M:%S %z", text.trim()) {
            Ok(at) => date = at,
            Err(_) => return Reply::bad("not a date"),
        }
    }
    let Some(Word::Text(raw)) = words.last() else {
        return Reply::bad("no message");
    };
    let uid = state.mailbox.add(folder, raw.clone(), flags, date);
    if state.extensions == Extensions::All {
        Reply::ok(&format!("[APPENDUID {validity} {uid}] APPEND completed"))
    } else {
        Reply::ok("APPEND completed")
    }
}

/// The UIDs of `folder`'s messages in sequence set `set`.
fn numbers(state: &State, folder: &str, set: &str) -> Vec<u32> {
    let Some(folder) = state.mailbox.folder(folder) else {
        return Vec::new();
    };
    let last = folder.messages.last().map_or(0, |message| message.uid);
    let number = |text: &str| {
        if text == "*" {
            last
        } else {
            text.parse().unwrap_or_default()
        }
    };
    let ranges: Vec<(u32, u32)> = set
        .split(',')
        .map(|range| {
            let (start, end) = range.split_once(':').unwrap_or((range, range));
            let (start, end) = (number(start), number(end));
            (start.min(end), start.max(end))
        })
        .collect();
    folder
        .messages
        .iter()
        .map(|message| message.uid)
        .filter(|uid| {
            ranges
                .iter()
                .any(|(start, end)| (start..=end).contains(&uid))
        })
        .collect()
}

/// `UID FETCH set (items) (CHANGEDSINCE 5)`.
fn fetch(state: &mut State, name: &str, set: &str, words: &[Word]) -> Reply {
    let uids: BTreeSet<u32> = numbers(state, name, set).into_iter().collect();
    let items = words.get(1).map(Word::texts).unwrap_or_default();
    let since = words.get(2).map(Word::texts).and_then(|modifier| {
        (modifier.first()? == "CHANGEDSINCE")
            .then(|| modifier.get(1)?.parse::<u64>().ok())
            .flatten()
    });
    if since.is_some() && state.extensions == Extensions::None {
        return Reply::bad("unknown modifier");
    }
    let mut reply = Reply::ok("FETCH completed");
    let Some(folder) = state.mailbox.folder(name) else {
        return reply;
    };
    for (index, message) in folder.messages.iter().enumerate() {
        if !uids.contains(&message.uid) || since.is_some_and(|since| message.modseq <= since) {
            continue;
        }
        let mut line = format!("* {} FETCH (", index + 1).into_bytes();
        for (position, item) in items.iter().enumerate() {
            if position > 0 {
                line.push(b' ');
            }
            let text = match item.to_ascii_uppercase().as_str() {
                "UID" => format!("UID {}", message.uid),
                "FLAGS" => {
                    let flags: Vec<&str> = message.flags.iter().map(String::as_str).collect();
                    format!("FLAGS ({})", flags.join(" "))
                }
                "INTERNALDATE" => format!(
                    "INTERNALDATE \"{}\"",
                    message.date.strftime("%d-%b-%Y %H:%M:%S +0000")
                ),
                "RFC822.SIZE" => format!("RFC822.SIZE {}", message.raw.len()),
                "BODYSTRUCTURE" => format!("BODYSTRUCTURE {}", structure(&message.raw)),
                _ => {
                    let Some(bytes) = body(message, item, &mut line) else {
                        return Reply::bad("unknown FETCH item");
                    };
                    line.extend_from_slice(&bytes);
                    continue;
                }
            };
            line.extend_from_slice(text.as_bytes());
        }
        if since.is_some() {
            line.extend_from_slice(format!(" MODSEQ ({})", message.modseq).as_bytes());
        }
        line.extend_from_slice(b")\r\n");
        reply.untagged.extend_from_slice(&line);
    }
    reply
}

/// What `BODY.PEEK[section]<0.100>` asks of `message`, its name written to `line`. `NIL` when the
/// message has no such section.
fn body(message: &Message, item: &str, line: &mut Vec<u8>) -> Option<Vec<u8>> {
    let (name, partial) = item.strip_prefix("BODY.PEEK[")?.rsplit_once(']')?;
    line.extend_from_slice(format!("BODY[{name}]").as_bytes());
    let mut bytes = section(&message.raw, name);
    if let Some((from, count)) = partial
        .strip_prefix('<')
        .and_then(|partial| partial.strip_suffix('>')?.split_once('.'))
    {
        let (from, count): (usize, usize) = (from.parse().ok()?, count.parse().ok()?);
        line.extend_from_slice(format!("<{from}>").as_bytes());
        bytes = bytes.map(|bytes| bytes.into_iter().skip(from).take(count).collect());
    }
    let Some(bytes) = bytes else {
        return Some(b" NIL".to_vec());
    };
    let mut literal = format!(" {{{}}}\r\n", bytes.len()).into_bytes();
    literal.extend(bytes);
    Some(literal)
}

/// A message as a search reads it.
struct Read {
    headers: Vec<(String, String)>,
    text: String,
}

impl Read {
    fn new(raw: &[u8]) -> Self {
        let parsed = crate::mail::mime::parse(raw, "").map(|parsed| parsed.payload);
        let headers = parsed
            .map(|payload| payload.headers)
            .unwrap_or_default()
            .into_iter()
            .map(|header| (header.name.to_lowercase(), header.value.to_lowercase()))
            .collect();
        let message = MessageParser::default().parse(raw);
        let text = message
            .iter()
            .flat_map(|message| {
                let texts = (0..message.text_body_count()).filter_map(|at| message.body_text(at));
                let htmls = (0..message.html_body_count()).filter_map(|at| message.body_html(at));
                texts.chain(htmls)
            })
            .map(|text| text.to_lowercase())
            .collect::<Vec<String>>()
            .join("\n");
        Self { headers, text }
    }

    fn header(&self, name: &str, value: &str) -> bool {
        let (name, value) = (name.to_lowercase(), value.to_lowercase());
        self.headers
            .iter()
            .any(|(has, text)| *has == name && text.contains(&value))
    }
}

fn search(state: &State, folder: &str, words: &[Word]) -> Reply {
    let words = match words {
        [charset, _, rest @ ..] if charset.text() == "CHARSET" => rest,
        words => words,
    };
    let mut found = String::from("SEARCH");
    let Some(folder) = state.mailbox.folder(folder) else {
        return Reply::ok("SEARCH completed");
    };
    for message in &folder.messages {
        let read = Read::new(&message.raw);
        let mut at = words;
        let mut matches = true;
        while !at.is_empty() {
            let Some(says) = key(&mut at, message, &read) else {
                return Reply::bad("unknown SEARCH key");
            };
            matches &= says;
        }
        if matches {
            let _ = write!(found, " {}", message.uid);
        }
    }
    Reply::ok("SEARCH completed").line(&found)
}

/// Whether `message` matches the search key `words` start with, which it takes from them.
fn key(words: &mut &[Word], message: &Message, read: &Read) -> Option<bool> {
    let (first, rest) = words.split_first()?;
    *words = rest;
    if let Word::List(inside) = first {
        let mut inside = inside.as_slice();
        let mut matches = true;
        while !inside.is_empty() {
            matches &= key(&mut inside, message, read)?;
        }
        return Some(matches);
    }
    let mut next = || {
        let (word, rest) = words.split_first()?;
        *words = rest;
        Some(word.text())
    };
    let name = first.text().to_ascii_uppercase();
    Some(match name.as_str() {
        "ALL" => true,
        "SEEN" => message.flags.contains("\\Seen"),
        "UNSEEN" => !message.flags.contains("\\Seen"),
        "FLAGGED" => message.flags.contains("\\Flagged"),
        "FROM" | "TO" | "CC" | "BCC" | "SUBJECT" => read.header(&name, &next()?),
        "HEADER" => {
            let field = next()?;
            read.header(&field, &next()?)
        }
        "TEXT" => {
            let value = next()?.to_lowercase();
            read.text.contains(&value) || read.headers.iter().any(|(_, text)| text.contains(&value))
        }
        "SINCE" | "BEFORE" => {
            let day = jiff::civil::Date::strptime("%d-%b-%Y", next()?).ok()?;
            let sent = message.date.to_zoned(jiff::tz::TimeZone::UTC).date();
            if name == "SINCE" {
                sent >= day
            } else {
                sent < day
            }
        }
        "NOT" => !key(words, message, read)?,
        "OR" => {
            let left = key(words, message, read)?;
            let right = key(words, message, read)?;
            left || right
        }
        _ => return None,
    })
}
