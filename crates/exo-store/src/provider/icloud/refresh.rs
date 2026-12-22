//! Keeping the index up to date with the mailbox, and telling the store what changed.
//!
//! A round asks for every folder's counters at once, and reads on only in the folders whose
//! counters moved: the messages with UIDs past the last one seen, the flags that changed, and,
//! when the count doesn't add up, which messages are gone. What's gone is taken out of every
//! folder before the headers of what's new are read, so a message another app moved is
//! recognized as the one that left.
//!
//! With `CONDSTORE` the server says which flags changed. Without it a folder's counters tell of
//! mail read or unread, but not of a star, so the newest of the Inbox is looked at every round,
//! and the rest one folder at a time.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use icloud::{Status, uid_set};
use jiff::Timestamp;

use super::ICloud;
use super::calls::enter;
use super::folders::{Folders, Role};
use super::index::{Headers, Indexed, Known, Listed, by_folder};
use super::parse;
use crate::api::Failure;
use crate::error::{ProviderError, Result};
use crate::model::Label;
use crate::provider::{Changes, Cursors, Labels};
use crate::quota::Lane;
use crate::sync::ATTEMPTS;

/// The cursor scope of the index's feed.
const FEED: &str = "feed";
/// UIDs a listing asks for at once.
const LISTED: u32 = 10_000;
/// Messages whose headers are read at once.
const HEADERS: usize = 250;
/// Older messages whose headers a round reads, besides those that just came.
const PER_ROUND: u32 = 2_000;
/// How many of the Inbox's newest messages have their flags looked at every round, on a server
/// that doesn't say what changed.
const WATCHED: usize = 300;
/// How often such a server's folders are read whole, one at a time.
const ROTATION: Duration = Duration::from_secs(5 * 60);
/// More changes than this in a round means the cache is too far behind to patch, so sync starts
/// over.
const MAX_CHANGES: usize = 10_000;

/// Which folder's flags are read whole next, and when the last was.
#[derive(Debug, Default)]
pub(super) struct Rotation {
    next: usize,
    last: Option<Instant>,
}

impl Rotation {
    /// Whose turn it is among `count` folders, when it's time.
    fn turn(&mut self, count: usize) -> Option<usize> {
        if count == 0 || self.last.is_some_and(|last| last.elapsed() < ROTATION) {
            return None;
        }
        self.last = Some(Instant::now());
        let turn = self.next % count;
        self.next = turn + 1;
        Some(turn)
    }
}

/// How much of a folder's flags to read again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flags {
    /// None changed.
    Same,
    /// Those that changed since this.
    Since(u64),
    /// The newest messages'.
    Newest,
    /// All of them.
    All,
}

impl ICloud {
    /// Reads the folders again.
    pub(super) async fn load(&self, lane: Lane) -> Result<Arc<Folders>, Failure> {
        let listed = self
            .mail
            .call(lane, ATTEMPTS, |mut session| async move {
                session.folders().await
            })
            .await?;
        let folders = Arc::new(Folders::new(&listed));
        *self
            .folders
            .write()
            .expect("the folders lock is never poisoned") = Some(folders.clone());
        Ok(folders)
    }

    /// The folders as last read, reading them first if they haven't been yet.
    pub(super) async fn folders(&self) -> Result<Arc<Folders>, Failure> {
        let known = self
            .folders
            .read()
            .expect("the folders lock is never poisoned")
            .clone();
        match known {
            Some(folders) => Ok(folders),
            None => self.load(Lane::Show).await,
        }
    }

    /// Makes the user's folder `title`, whose levels `/` separates, and returns its label.
    pub(super) async fn create_folder(&self, title: &str) -> Result<Label> {
        let title = title.trim();
        let named = self
            .mail
            .call(Lane::Act, ATTEMPTS, |mut session| async move {
                let delimiter = session
                    .folders()
                    .await?
                    .iter()
                    .find_map(|folder| folder.delimiter)
                    .unwrap_or('/');
                session
                    .create_titled(&title.replace('/', &delimiter.to_string()))
                    .await
            })
            .await?;
        let folders = self.load(Lane::Act).await?;
        folders.user_label(&named).ok_or_else(|| {
            Failure::Permanent(ProviderError::ICloud(icloud::Error::Protocol(format!(
                "{title} was made and isn't listed"
            ))))
            .into()
        })
    }

    /// The account's labels, read again.
    pub(super) async fn labels(&self) -> Result<Labels> {
        Ok(self.load(Lane::Show).await?.label_list())
    }

    /// The cursor at the mailbox now, once all of it is listed.
    pub(super) async fn start(&self) -> Result<Cursors> {
        self.refresh(Lane::Show).await?;
        self.index.set_ready().map_err(Failure::from)?;
        Ok(cursor(
            self.index.epoch().map_err(Failure::from)?,
            self.index.version().map_err(Failure::from)?,
        ))
    }

