//! What this Mac knows of the mailbox: one row per message, in a small database of its own
//! beside the store's.
//!
//! IMAP names a message by its folder and its UID there, and gives it another when it moves. The
//! store needs an id that stays, conversations, and a feed of what changed, none of which IMAP
//! has. The index keeps all three:
//!
//! - A message's id is a hash of its `Message-ID` and size, which a move leaves alone. Copies
//!   that hash the same (a message moved by copying, before the first is deleted) are told apart
//!   by a suffix.
//! - A conversation is what its messages' `References` tie together. `links` remembers which
//!   conversation every Message-ID ever seen or referred to is in, so the order messages are
//!   read in doesn't matter.
//! - Every change takes the next version. The feed since a version is every row changed since,
//!   and every id gone since. Nothing is lost when Exo quits between a round's end and the
//!   store's writes, because the store says which version it has.
//!
//! A folder is first listed by its UIDs, flags, dates and sizes, which is quick even for a big
//! one. Headers, which ids and conversations need, are read as messages are listed, newest first,
//! and the rest a few at a time ([`Index::unread`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use gmail::mime::fnv1a;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use super::folders::{Folders, Mark};

/// Bumped when the tables change. The index is made again from the mailbox then.
const SCHEMA: i64 = 1;

const TABLES: &str = "
CREATE TABLE meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE folders (
    name TEXT PRIMARY KEY,
    uid_validity INTEGER NOT NULL,
    uid_next INTEGER NOT NULL,
    messages INTEGER NOT NULL,
    unseen INTEGER NOT NULL,
    modseq INTEGER
) WITHOUT ROWID;
CREATE TABLE messages (
    row INTEGER PRIMARY KEY,
    folder TEXT NOT NULL,
    uid INTEGER NOT NULL,
    date INTEGER NOT NULL,
    size INTEGER NOT NULL,
    flags TEXT NOT NULL,
    id TEXT UNIQUE,
    thread TEXT,
    message_id TEXT,
    sender TEXT NOT NULL DEFAULT '',
    subject TEXT NOT NULL DEFAULT '',
    bulk INTEGER NOT NULL DEFAULT 0,
    arrived INTEGER NOT NULL DEFAULT 0,
    version INTEGER NOT NULL,
    changed INTEGER NOT NULL DEFAULT 0,
    UNIQUE (folder, uid)
);
CREATE INDEX messages_by_thread ON messages (thread);
CREATE INDEX messages_by_date ON messages (date, row);
CREATE INDEX messages_by_message_id ON messages (message_id);
CREATE INDEX messages_by_change ON messages (changed);
CREATE TABLE gone (id TEXT PRIMARY KEY, thread TEXT NOT NULL, version INTEGER NOT NULL)
    WITHOUT ROWID;
CREATE INDEX gone_by_thread ON gone (thread);
CREATE TABLE links (message_id TEXT PRIMARY KEY, thread TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE served (thread TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE marks (id TEXT NOT NULL, mark TEXT NOT NULL, PRIMARY KEY (id, mark)) WITHOUT ROWID;
CREATE TABLE sent (draft TEXT PRIMARY KEY) WITHOUT ROWID;
";

const COLUMNS: &str =
    "row, folder, uid, date, size, flags, id, thread, message_id, sender, subject, bulk, version";

/// The account's index.
pub(super) struct Index(Mutex<Connection>);

/// A message the index knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Indexed {
    pub row: i64,
    pub folder: String,
    pub uid: u32,
    /// When the mailbox received it, in epoch milliseconds.
    pub date: i64,
    pub size: u32,
    /// Its flags and keywords, and the marks only this Mac keeps.
    pub flags: Vec<String>,
    /// Empty until its headers are read, as `thread` is.
    pub id: String,
    pub thread: String,
    /// Its `Message-ID`, without the angle brackets.
    pub message_id: Option<String>,
    pub sender: String,
    pub subject: String,
    /// It says it was sent to a list, or by a machine.
    pub bulk: bool,
    pub version: u64,
}

impl Indexed {
    /// Whether it has `flag`, in any case.
    pub fn has(&self, flag: &str) -> bool {
        self.flags.iter().any(|has| has.eq_ignore_ascii_case(flag))
    }

    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            row: row.get(0)?,
            folder: row.get(1)?,
            uid: row.get(2)?,
            date: row.get(3)?,
            size: row.get(4)?,
            flags: split(&row.get::<_, String>(5)?),
            id: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            thread: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
            message_id: row.get(8)?,
            sender: row.get(9)?,
            subject: row.get(10)?,
            bulk: row.get(11)?,
            version: unsigned(row.get(12)?),
        })
    }
}

