//! Reading threads and messages. The index says where a thread's messages are, and each is read
//! there: its headers and structure first, then the text parts the structure names.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use gmail::Transfer;
use icloud::{Part, uid_set};

use super::ICloud;
use super::calls::enter;
use super::index::{Indexed, by_folder};
use super::parse::{self, Read};
use crate::api::Failure;
use crate::error::{Error, Result};
use crate::ids::ThreadId;
use crate::provider::{Fetched, Parsed};
use crate::quota::Lane;

/// Bytes of a message's text its snippet is read from: enough to get past a plain text's
/// greeting, or an HTML's styles.
const PLAIN_START: usize = 2 << 10;
const HTML_START: usize = 32 << 10;
/// Messages read at once.
const AT_ONCE: usize = 50;

/// What was read of a message, still encoded.
#[derive(Default)]
pub(super) struct Raw {
    pub header: Vec<u8>,
    pub parts: Vec<Part>,
    pub texts: Vec<(String, Vec<u8>)>,
}

/// How much of its messages a read is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Depth {
    /// Their headers and structure.
    Headers,
    /// Their rows, so the start of their text too.
    Rows,
    /// All of them but their files.
    Full,
}

impl ICloud {
    /// Thread `id` for its rows, and in full its messages that hold files and aren't among
    /// `stored`. `None` when it's gone.
    pub(super) async fn rows(
        &self,
        id: &str,
        stored: &HashSet<String>,
        lane: Lane,
        attempts: u32,
    ) -> Result<Option<Fetched>, Failure> {
        let messages = self.index.thread(id)?;
        if messages.is_empty() {
            return Ok(None);
        }
        let mut parsed = self.parsed(&messages, false, lane, attempts).await?;
        let files: Vec<Indexed> = messages
            .into_iter()
            .filter(|message| {
                !stored.contains(&message.id)
                    && parsed
                        .iter()
                        .any(|row| row.message.id == message.id && row.message.has_attachments)
            })
            .collect();
        for whole in self.parsed(&files, true, lane, attempts).await? {
            if let Some(row) = parsed
                .iter_mut()
                .find(|row| row.message.id == whole.message.id)
            {
                *row = whole;
            }
        }
        self.fetched(id, parsed)
    }

    /// Thread `id` with every message in full. `None` when it's gone.
    pub(super) async fn thread(
        &self,
        id: &str,
        lane: Lane,
        attempts: u32,
    ) -> Result<Option<Fetched>, Failure> {
        let messages = self.index.thread(id)?;
        let parsed = self.parsed(&messages, true, lane, attempts).await?;
        self.fetched(id, parsed)
    }

    /// Message `id` in full, or its row alone unless `full`. `None` when it's gone.
    pub(super) async fn message(
        &self,
        id: &str,
        full: bool,
        lane: Lane,
        attempts: u32,
    ) -> Result<Option<Parsed>, Failure> {
        let Some(message) = self.index.message(id)? else {
            return Ok(None);
        };
        Ok(self.parsed(&[message], full, lane, attempts).await?.pop())
    }

    /// Messages `missing` in full. Those gone are left out.
    pub(super) async fn bodies(
        &self,
        missing: &[String],
        lane: Lane,
        attempts: u32,
    ) -> Result<Vec<Parsed>, Failure> {
        let mut messages = Vec::with_capacity(missing.len());
        for id in missing {
            messages.extend(self.index.message(id)?);
        }
        self.parsed(&messages, true, lane, attempts).await
    }

    /// Thread `id`'s messages as the mailbox has them: where each is, its flags, its headers and
    /// structure, and its text.
    pub(super) async fn thread_source(&self, id: &str) -> Result<serde_json::Value> {
        const SOURCE_ATTEMPTS: u32 = 3;
        let messages = self.index.thread(id).map_err(Failure::from)?;
        let read = self
            .read(&messages, Depth::Full, Lane::Act, SOURCE_ATTEMPTS)
            .await?;
        if read.is_empty() {
            return Err(Error::UnknownThread(ThreadId::new(id)));
        }
        let messages: Vec<serde_json::Value> = read
            .iter()
            .map(|(message, raw)| {
                let headers: Vec<serde_json::Value> = parse::headers(&raw.header)
                    .into_iter()
                    .map(|header| serde_json::json!({"name": header.name, "value": header.value}))
                    .collect();
                let parts: Vec<serde_json::Value> = raw
                    .parts
                    .iter()
                    .map(|part| {
                        let text = raw
                            .texts
                            .iter()
                            .find(|(section, _)| *section == part.section)
                            .map(|(_, bytes)| parse::text(part, bytes));
                        serde_json::json!({
                            "section": part.section,
                            "mimeType": part.mime_type,
                            "charset": part.charset,
                            "filename": part.filename,
                            "contentId": part.content_id,
                            "disposition": part.disposition,
                            "encoding": part.encoding,
                            "size": part.size,
                            "text": text,
                        })
                    })
                    .collect();
                serde_json::json!({
                    "folder": message.folder,
                    "uid": message.uid,
                    "receivedDate": parse::shown_date(message.date),
                    "size": message.size,
                    "flags": message.flags,
                    "headers": headers,
                    "parts": parts,
                })
            })
            .collect();
        Ok(serde_json::json!({ "id": id, "messages": messages }))
    }