    /// What changed since `since`, or `None` when it can't be patched in (a cursor from before
    /// the index was made again, or too many changes).
    pub(super) async fn changes(&self, since: &Cursors) -> Result<Option<Changes>> {
        let epoch = self.index.epoch().map_err(Failure::from)?;
        let Some((_, version)) = since
            .get(FEED)
            .and_then(parse_cursor)
            .filter(|(made, _)| *made == epoch)
        else {
            return Ok(None);
        };
        let before = self.folders().await?;
        let folders = self.refresh(Lane::Sync).await?;
        let read = self.index.unread(true, u32::MAX).map_err(Failure::from)?;
        self.identify(read, Lane::Sync).await?;
        let older = self.index.unread(false, PER_ROUND).map_err(Failure::from)?;
        self.identify(older, Lane::Sync).await?;

        let feed = self.index.feed(version).map_err(Failure::from)?;
        if feed.changed.len() + feed.gone.len() > MAX_CHANGES {
            log::warn!(
                "{} changed messages: rebuilding instead",
                feed.changed.len() + feed.gone.len()
            );
            return Ok(None);
        }
        let mut changes = Changes {
            relabelled: before != folders,
            next: cursor(epoch, feed.version),
            ..Changes::default()
        };
        let mut labels = BTreeSet::new();
        for (message, arrived) in feed.changed {
            let keys = folders.labels(&message);
            labels.extend(keys.iter().cloned());
            let thread = changes.threads.entry(message.thread).or_default();
            if arrived {
                thread.added.insert(message.id.clone());
            }
            thread.latest = thread.latest.max(message.version);
            thread.labels.insert(message.id, (message.version, keys));
            thread.changes += 1;
        }
        for (id, thread, version) in feed.gone {
            let thread = changes.threads.entry(thread).or_default();
            thread.deleted.insert(id);
            thread.latest = thread.latest.max(version);
            thread.changes += 1;
        }
        changes.labels = labels;
        Ok(Some(changes))
    }

    /// Brings the index up to date with every folder. Returns the folders now.
    pub(super) async fn refresh(&self, lane: Lane) -> Result<Arc<Folders>, Failure> {
        let _round = self.round.lock().await;
        let folders = self.load(lane).await?;
        self.index.keep_folders(&folders)?;
        let names = Arc::new(folders.names());
        let (statuses, tells) = self
            .mail
            .call(lane, ATTEMPTS, |mut session| {
                let names = names.clone();
                async move {
                    let statuses = session.statuses(&names).await?;
                    Ok((statuses, session.can("CONDSTORE")))
                }
            })
            .await?;
        let known = self.index.folders()?;
        let ready = self.index.is_ready()?;
        let turn = if tells {
            None
        } else {
            self.rotation
                .lock()
                .expect("the rotation lock is never poisoned")
                .turn(names.len())
        };
        let mut late = Vec::new();
        for (at, (name, status)) in names.iter().zip(statuses).enumerate() {
            let Some(status) = status else {
                continue;
            };
            let mut known = known.get(name).copied();
            let mut arrived = ready;
            if known.is_some_and(|known| known.uid_validity != status.uid_validity) {
                log::info!("a folder numbers its messages anew; listing it again");
                self.index.remove_folder(name)?;
                known = None;
                arrived = false;
            }
            let flags = flags_to_read(
                known,
                status,
                tells,
                turn == Some(at),
                folders.role(name) == Some(Role::Inbox),
            );
            let same = known.is_some_and(|known| {
                (known.uid_next, known.messages) == (status.uid_next, status.messages)
            });
            if same && flags == Flags::Same {
                continue;
            }
            let _gate = self.gate.lock().await;
            if flags != Flags::Same {
                self.read_flags(name, status, flags, lane).await?;
            }
            late.push((name.clone(), known, status, arrived));
        }
        // Only now, so that what moved has left before it's found where it went.
        for (name, known, status, arrived) in late {
            self.read_new(&name, known, status, arrived, lane).await?;
        }
        Ok(folders)
    }

    /// Reads folder `name`'s flags again, as `flags` says.
    async fn read_flags(
        &self,
        name: &str,
        status: Status,
        flags: Flags,
        lane: Lane,
    ) -> Result<(), Failure> {
        let have = self.index.uids(name)?;
        let (Some(first), Some(last)) = (have.first(), have.last()) else {
            return Ok(());
        };
        let (ranges, since) = match flags {
            Flags::Same => return Ok(()),
            Flags::Since(since) => (vec![(*first, *last)], Some(since)),
            Flags::Newest => {
                let from = have[have.len().saturating_sub(WATCHED)];
                (vec![(from, *last)], None)
            }
            Flags::All => (ranges(*first, *last), None),
        };
        for (from, to) in ranges {
            let read = self
                .mail
                .call(lane, ATTEMPTS, |mut session| async move {
                    enter(&mut session, name, Some(status.uid_validity)).await?;
                    let uids = format!("{from}:{to}");
                    session.fetch(&uids, "UID FLAGS", since).await
                })
                .await?;
            let read: Vec<(u32, Vec<String>)> = read
                .into_iter()
                .filter_map(|message| Some((message.uid, message.flags?)))
                .collect();
            self.index.set_flags(name, &read)?;
        }
        Ok(())
    }