/// A message as a folder's listing has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Listed {
    pub uid: u32,
    pub date: i64,
    pub size: u32,
    pub flags: Vec<String>,
}

/// What a message's headers say of who it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Headers {
    /// Its `Message-ID`, without the angle brackets.
    pub message_id: Option<String>,
    /// The messages it answers, the first of the conversation first.
    pub references: Vec<String>,
    pub sender: String,
    pub subject: String,
    pub bulk: bool,
}

/// A folder as the last round left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Known {
    pub uid_validity: u32,
    pub uid_next: u32,
    pub messages: u32,
    pub unseen: u32,
    pub modseq: Option<u64>,
}

/// Which messages a listing is of.
#[derive(Debug, Clone, Default)]
pub(super) struct Filter {
    /// Only those in these folders.
    pub folders: Vec<String>,
    /// Only those with this flag or keyword.
    pub flag: Option<String>,
}

/// What changed since a version.
#[derive(Debug, Default)]
pub(super) struct Feed {
    /// The messages that came or changed, and whether each came.
    pub changed: Vec<(Indexed, bool)>,
    /// The messages gone, by id, thread and version.
    pub gone: Vec<(String, String, u64)>,
    /// The version the feed goes up to.
    pub version: u64,
}

impl Index {
    /// Opens the index at `path`, making it anew when there's none, when an older Exo made it,
    /// or when it can't be read: everything in it comes from the mailbox.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        match Self::try_open(path) {
            Ok(index) => Ok(index),
            Err(error) => {
                log::warn!("making the mailbox index again: {error}");
                for suffix in ["", "-wal", "-shm", "-journal"] {
                    let mut file = path.as_os_str().to_owned();
                    file.push(suffix);
                    let _ = std::fs::remove_file(file);
                }
                Self::try_open(path)
            }
        }
    }

    fn try_open(path: &Path) -> rusqlite::Result<Self> {
        let mut connection = Connection::open(path)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        let schema: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if schema != SCHEMA {
            let write = connection.transaction()?;
            clear(&write)?;
            write.commit()?;
        }
        Ok(Self(Mutex::new(connection)))
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().expect("the index lock is never poisoned")
    }

    /// Runs `work` in one transaction.
    fn write<T>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let mut connection = self.lock();
        let write = connection.transaction()?;
        let value = work(&write)?;
        write.commit()?;
        Ok(value)
    }

    /// Which making of the index this is. A version means something only within one.
    pub fn epoch(&self) -> rusqlite::Result<u64> {
        meta(&self.lock(), "epoch")
    }

    /// The newest version.
    pub fn version(&self) -> rusqlite::Result<u64> {
        meta(&self.lock(), "version")
    }

    /// Whether the mailbox has been listed once, so that what's new from now on has arrived.
    pub fn is_ready(&self) -> rusqlite::Result<bool> {
        Ok(meta(&self.lock(), "ready")? == 1)
    }

    /// The mailbox has been listed.
    pub fn set_ready(&self) -> rusqlite::Result<()> {
        self.write(|write| set_meta(write, "ready", 1))
    }

    /// Every folder, as the last round left it.
    pub fn folders(&self) -> rusqlite::Result<HashMap<String, Known>> {
        self.lock()
            .prepare_cached(
                "SELECT name, uid_validity, uid_next, messages, unseen, modseq FROM folders",
            )?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    Known {
                        uid_validity: row.get(1)?,
                        uid_next: row.get(2)?,
                        messages: row.get(3)?,
                        unseen: row.get(4)?,
                        modseq: row.get::<_, Option<i64>>(5)?.map(unsigned),
                    },
                ))
            })?
            .collect()
    }

    /// Folder `name` was read, and is as `known` says.
    pub fn set_folder(&self, name: &str, known: Known) -> rusqlite::Result<()> {
        self.lock()
            .prepare_cached("INSERT OR REPLACE INTO folders VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?
            .execute(params![
                name,
                known.uid_validity,
                known.uid_next,
                known.messages,
                known.unseen,
                known.modseq.map(signed),
            ])
            .map(drop)
    }

    /// Folder `name` is gone, and what was in it with it.
    pub fn remove_folder(&self, name: &str) -> rusqlite::Result<()> {
        let uids = self.uids(name)?;
        self.write(|write| {
            remove(write, name, &uids)?;
            write.execute("DELETE FROM folders WHERE name = ?1", [name])?;
            Ok(())
        })
    }

    /// The UIDs of the messages in `folder`.
    pub fn uids(&self, folder: &str) -> rusqlite::Result<Vec<u32>> {
        self.lock()
            .prepare_cached("SELECT uid FROM messages WHERE folder = ?1 ORDER BY uid")?
            .query_map([folder], |row| row.get(0))?
            .collect()
    }

    /// Adds the messages `listed` in `folder`, which `arrived` when the mailbox was listed
    /// before they came. One already there stays as it is.
    pub fn add(&self, folder: &str, listed: &[Listed], arrived: bool) -> rusqlite::Result<()> {
        if listed.is_empty() {
            return Ok(());
        }
        self.write(|write| {
            let version = next_version(write)?;
            let mut insert = write.prepare_cached(
                "INSERT OR IGNORE INTO messages
                     (folder, uid, date, size, flags, arrived, version)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for message in listed {
                insert.execute(params![
                    folder,
                    message.uid,
                    message.date,
                    message.size,
                    joined(&message.flags),
                    arrived,
                    signed(version),
                ])?;
            }
            Ok(())
        })
    }

    /// Messages `uids` of `folder` aren't there any more.
    pub fn remove(&self, folder: &str, uids: &[u32]) -> rusqlite::Result<()> {
        if uids.is_empty() {
            return Ok(());
        }
        self.write(|write| remove(write, folder, uids))
    }

    /// Messages of `folder` have these flags now, by UID.
    pub fn set_flags(&self, folder: &str, flags: &[(u32, Vec<String>)]) -> rusqlite::Result<()> {
        self.write(|write| {
            let mut version = None;
            let mut read = write.prepare_cached(
                "SELECT row, flags, thread FROM messages WHERE folder = ?1 AND uid = ?2",
            )?;
            for (uid, now) in flags {
                let found: Option<(i64, String, Option<String>)> = read
                    .query_row(params![folder, uid], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })
                    .optional()?;
                let Some((row, before, thread)) = found else {
                    continue;
                };
                let after = joined(now);
                if before == after {
                    continue;
                }
                let version = match version {
                    Some(version) => version,
                    None => *version.insert(next_version(write)?),
                };
                // The store hears of a change to a conversation it has, and of a star put on
                // any. That an old message it never asked for was read elsewhere is no news.
                let starred =
                    |flags: &str| split(flags).iter().any(|flag| is_flag(flag, "\\Flagged"));
                let tell =
                    is_served(write, thread.as_deref())? || (starred(&after) && !starred(&before));
                write
                    .prepare_cached(
                        "UPDATE messages SET flags = ?2, version = ?3,
                             changed = CASE WHEN ?4 THEN ?3 ELSE changed END
                         WHERE row = ?1",
                    )?
                    .execute(params![row, after, signed(version), tell])?;
            }
            Ok(())
        })
    }

    /// Message `row` is in `folder` now, as `uid`.
    pub fn relocate(&self, row: i64, folder: &str, uid: u32) -> rusqlite::Result<()> {
        self.write(|write| {
            let version = signed(next_version(write)?);
            // Sync may have found it there first, before its headers said which message it is.
            write.execute(
                "DELETE FROM messages WHERE folder = ?1 AND uid = ?2 AND row <> ?3",
                params![folder, uid, row],
            )?;
            write.execute(
                "UPDATE messages SET folder = ?2, uid = ?3, version = ?4, changed = ?4
                 WHERE row = ?1",
                params![row, folder, uid, version],
            )?;
            Ok(())
        })
    }

    /// Gives message `id` a mark that only this Mac keeps, or takes it away.
    pub fn set_mark(&self, id: &str, mark: Mark, on: bool) -> rusqlite::Result<()> {
        self.write(|write| {
            let changed = if on {
                write.execute(
                    "INSERT OR IGNORE INTO marks VALUES (?1, ?2)",
                    params![id, mark.keyword()],
                )?
            } else {
                write.execute(
                    "DELETE FROM marks WHERE id = ?1 AND mark = ?2",
                    params![id, mark.keyword()],
                )?
            };
            if changed > 0 {
                let version = signed(next_version(write)?);
                write.execute(
                    "UPDATE messages SET version = ?2, changed = ?2 WHERE id = ?1",
                    params![id, version],
                )?;
            }
            Ok(())
        })
    }

    /// The headers of the messages at these rows are read: each gets its id and conversation.
    pub fn identify(&self, read: &[(i64, Headers)]) -> rusqlite::Result<()> {
        if read.is_empty() {
            return Ok(());
        }
        self.write(|write| {
            let version = next_version(write)?;
            for (row, headers) in read {
                identify(write, *row, headers, version)?;
            }
            Ok(())
        })
    }

    /// Up to `limit` messages whose headers aren't read yet: those that just arrived first, then
    /// the newest.
    pub fn unread(&self, arrived: bool, limit: u32) -> rusqlite::Result<Vec<Indexed>> {
        self.lock()
            .prepare_cached(&format!(
                "SELECT {COLUMNS} FROM messages WHERE id IS NULL AND (arrived OR changed > 0 OR ?1)
                 ORDER BY date DESC, row DESC LIMIT ?2"
            ))?
            .query_map(params![!arrived, limit], Indexed::read)?
            .collect()
    }

    /// What changed since `since`.
    pub fn feed(&self, since: u64) -> rusqlite::Result<Feed> {
        let connection = self.lock();
        let since = signed(since);
        let mut changed: Vec<(Indexed, bool)> = connection
            .prepare_cached(&format!(
                "SELECT {COLUMNS}, arrived FROM messages
                 WHERE changed > ?1 AND id IS NOT NULL ORDER BY changed, row"
            ))?
            .query_map([since], |row| Ok((Indexed::read(row)?, row.get(13)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (message, _) in &mut changed {
            add_marks(&connection, message)?;
        }
        let gone = connection
            .prepare_cached("SELECT id, thread, version FROM gone WHERE version > ?1")?
            .query_map([since], |row| {
                Ok((row.get(0)?, row.get(1)?, unsigned(row.get(2)?)))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Feed {
            changed,
            gone,
            version: meta(&connection, "version")?,
        })
    }

    /// Conversation `thread`'s messages, oldest first. The store has it from now on.
    pub fn thread(&self, thread: &str) -> rusqlite::Result<Vec<Indexed>> {
        let connection = self.lock();
        connection
            .prepare_cached("INSERT OR IGNORE INTO served VALUES (?1)")?
            .execute([thread])?;
        read_all(&connection, "thread = ?1 ORDER BY date, row", [thread])
    }

    /// Message `id`.
    pub fn message(&self, id: &str) -> rusqlite::Result<Option<Indexed>> {
        let connection = self.lock();
        Ok(read_all(&connection, "id = ?1", [id])?.pop())
    }

    /// The messages at `rows`, in no order.
    pub fn at(&self, rows: &[i64]) -> rusqlite::Result<Vec<Indexed>> {
        let connection = self.lock();
        let mut found = Vec::with_capacity(rows.len());
        for row in rows {
            found.extend(read_all(&connection, "row = ?1", [row])?);
        }
        Ok(found)
    }

    /// Up to `limit` messages `filter` passes from before `before` (a date and a row), newest
    /// first.
    pub fn page(
        &self,
        filter: &Filter,
        before: (i64, i64),
        limit: u32,
    ) -> rusqlite::Result<Vec<Indexed>> {
        let folders = serde_json::json!(filter.folders).to_string();
        let flag = filter.flag.as_deref().unwrap_or_default();
        let connection = self.lock();
        read_all(
            &connection,
            "(date, row) < (?1, ?2)
             AND folder IN (SELECT value FROM json_each(?3))
             AND (?4 = '' OR instr(lower(' ' || flags || ' '), lower(' ' || ?4 || ' ')) > 0
                  OR EXISTS (SELECT 1 FROM marks WHERE marks.id = messages.id AND mark = ?4))
             ORDER BY date DESC, row DESC LIMIT ?5",
            params![before.0, before.1, folders, flag, limit],
        )
    }

    /// Whether `filter` passes a message of `message`'s conversation newer than it.
    pub fn has_newer(&self, filter: &Filter, message: &Indexed) -> rusqlite::Result<bool> {
        let connection = self.lock();
        let newer = read_all(
            &connection,
            "thread = ?1 AND (date, row) > (?2, ?3)",
            params![message.thread, message.date, message.row],
        )?;
        Ok(newer.iter().any(|newer| {
            filter.folders.contains(&newer.folder)
                && filter.flag.as_ref().is_none_or(|flag| newer.has(flag))
        }))
    }

    /// The messages in `folder` with these UIDs.
    pub fn find(&self, folder: &str, uids: &[u32]) -> rusqlite::Result<Vec<Indexed>> {
        let uids = serde_json::json!(uids).to_string();
        let connection = self.lock();
        read_all(
            &connection,
            "folder = ?1 AND uid IN (SELECT value FROM json_each(?2))",
            [folder, &uids],
        )
    }

    /// Conversation `thread`'s version: that of the last change to its messages, one that left
    /// included.
    pub fn thread_version(&self, thread: &str) -> rusqlite::Result<u64> {
        self.lock()
            .prepare_cached(
                "SELECT max((SELECT coalesce(max(version), 0) FROM messages WHERE thread = ?1),
                            (SELECT coalesce(max(version), 0) FROM gone WHERE thread = ?1))",
            )?
            .query_row([thread], |row| row.get(0))
            .map(unsigned)
    }

    /// `draft`, this version of a draft, went to the outgoing server, which took it.
    pub fn set_sent(&self, draft: &str) -> rusqlite::Result<()> {
        self.lock()
            .execute("INSERT OR IGNORE INTO sent VALUES (?1)", [draft])
            .map(drop)
    }

    /// Whether `draft`, this version of a draft, went to the outgoing server.
    pub fn was_sent(&self, draft: &str) -> rusqlite::Result<bool> {
        self.lock()
            .prepare_cached("SELECT 1 FROM sent WHERE draft = ?1")?
            .exists([draft])
    }

    /// Drops the messages in folders `folders` doesn't read, which it may have read before.
    pub fn keep_folders(&self, folders: &Folders) -> rusqlite::Result<()> {
        for name in self.folders()?.into_keys() {
            if !folders.is_read(&name) {
                self.remove_folder(&name)?;
            }
        }
        Ok(())
    }
}

/// Empties the index, or makes it, under a new epoch.
fn clear(write: &Transaction<'_>) -> rusqlite::Result<()> {
    // The old versions stay behind, so whatever the store kept is older than what's read next.
    let version = meta(write, "version").unwrap_or_default();
    for table in [
        "meta", "folders", "messages", "gone", "links", "served", "marks", "sent",
    ] {
        write.execute_batch(&format!("DROP TABLE IF EXISTS {table};"))?;
    }
    write.execute_batch(TABLES)?;
    let now = unsigned(jiff::Timestamp::now().as_millisecond());
    set_meta(write, "epoch", now.max(version + 1))?;
    set_meta(write, "version", now.max(version + 1))?;
    write.pragma_update(None, "user_version", SCHEMA)
}

fn meta(connection: &Connection, key: &str) -> rusqlite::Result<u64> {
    connection
        .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
        .query_row([key], |row| row.get(0))
        .optional()
        .map(|value| value.map_or(0, unsigned))
}

fn set_meta(write: &Transaction<'_>, key: &str, value: u64) -> rusqlite::Result<()> {
    write
        .prepare_cached("INSERT OR REPLACE INTO meta VALUES (?1, ?2)")?
        .execute(params![key, signed(value)])
        .map(drop)
}

fn next_version(write: &Transaction<'_>) -> rusqlite::Result<u64> {
    let version = meta(write, "version")? + 1;
    set_meta(write, "version", version)?;
    Ok(version)
}

fn is_served(write: &Transaction<'_>, thread: Option<&str>) -> rusqlite::Result<bool> {
    write
        .prepare_cached("SELECT 1 FROM served WHERE thread = ?1")?
        .exists([thread])
}

fn remove(write: &Transaction<'_>, folder: &str, uids: &[u32]) -> rusqlite::Result<()> {
    if uids.is_empty() {
        return Ok(());
    }
    let version = signed(next_version(write)?);
    let mut delete = write.prepare_cached(
        "DELETE FROM messages WHERE folder = ?1 AND uid = ?2 RETURNING id, thread",
    )?;
    let mut note = write.prepare_cached("INSERT OR REPLACE INTO gone VALUES (?1, ?2, ?3)")?;
    for uid in uids {
        let removed: Option<(Option<String>, Option<String>)> = delete
            .query_row(params![folder, uid], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        if let Some((Some(id), Some(thread))) = removed {
            note.execute(params![id, thread, version])?;
        }
    }
    Ok(())
}

fn identify(
    write: &Transaction<'_>,
    row: i64,
    headers: &Headers,
    version: u64,
) -> rusqlite::Result<()> {
    let found: Option<(i64, i64, bool, i64)> = write
        .prepare_cached(
            "SELECT date, size, arrived, changed FROM messages WHERE row = ?1 AND id IS NULL",
        )?
        .query_row([row], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?;
    let Some((date, size, arrived, changed)) = found else {
        return Ok(());
    };
    let whose = headers
        .message_id
        .clone()
        .unwrap_or_else(|| format!("{date} {} {}", headers.sender, headers.subject));
    let base = format!("{:016x}", fnv1a(format!("{whose}\n{size}").as_bytes()));
    let mut id = base.clone();
    let mut taken = write.prepare_cached("SELECT 1 FROM messages WHERE id = ?1")?;
    for copy in 1.. {
        if !taken.exists([&id])? {
            break;
        }
        id = format!("{base}-{copy}");
    }
    let thread = match conversation(write, headers)? {
        Some(thread) => thread,
        None => {
            let root = headers.references.first().or(headers.message_id.as_ref());
            format!(
                "{:016x}",
                fnv1a(format!("thread\n{}", root.unwrap_or(&whose)).as_bytes())
            )
        }
    };
    let mut link = write.prepare_cached("INSERT OR IGNORE INTO links VALUES (?1, ?2)")?;
    for linked in headers.references.iter().chain(&headers.message_id) {
        link.execute([linked, &thread])?;
    }
    // One that was just here is the same message, back from another folder.
    let moved = write
        .prepare_cached("DELETE FROM gone WHERE id = ?1")?
        .execute([&id])?
        > 0;
    let tell = arrived || moved || changed > 0 || is_served(write, Some(&thread))?;
    write
        .prepare_cached(
            "UPDATE messages SET id = ?2, thread = ?3, message_id = ?4, sender = ?5, subject = ?6,
                 bulk = ?7, arrived = ?8, version = ?9, changed = CASE WHEN ?10 THEN ?9 ELSE 0 END
             WHERE row = ?1",
        )?
        .execute(params![
            row,
            id,
            thread,
            headers.message_id,
            headers.sender,
            headers.subject,
            headers.bulk,
            arrived && !moved,
            signed(version),
            tell,
        ])?;
    Ok(())
}

/// The conversation a message with `headers` belongs to: the one it's known by itself, or the
/// one of the nearest message it answers.
fn conversation(write: &Transaction<'_>, headers: &Headers) -> rusqlite::Result<Option<String>> {
    let mut read = write.prepare_cached("SELECT thread FROM links WHERE message_id = ?1")?;
    for message_id in headers
        .message_id
        .iter()
        .chain(headers.references.iter().rev())
    {
        let thread = read.query_row([message_id], |row| row.get(0)).optional()?;
        if thread.is_some() {
            return Ok(thread);
        }
    }
    Ok(None)
}

fn read_all(
    connection: &Connection,
    condition: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<Indexed>> {
    let mut messages: Vec<Indexed> = connection
        .prepare_cached(&format!("SELECT {COLUMNS} FROM messages WHERE {condition}"))?
        .query_map(params, Indexed::read)?
        .collect::<rusqlite::Result<_>>()?;
    for message in &mut messages {
        add_marks(connection, message)?;
    }
    Ok(messages)
}

fn add_marks(connection: &Connection, message: &mut Indexed) -> rusqlite::Result<()> {
    let marks: Vec<String> = connection
        .prepare_cached("SELECT mark FROM marks WHERE id = ?1")?
        .query_map([&message.id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    message.flags.extend(marks);
    Ok(())
}

/// Flags as they're kept: sorted, with a space between. `\Recent` is about the session.
fn joined(flags: &[String]) -> String {
    let mut flags: Vec<&str> = flags
        .iter()
        .map(String::as_str)
        .filter(|flag| !is_flag(flag, "\\Recent"))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    flags.sort_unstable();
    flags.join(" ")
}

fn split(flags: &str) -> Vec<String> {
    flags.split_whitespace().map(str::to_owned).collect()
}

fn is_flag(flag: &str, name: &str) -> bool {
    flag.eq_ignore_ascii_case(name)
}

fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn unsigned(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

/// `messages`' UIDs by folder.
pub(super) fn by_folder<'a>(
    messages: impl IntoIterator<Item = &'a Indexed>,
) -> BTreeMap<String, Vec<u32>> {
    let mut folders: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for message in messages {
        folders
            .entry(message.folder.clone())
            .or_default()
            .push(message.uid);
    }
    folders
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(std::path::PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "exo-icloud-index-{name}-{}.sqlite3",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    fn listed(uid: u32, date: i64) -> Listed {
        Listed {
            uid,
            date,
            size: 100,
            flags: vec![],
        }
    }

    fn headers(message_id: &str, references: &[&str]) -> Headers {
        Headers {
            message_id: Some(message_id.into()),
            references: references.iter().map(|id| (*id).to_owned()).collect(),
            ..Headers::default()
        }
    }

    /// Reads the headers of every message there is, by UID.
    fn identify_all(index: &Index, by_uid: &[(u32, Headers)]) {
        let read: Vec<(i64, Headers)> = index
            .unread(false, 100)
            .unwrap()
            .into_iter()
            .filter_map(|message| {
                let (_, headers) = by_uid.iter().find(|(uid, _)| *uid == message.uid)?;
                Some((message.row, headers.clone()))
            })
            .collect();
        index.identify(&read).unwrap();
    }

    fn only(index: &Index, folder: &str) -> Indexed {
        let uids = index.uids(folder).unwrap();
        assert_eq!(uids.len(), 1);
        index.find(folder, &uids).unwrap().remove(0)
    }

    #[test]
    fn a_message_keeps_its_id_when_it_moves() {
        let temp = Temp::new("move");
        let index = Index::open(&temp.0).unwrap();
        index.add("INBOX", &[listed(1, 10)], false).unwrap();
        identify_all(&index, &[(1, headers("a@x", &[]))]);
        let before = only(&index, "INBOX");
        let since = index.version().unwrap();
        // Another app moved it: gone from one folder, new in the other.
        index.remove("INBOX", &[1]).unwrap();
        index.add("Archive", &[listed(7, 10)], true).unwrap();
        identify_all(&index, &[(7, headers("a@x", &[]))]);
        let after = only(&index, "Archive");
        assert_eq!((&after.id, &after.thread), (&before.id, &before.thread));
        let feed = index.feed(since).unwrap();
        assert!(feed.gone.is_empty(), "it isn't gone");
        assert_eq!(feed.changed.len(), 1);
        assert!(!feed.changed[0].1, "nor did it arrive");
    }

    #[test]
    fn copies_are_told_apart() {
        let temp = Temp::new("copies");
        let index = Index::open(&temp.0).unwrap();
        index.add("INBOX", &[listed(1, 10)], false).unwrap();
        index.add("Work", &[listed(2, 10)], false).unwrap();
        identify_all(
            &index,
            &[(1, headers("a@x", &[])), (2, headers("a@x", &[]))],
        );
        let (one, two) = (only(&index, "INBOX"), only(&index, "Work"));
        assert_ne!(one.id, two.id);
        assert_eq!(one.thread, two.thread);
    }

    #[test]
    fn conversations_come_together_in_any_order() {
        let chain = [
            (1, headers("a@x", &[])),
            (2, headers("b@x", &["a@x"])),
            (3, headers("c@x", &["a@x", "b@x"])),
            (4, headers("other@x", &[])),
        ];
        for order in [[1, 2, 3, 4], [3, 1, 4, 2], [4, 3, 2, 1]] {
            let temp = Temp::new("threads");
            let index = Index::open(&temp.0).unwrap();
            for uid in order {
                index.add("INBOX", &[listed(uid, 10)], false).unwrap();
                identify_all(&index, &chain);
            }
            let thread = |uid| index.find("INBOX", &[uid]).unwrap()[0].thread.clone();
            assert_eq!(thread(1), thread(2), "{order:?}");
            assert_eq!(thread(2), thread(3), "{order:?}");
            assert_ne!(thread(1), thread(4), "{order:?}");
        }
    }

    #[test]
    fn the_feed_tells_of_what_the_store_has_and_of_what_is_new() {
        let temp = Temp::new("feed");
        let index = Index::open(&temp.0).unwrap();
        index
            .add("INBOX", &[listed(1, 10), listed(2, 20)], false)
            .unwrap();
        identify_all(
            &index,
            &[(1, headers("a@x", &[])), (2, headers("b@x", &[]))],
        );
        let since = index.version().unwrap();
        let had = index.find("INBOX", &[1]).unwrap().remove(0);
        index.thread(&had.thread).unwrap();
        let seen = vec!["\\Seen".to_owned()];
        index
            .set_flags("INBOX", &[(1, seen.clone()), (2, seen.clone())])
            .unwrap();
        let feed = index.feed(since).unwrap();
        let ids: Vec<&str> = feed
            .changed
            .iter()
            .map(|(row, _)| row.id.as_str())
            .collect();
        assert_eq!(ids, [had.id.as_str()], "only the one the store has");

        let since = feed.version;
        assert!(index.feed(since).unwrap().changed.is_empty());
        index.set_flags("INBOX", &[(1, seen)]).unwrap();
        assert!(index.feed(since).unwrap().changed.is_empty(), "no change");
        index
            .set_flags("INBOX", &[(2, vec!["\\Flagged".into()])])
            .unwrap();
        assert_eq!(
            index.feed(since).unwrap().changed.len(),
            1,
            "a star is news"
        );
        index.add("INBOX", &[listed(3, 30)], true).unwrap();
        identify_all(&index, &[(3, headers("c@x", &[]))]);
        index.remove("INBOX", &[1]).unwrap();
        let feed = index.feed(since).unwrap();
        assert_eq!(
            feed.changed.iter().filter(|(_, arrived)| *arrived).count(),
            1
        );
        assert_eq!(feed.gone.len(), 1);
        assert_eq!(feed.gone[0].0, had.id);
    }

    #[test]
    fn pages_go_from_the_newest_down() {
        let temp = Temp::new("pages");
        let index = Index::open(&temp.0).unwrap();
        index
            .add(
                "INBOX",
                &[listed(1, 10), listed(2, 30), listed(3, 30)],
                false,
            )
            .unwrap();
        index.add("Junk", &[listed(1, 40)], false).unwrap();
        let filter = Filter {
            folders: vec!["INBOX".into()],
            flag: None,
        };
        let page = index.page(&filter, (i64::MAX, i64::MAX), 2).unwrap();
        assert_eq!(page.iter().map(|row| row.uid).collect::<Vec<_>>(), [3, 2]);
        let last = page.last().unwrap();
        let page = index.page(&filter, (last.date, last.row), 2).unwrap();
        assert_eq!(page.iter().map(|row| row.uid).collect::<Vec<_>>(), [1]);
        index
            .set_flags("INBOX", &[(1, vec!["\\Flagged".into()])])
            .unwrap();
        let starred = Filter {
            flag: Some("\\Flagged".into()),
            ..filter
        };
        let page = index.page(&starred, (i64::MAX, i64::MAX), 5).unwrap();
        assert_eq!(page.iter().map(|row| row.uid).collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn marks_kept_here_follow_the_message() {
        let temp = Temp::new("marks");
        let index = Index::open(&temp.0).unwrap();
        index.add("INBOX", &[listed(1, 10)], false).unwrap();
        identify_all(&index, &[(1, headers("a@x", &[]))]);
        let message = only(&index, "INBOX");
        index.set_mark(&message.id, Mark::Snoozed, true).unwrap();
        index.relocate(message.row, "Archive", 4).unwrap();
        assert!(only(&index, "Archive").has(Mark::Snoozed.keyword()));
        index.set_mark(&message.id, Mark::Snoozed, false).unwrap();
        assert!(!only(&index, "Archive").has(Mark::Snoozed.keyword()));
    }

    #[test]
    fn starting_over_makes_a_new_epoch_and_newer_versions() {
        let temp = Temp::new("reset");
        let index = Index::open(&temp.0).unwrap();
        index.add("INBOX", &[listed(1, 10)], false).unwrap();
        let (epoch, version) = (index.epoch().unwrap(), index.version().unwrap());
        index.write(clear).unwrap();
        assert!(index.epoch().unwrap() > epoch);
        assert!(index.version().unwrap() > version);
        assert!(index.uids("INBOX").unwrap().is_empty());
        std::fs::write(&temp.0, b"not a database at all, whatever it says").unwrap();
        drop(index);
        assert!(Index::open(&temp.0).is_ok(), "a broken file is replaced");
    }
}