    /// The bytes of message `message`'s part `part`, which is encoded as `encoding`.
    pub(super) async fn part(
        &self,
        message: &str,
        encoding: Option<&str>,
        part: &str,
        lane: Lane,
        progress: Option<gmail::Progress>,
    ) -> Result<Vec<u8>> {
        let missing = || Error::MissingPart {
            message: message.to_owned(),
            part: part.to_owned(),
        };
        let found = self.index.message(message).map_err(Failure::from)?;
        let found = found.ok_or_else(missing)?;
        let validity = self.uid_validity(&found.folder)?;
        let encoding = encoding.unwrap_or("7bit");
        let base64 = encoding.eq_ignore_ascii_case("base64");
        let progress: Option<icloud::Progress> = progress.map(|progress| {
            // Told in the file's own bytes, as the bar's total is.
            let own = move |bytes: u64| if base64 { bytes * 57 / 78 } else { bytes };
            Arc::new(move |done: u64, total: u64| {
                progress(Transfer {
                    done: own(done),
                    total: Some(own(total)),
                });
            }) as icloud::Progress
        });
        let (folder, uid) = (found.folder.as_str(), found.uid);
        let item = format!("UID BODY.PEEK[{part}]");
        let (item, progress) = (item.as_str(), progress.as_ref());
        let fetched = self
            .mail
            .download(lane, 3, |mut session| async move {
                enter(&mut session, folder, validity).await?;
                session
                    .fetch_with(&uid.to_string(), item, None, progress)
                    .await
            })
            .await?;
        let bytes = fetched
            .iter()
            .find(|fetched| fetched.uid == uid)
            .and_then(|fetched| fetched.section(part))
            .ok_or_else(missing)?;
        Ok(parse::decode(encoding, bytes))
    }

    /// Message `message` as it was sent, whole.
    pub(super) async fn raw(&self, message: &Indexed) -> Result<Option<Vec<u8>>, Failure> {
        let validity = self.uid_validity(&message.folder)?;
        let (folder, uid) = (message.folder.as_str(), message.uid);
        let fetched = self
            .mail
            .call(Lane::Act, 2, |mut session| async move {
                enter(&mut session, folder, validity).await?;
                session
                    .fetch(&uid.to_string(), "UID BODY.PEEK[]", None)
                    .await
            })
            .await?;
        Ok(fetched
            .iter()
            .find(|fetched| fetched.uid == uid)
            .and_then(|fetched| fetched.section(""))
            .map(<[u8]>::to_vec))
    }

    /// `messages` read and parsed, in full or for their rows. Those gone are left out.
    async fn parsed(
        &self,
        messages: &[Indexed],
        full: bool,
        lane: Lane,
        attempts: u32,
    ) -> Result<Vec<Parsed>, Failure> {
        let folders = self.folders().await?;
        let depth = if full { Depth::Full } else { Depth::Rows };
        Ok(self
            .read(messages, depth, lane, attempts)
            .await?
            .iter()
            .map(|(indexed, raw)| {
                parse::parse(
                    &Read {
                        indexed,
                        header: &raw.header,
                        parts: &raw.parts,
                        texts: &raw.texts,
                        full,
                    },
                    &folders,
                )
            })
            .collect())
    }