    /// Finds what left folder `name` and what came to it, which `arrived` when it's new to the
    /// mailbox.
    async fn read_new(
        &self,
        name: &str,
        known: Option<Known>,
        status: Status,
        arrived: bool,
        lane: Lane,
    ) -> Result<(), Failure> {
        let _gate = self.gate.lock().await;
        let from = known.map_or(1, |known| known.uid_next);
        let last = status.uid_next.saturating_sub(1);
        if from <= last {
            for (from, to) in ranges(from, last) {
                let uids = format!("{from}:{to}");
                self.list_uids(name, status.uid_validity, &uids, arrived, lane)
                    .await?;
            }
        }
        let have = self.index.uids(name)?;
        if have.len() != status.messages as usize {
            let there = self
                .mail
                .call(lane, ATTEMPTS, |mut session| async move {
                    // Read afresh, so that it's the folder as it is now.
                    session.select(name).await?;
                    enter(&mut session, name, Some(status.uid_validity)).await?;
                    session.search(icloud::Command::new("ALL")).await
                })
                .await?;
            let had: HashSet<u32> = have.iter().copied().collect();
            let there: HashSet<u32> = there.into_iter().collect();
            let left: Vec<u32> = had.difference(&there).copied().collect();
            let missed: Vec<u32> = there.difference(&had).copied().collect();
            self.index.remove(name, &left)?;
            for missed in missed.chunks(HEADERS) {
                let uids = uid_set(missed);
                self.list_uids(name, status.uid_validity, &uids, arrived, lane)
                    .await?;
            }
        }
        self.index.set_folder(
            name,
            Known {
                uid_validity: status.uid_validity,
                uid_next: status.uid_next,
                messages: status.messages,
                unseen: status.unseen,
                modseq: status.highest_modseq,
            },
        )?;
        Ok(())
    }

    /// Adds the messages `uids` of folder `name` to the index, which `arrived` when they're new
    /// to the mailbox.
    pub(super) async fn list_uids(
        &self,
        name: &str,
        uid_validity: u32,
        uids: &str,
        arrived: bool,
        lane: Lane,
    ) -> Result<(), Failure> {
        let listed = self
            .mail
            .call(lane, ATTEMPTS, |mut session| async move {
                // A folder that was already selected may not have told of its new mail yet.
                session.select(name).await?;
                enter(&mut session, name, Some(uid_validity)).await?;
                session
                    .fetch(uids, "UID FLAGS INTERNALDATE RFC822.SIZE", None)
                    .await
            })
            .await?;
        let listed: Vec<Listed> = listed
            .into_iter()
            .map(|message| Listed {
                uid: message.uid,
                date: message.date.map_or(0, Timestamp::as_millisecond),
                size: message.size.unwrap_or_default(),
                flags: message.flags.unwrap_or_default(),
            })
            .collect();
        self.index.add(name, &listed, arrived)?;
        Ok(())
    }

    /// Reads the headers of those of `messages` that have no id yet, which gives them one.
    pub(super) async fn identify(&self, messages: Vec<Indexed>, lane: Lane) -> Result<(), Failure> {
        let unread: Vec<Indexed> = messages
            .into_iter()
            .filter(|message| message.id.is_empty())
            .collect();
        for chunk in unread.chunks(HEADERS) {
            // Oldest first, so that a conversation goes by its first message where it can.
            let mut read: Vec<(i64, i64, Headers)> = Vec::with_capacity(chunk.len());
            for (folder, uids) in by_folder(chunk) {
                let validity = self.uid_validity(&folder)?;
                let (name, set) = (folder.as_str(), uid_set(&uids));
                let set = set.as_str();
                let fetched = self
                    .mail
                    .call(lane, ATTEMPTS, |mut session| async move {
                        enter(&mut session, name, validity).await?;
                        session.fetch(set, parse::IDENTITY, None).await
                    })
                    .await?;
                let mut left: Vec<u32> = Vec::new();
                for message in chunk.iter().filter(|message| message.folder == folder) {
                    let found = fetched
                        .iter()
                        .find(|found| found.uid == message.uid)
                        .and_then(|found| found.section("HEADER.FIELDS"));
                    match found {
                        Some(header) => {
                            read.push((message.date, message.row, parse::identity(header)));
                        }
                        // It's gone since it was listed.
                        None => left.push(message.uid),
                    }
                }
                self.index.remove(&folder, &left)?;
            }
            read.sort_by_key(|(date, row, _)| (*date, *row));
            let read: Vec<(i64, Headers)> = read
                .into_iter()
                .map(|(_, row, headers)| (row, headers))
                .collect();
            self.index.identify(&read)?;
        }
        Ok(())
    }

    /// Whose UIDs the index has for `folder`.
    pub(super) fn uid_validity(&self, folder: &str) -> Result<Option<u32>, Failure> {
        Ok(self
            .index
            .folders()?
            .get(folder)
            .map(|known| known.uid_validity))
    }
}

/// How much of a folder's flags to read, for a folder that was `known` and has `status` now. The
/// server `tells` which changed; otherwise the folder may have its `turn` to be read whole.
fn flags_to_read(
    known: Option<Known>,
    status: Status,
    tells: bool,
    turn: bool,
    inbox: bool,
) -> Flags {
    let Some(known) = known else {
        // Listed whole, flags included.
        return Flags::Same;
    };
    if tells && let (Some(before), Some(now)) = (known.modseq, status.highest_modseq) {
        return if before == now {
            Flags::Same
        } else {
            Flags::Since(before)
        };
    }
    if turn || known.unseen != status.unseen {
        Flags::All
    } else if inbox {
        Flags::Newest
    } else {
        Flags::Same
    }
}

/// `from..=to`, in pieces a listing can ask for.
fn ranges(from: u32, to: u32) -> Vec<(u32, u32)> {
    let mut ranges = Vec::new();
    let mut start = from;
    while start <= to {
        let end = to.min(start.saturating_add(LISTED - 1));
        ranges.push((start, end));
        let Some(next) = end.checked_add(1) else {
            break;
        };
        start = next;
    }
    // Newest first: that's what's looked at.
    ranges.reverse();
    ranges
}

fn cursor(epoch: u64, version: u64) -> Cursors {
    [(FEED.to_owned(), format!("{epoch}:{version}"))]
        .into_iter()
        .collect()
}

fn parse_cursor(cursor: &str) -> Option<(u64, u64)> {
    let (epoch, version) = cursor.split_once(':')?;
    Some((epoch.parse().ok()?, version.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KNOWN: Known = Known {
        uid_validity: 1,
        uid_next: 10,
        messages: 5,
        unseen: 2,
        modseq: Some(40),
    };
    const STATUS: Status = Status {
        messages: 5,
        unseen: 2,
        uid_next: 10,
        uid_validity: 1,
        highest_modseq: Some(40),
    };

    #[test]
    fn reads_only_the_flags_that_may_have_changed() {
        let read =
            |known, status, tells, turn, inbox| flags_to_read(known, status, tells, turn, inbox);
        assert_eq!(read(None, STATUS, true, false, true), Flags::Same);
        assert_eq!(read(Some(KNOWN), STATUS, true, false, true), Flags::Same);
        let newer = Status {
            highest_modseq: Some(41),
            ..STATUS
        };
        assert_eq!(
            read(Some(KNOWN), newer, true, false, false),
            Flags::Since(40)
        );
        // A server that doesn't say.
        assert_eq!(read(Some(KNOWN), STATUS, false, false, false), Flags::Same);
        assert_eq!(read(Some(KNOWN), STATUS, false, false, true), Flags::Newest);
        assert_eq!(read(Some(KNOWN), STATUS, false, true, false), Flags::All);
        let fewer = Status {
            unseen: 1,
            ..STATUS
        };
        assert_eq!(read(Some(KNOWN), fewer, false, false, false), Flags::All);
    }

    #[test]
    fn long_ranges_are_read_in_pieces_newest_first() {
        assert_eq!(ranges(1, 5), [(1, 5)]);
        assert_eq!(ranges(1, 10_001), [(10_001, 10_001), (1, 10_000)]);
        assert_eq!(ranges(u32::MAX, u32::MAX), [(u32::MAX, u32::MAX)]);
        assert!(ranges(6, 5).is_empty());
    }

    #[test]
    fn folders_take_turns() {
        let mut rotation = Rotation::default();
        assert_eq!(rotation.turn(3), Some(0));
        assert_eq!(rotation.turn(3), None, "not so soon");
        rotation.last = None;
        assert_eq!(rotation.turn(3), Some(1));
        assert_eq!(Rotation::default().turn(0), None);
    }

    #[test]
    fn cursors_are_read_back() {
        let cursors = cursor(7, 9);
        assert_eq!(cursors.get(FEED).and_then(parse_cursor), Some((7, 9)));
        assert_eq!(parse_cursor("history-1"), None);
    }
}