    /// Reads `messages` as deep as `depth`, in their order. Those gone are left out.
    pub(super) async fn read<'m>(
        &self,
        messages: &'m [Indexed],
        depth: Depth,
        lane: Lane,
        attempts: u32,
    ) -> Result<Vec<(&'m Indexed, Raw)>, Failure> {
        let mut read: HashMap<i64, Raw> = HashMap::with_capacity(messages.len());
        let items = parse::items(depth == Depth::Full);
        for chunk in messages.chunks(AT_ONCE) {
            for (folder, uids) in by_folder(chunk) {
                let here: HashMap<u32, i64> = chunk
                    .iter()
                    .filter(|message| message.folder == folder)
                    .map(|message| (message.uid, message.row))
                    .collect();
                let found = self
                    .sections(&folder, &uids, &items, lane, attempts)
                    .await?;
                let mut raws: HashMap<u32, Raw> = found
                    .into_iter()
                    .map(|mut fetched| {
                        let header = fetched
                            .section("HEADER")
                            .or_else(|| fetched.section("HEADER.FIELDS"))
                            .map(<[u8]>::to_vec)
                            .unwrap_or_default();
                        let raw = Raw {
                            header,
                            parts: fetched.parts.take().unwrap_or_default(),
                            texts: Vec::new(),
                        };
                        (fetched.uid, raw)
                    })
                    .collect();
                // Messages mostly have their text at the same section, so each section is asked
                // of all that have it.
                for (item, uids) in wanted(&raws, depth) {
                    let found = self.sections(&folder, &uids, &item, lane, attempts).await?;
                    let section = item
                        .split_once('[')
                        .and_then(|(_, rest)| rest.split_once(']'))
                        .map_or("", |(section, _)| section);
                    for fetched in found {
                        if let (Some(raw), Some(bytes)) =
                            (raws.get_mut(&fetched.uid), fetched.section(section))
                        {
                            raw.texts.push((section.to_owned(), bytes.to_vec()));
                        }
                    }
                }
                read.extend(
                    raws.into_iter()
                        .filter_map(|(uid, raw)| Some((*here.get(&uid)?, raw))),
                );
            }
        }
        Ok(messages
            .iter()
            .filter_map(|message| Some((message, read.remove(&message.row)?)))
            .collect())
    }

    /// Header `field` of each of `messages`, as a header block, leaving out those that are gone.
    pub(super) async fn header_fields(
        &self,
        messages: &[Indexed],
        field: &str,
        lane: Lane,
        attempts: u32,
    ) -> Result<Vec<Vec<u8>>, Failure> {
        let items = format!("UID BODY.PEEK[HEADER.FIELDS ({field})]");
        let mut read: HashMap<i64, Vec<u8>> = HashMap::with_capacity(messages.len());
        for (folder, uids) in by_folder(messages) {
            for fetched in self
                .sections(&folder, &uids, &items, lane, attempts)
                .await?
            {
                let row = messages
                    .iter()
                    .find(|message| message.folder == folder && message.uid == fetched.uid);
                if let (Some(row), Some(block)) = (row, fetched.section("HEADER.FIELDS")) {
                    read.insert(row.row, block.to_vec());
                }
            }
        }
        Ok(messages
            .iter()
            .filter_map(|message| read.remove(&message.row))
            .collect())
    }

    /// Fetches `items` of messages `uids` of `folder`.
    async fn sections(
        &self,
        folder: &str,
        uids: &[u32],
        items: &str,
        lane: Lane,
        attempts: u32,
    ) -> Result<Vec<icloud::Fetched>, Failure> {
        let validity = self.uid_validity(folder)?;
        let set = uid_set(uids);
        let (set, count) = (set.as_str(), uids.len());
        self.mail
            .call(lane, attempts, |mut session| async move {
                enter(&mut session, folder, validity).await?;
                let fetched = session.fetch(set, items, None).await?;
                if fetched.len() >= count {
                    return Ok(fetched);
                }
                // The folder may have been selected before these came to it.
                session.select(folder).await?;
                session.fetch(set, items, None).await
            })
            .await
    }

    /// Thread `id` as `messages`.
    fn fetched(&self, id: &str, messages: Vec<Parsed>) -> Result<Option<Fetched>, Failure> {
        if messages.is_empty() {
            return Ok(None);
        }
        Ok(Some(Fetched {
            id: id.to_owned(),
            version: self.index.thread_version(id)?,
            messages,
        }))
    }
}

/// The `FETCH` items for the text of the messages in `raws`, by UID, that `depth` reads, each
/// with the messages it's for.
fn wanted(raws: &HashMap<u32, Raw>, depth: Depth) -> BTreeMap<String, Vec<u32>> {
    let mut wanted: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for (uid, raw) in raws {
        match depth {
            Depth::Headers => {}
            Depth::Rows => {
                if let Some(part) = parse::preview(&raw.parts) {
                    let start = if part.mime_type == "text/html" {
                        HTML_START
                    } else {
                        PLAIN_START
                    };
                    let item = format!("UID BODY.PEEK[{}]<0.{start}>", part.section);
                    wanted.entry(item).or_default().push(*uid);
                }
            }
            Depth::Full => {
                for part in raw.parts.iter().filter(|part| parse::is_body(part)) {
                    let item = format!("UID BODY.PEEK[{}]", part.section);
                    wanted.entry(item).or_default().push(*uid);
                }
            }
        }
    }
    wanted
}
