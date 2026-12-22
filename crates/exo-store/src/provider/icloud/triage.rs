//! Label changes as IMAP makes them: flags and keywords, then a move to the folder the new labels
//! put the message in.
//!
//! Each change is worked out from the messages as the index has them, so a change sent again
//! after a lost answer does nothing twice. A message sits in one folder, picked from its labels
//! by precedence: Deleted Messages, Junk, the Inbox, a user folder (the one added), Sent Messages,
//! else Archive. So archiving a conversation leaves what's in Sent there, and moving it to a
//! folder takes all of it. Drafts move only to Deleted Messages.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::MutexGuard;
use std::time::Duration;

use icloud::{Command, uid_set};

use super::ICloud;
use super::calls::enter;
use super::folders::{Folders, Mark, Role};
use super::index::Indexed;
use crate::api::Failure;
use crate::ids::labels::{
    CATEGORY_PERSONAL, DRAFT, EXO_REMINDER_UNREAD, EXO_SNOOZED, INBOX, SENT, SPAM, STARRED, TRASH,
    UNREAD,
};
use crate::mutation::Step;
use crate::provider::Labelled;
use crate::quota::Lane;

/// How long to wait before moving messages again, times the tries so far.
const PAUSE: Duration = Duration::from_millis(250);

/// Where a message goes: a folder there is, or one Apple's own apps would make.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    There(String),
    Missing(&'static str),
}

/// What a change does to a message.
#[derive(Debug, Default, PartialEq, Eq)]
struct Edit {
    /// The flags and keywords it gets.
    give: Vec<&'static str>,
    /// Those it loses.
    take: Vec<&'static str>,
    /// Where it goes.
    to: Option<Place>,
}

impl ICloud {
    /// One outbox step, in one try.
    pub(super) async fn apply(&self, thread: &str, step: &Step) -> Result<(), Failure> {
        match step {
            Step::RemoveFromMessages { ids, labels } => {
                self.relabel_messages(ids, &[], labels, Lane::Act, 1).await
            }
            Step::ModifyThread { add, remove } => {
                self.relabel_thread(thread, add, remove, Lane::Act, 1).await
            }
            Step::AddToMessage { id, label } => {
                let (id, label) = (std::slice::from_ref(id), std::slice::from_ref(label));
                self.relabel_messages(id, label, &[], Lane::Act, 1).await
            }
            // A refresh reads the conversation again ([`crate::provider::Provider::rows`]).
            Step::Refresh => Ok(()),
        }
    }

    /// Thread `id`'s messages, each with its label keys, as the mailbox has them now. `None`
    /// when it's gone.
    pub(super) async fn thread_labels(&self, id: &str) -> Result<Option<Labelled>, Failure> {
        // What answers the conversation may have come since the last round.
        let folders = self.refresh(Lane::Act).await?;
        let arrived = self.index.unread(true, u32::MAX)?;
        self.identify(arrived, Lane::Act).await?;
        let labelled: Labelled = self
            .index
            .thread(id)?
            .iter()
            .map(|message| (message.id.clone(), folders.labels(message)))
            .collect();
        Ok((!labelled.is_empty()).then_some(labelled))
    }

    /// Adds `add` to and removes `remove` from every message of thread `id`.
    pub(super) async fn relabel_thread(
        &self,
        id: &str,
        add: &[String],
        remove: &[String],
        lane: Lane,
        attempts: u32,
    ) -> Result<(), Failure> {
        let ids: Vec<String> = self
            .index
            .thread(id)?
            .into_iter()
            .map(|message| message.id)
            .collect();
        self.relabel_messages(&ids, add, remove, lane, attempts)
            .await
    }

    /// Adds `add` to and removes `remove` from messages `ids`. One that's gone has nothing left
    /// to change.
    pub(super) async fn relabel_messages(
        &self,
        ids: &[String],
        add: &[String],
        remove: &[String],
        lane: Lane,
        attempts: u32,
    ) -> Result<(), Failure> {
        let lost = self.change(ids, add, remove, lane, attempts).await?;
        if lost.is_empty() {
            return Ok(());
        }
        // Another app moved these since the last round. They're found where they are now.
        self.refresh(lane).await?;
        let arrived = self.index.unread(true, u32::MAX)?;
        self.identify(arrived, lane).await?;
        self.change(&lost, add, remove, lane, attempts)
            .await
            .map(drop)
    }

    /// Makes the change to those of messages `ids` that are where the index has them. Returns
    /// the others that were to move.
    async fn change(
        &self,
        ids: &[String],
        add: &[String],
        remove: &[String],
        lane: Lane,
        attempts: u32,
    ) -> Result<Vec<String>, Failure> {
        let folders = self.folders().await?;
        let _gate = self.gate.lock().await;
        let mut messages = Vec::with_capacity(ids.len());
        for id in ids {
            messages.extend(self.index.message(id)?);
        }
        let mut flags: BTreeMap<(String, bool, &'static str), Vec<Indexed>> = BTreeMap::new();
        let mut moves: BTreeMap<(String, Place), Vec<Indexed>> = BTreeMap::new();
        for message in messages {
            let edit = edit(&folders, &message, add, remove);
            for (give, flag) in edit
                .give
                .iter()
                .map(|flag| (true, *flag))
                .chain(edit.take.iter().map(|flag| (false, *flag)))
            {
                flags
                    .entry((message.folder.clone(), give, flag))
                    .or_default()
                    .push(message.clone());
            }
            if let Some(to) = edit.to {
                moves
                    .entry((message.folder.clone(), to))
                    .or_default()
                    .push(message);
            }
        }
        for ((folder, give, flag), messages) in flags {
            self.set_flag(&folder, give, flag, &messages, lane, attempts)
                .await?;
        }
        let mut lost = Vec::new();
        for ((folder, to), messages) in moves {
            lost.extend(
                self.relocate(&folder, &to, messages, lane, attempts)
                    .await?,
            );
        }
        Ok(lost)
    }

    /// Gives `messages` of `folder` a flag, or takes it away. A keyword the server won't keep is
    /// kept here.
    async fn set_flag(
        &self,
        folder: &str,
        give: bool,
        flag: &'static str,
        messages: &[Indexed],
        lane: Lane,
        attempts: u32,
    ) -> Result<(), Failure> {
        let validity = self.uid_validity(folder)?;
        let mark = MARKS.into_iter().find(|mark| mark.keyword() == flag);
        let uids: Vec<u32> = messages.iter().map(|message| message.uid).collect();
        let set = uid_set(&uids);
        let set = set.as_str();
        let kept = self
            .mail
            .call(lane, attempts, |mut session| async move {
                let selected = enter(&mut session, folder, validity).await?;
                if mark.is_some() && !selected.keywords {
                    return Ok(false);
                }
                session.store(set, give, &[flag]).await?;
                Ok(true)
            })
            .await?;
        // It may be marked here from when the server didn't keep keywords.
        if let Some(mark) = mark.filter(|_| !kept || !give) {
            for message in messages {
                self.index.set_mark(&message.id, mark, give)?;
            }
        }
        if kept {
            // As they are now, which other flags of this change may have come before.
            let now: Vec<(u32, Vec<String>)> = self
                .index
                .find(folder, &uids)?
                .into_iter()
                .map(|message| {
                    let mut flags = message.flags;
                    flags.retain(|has| !has.eq_ignore_ascii_case(flag));
                    if give {
                        flags.push(flag.to_owned());
                    }
                    (message.uid, flags)
                })
                .collect();
            self.index.set_flags(folder, &now)?;
        }
        Ok(())
    }

    /// Moves `messages` of `folder` to `to`, trying up to `attempts` times. Returns those that
    /// weren't there to move.
    async fn relocate(
        &self,
        folder: &str,
        to: &Place,
        messages: Vec<Indexed>,
        lane: Lane,
        attempts: u32,
    ) -> Result<Vec<String>, Failure> {
        let mut attempt = 1;
        loop {
            let moved = self
                .relocate_once(folder, to, messages.clone(), lane, attempts)
                .await;
            match moved {
                Err(Failure::Offline(_) | Failure::Transient(_)) if attempt < attempts => {
                    tokio::time::sleep(PAUSE * attempt).await;
                    attempt += 1;
                }
                moved => return moved,
            }
        }
    }

    /// Moves `messages` of `folder` to `to`. A server that can't move copies, so what was copied
    /// before an answer was lost is looked for before it's copied again.
    async fn relocate_once(
        &self,
        folder: &str,
        to: &Place,
        messages: Vec<Indexed>,
        lane: Lane,
        attempts: u32,
    ) -> Result<Vec<String>, Failure> {
        let validity = self.uid_validity(folder)?;
        let (name, missing) = match to {
            Place::There(name) => (name.as_str(), false),
            Place::Missing(name) => (*name, true),
        };
        let messages = self
            .finish_moves(folder, name, messages, lane, attempts)
            .await?;
        if messages.is_empty() {
            return Ok(Vec::new());
        }
        let uids: Vec<u32> = messages.iter().map(|message| message.uid).collect();
        let set = uid_set(&uids);
        let set = set.as_str();
        let last = self.index.uids(name)?.into_iter().max().unwrap_or_default();
        self.moving().extend(
            messages
                .iter()
                .map(|message| (message.row, (name.to_owned(), last))),
        );
        let (placed, tells) = self
            .mail
            .call(lane, 1, |mut session| async move {
                if missing {
                    session.create(name).await?;
                }
                enter(&mut session, folder, validity).await?;
                let placed = session.relocate(set, name).await?;
                Ok((placed, session.can("UIDPLUS")))
            })
            .await?;
        if missing {
            self.load(lane).await?;
        }
        let mut lost = Vec::new();
        for message in messages {
            self.moving().remove(&message.row);
            let uid = match placed.of(message.uid) {
                Some(uid) => Some(uid),
                // The server says where each one went, so it wasn't there to go.
                None if tells => None,
                None => self.look_for(&message, name, lane, attempts).await?,
            };
            match uid {
                Some(uid) => self.index.relocate(message.row, name, uid)?,
                None => lost.push(message.id),
            }
        }
        Ok(lost)
    }

    fn moving(&self) -> MutexGuard<'_, HashMap<i64, (String, u32)>> {
        self.moving
            .lock()
            .expect("the moves lock is never poisoned")
    }

    /// Finishes the moves of `messages` that were made but whose answers were lost, by taking the
    /// messages out of `folder` where they're in `to` already. Returns the others.
    async fn finish_moves(
        &self,
        folder: &str,
        to: &str,
        messages: Vec<Indexed>,
        lane: Lane,
        attempts: u32,
    ) -> Result<Vec<Indexed>, Failure> {
        let validity = self.uid_validity(folder)?;
        let mut left = Vec::new();
        for message in messages {
            let begun = self.moving().get(&message.row).cloned();
            let copy = match begun.filter(|(place, _)| place == to) {
                Some((_, last)) => self
                    .look_for(&message, to, lane, attempts)
                    .await?
                    .filter(|uid| *uid > last),
                None => None,
            };
            let Some(copy) = copy else {
                left.push(message);
                continue;
            };
            let uid = message.uid.to_string();
            let uid = uid.as_str();
            self.mail
                .call(lane, attempts, |mut session| async move {
                    enter(&mut session, folder, validity).await?;
                    session.expunge(uid).await
                })
                .await?;
            self.index.relocate(message.row, to, copy)?;
            self.moving().remove(&message.row);
        }
        Ok(left)
    }

    /// Where `message` is in `folder`, on a server that doesn't say, by its `Message-ID`.
    async fn look_for(
        &self,
        message: &Indexed,
        folder: &str,
        lane: Lane,
        attempts: u32,
    ) -> Result<Option<u32>, Failure> {
        let Some(message_id) = &message.message_id else {
            return Ok(None);
        };
        let criteria = Command::new("HEADER Message-ID ").string(message_id);
        let criteria = &criteria;
        let found = self
            .mail
            .call(lane, attempts, |mut session| async move {
                session.select(folder).await?;
                session.search(criteria.clone()).await
            })
            .await?;
        // The newest is the one that just came.
        Ok(found.into_iter().max())
    }
}

const MARKS: [Mark; 4] = [
    Mark::Snoozed,
    Mark::ReminderUnread,
    Mark::Important,
    Mark::Other,
];

/// What adding `add` to and removing `remove` from `message` does to it.
fn edit(folders: &Folders, message: &Indexed, add: &[String], remove: &[String]) -> Edit {
    let now: BTreeSet<String> = folders.labels(message).into_iter().collect();
    let mut then = now.clone();
    then.extend(add.iter().cloned());
    for label in remove {
        then.remove(label);
    }
    let mut edit = Edit::default();
    let mut set = |flag: &'static str, on: bool| {
        if on != message.has(flag) {
            if on {
                edit.give.push(flag);
            } else {
                edit.take.push(flag);
            }
        }
    };
    let turned = |label: &str| {
        let has = then.contains(label);
        (now.contains(label) != has).then_some(has)
    };
    if let Some(unread) = turned(UNREAD) {
        set("\\Seen", !unread);
    }
    if let Some(starred) = turned(STARRED) {
        set("\\Flagged", starred);
    }
    if let Some(important) = turned(CATEGORY_PERSONAL) {
        set(Mark::Important.keyword(), important);
        set(Mark::Other.keyword(), !important);
    }
    if let Some(snoozed) = turned(EXO_SNOOZED) {
        set(Mark::Snoozed.keyword(), snoozed);
    }
    if let Some(unread) = turned(EXO_REMINDER_UNREAD) {
        set(Mark::ReminderUnread.keyword(), unread);
    }
    edit.to = place(folders, message, &then, add)
        .filter(|to| *to != Place::There(message.folder.clone()));
    edit
}

/// Where `message` belongs with labels `then`, of which `add` were added.
fn place(
    folders: &Folders,
    message: &Indexed,
    then: &BTreeSet<String>,
    add: &[String],
) -> Option<Place> {
    let has = |label: &str| then.contains(label);
    let role = |role: Role| {
        Some(
            folders
                .folder(role)
                .map_or(Place::Missing(role.name()), |name| {
                    Place::There(name.to_owned())
                }),
        )
    };
    let here = folders.role(&message.folder);
    if here == Some(Role::Drafts) || has(DRAFT) {
        return has(TRASH).then(|| role(Role::Deleted)).flatten();
    }
    if has(TRASH) {
        return role(Role::Deleted);
    }
    if has(SPAM) {
        return role(Role::Junk);
    }
    if has(INBOX) {
        return role(Role::Inbox);
    }
    let added = add
        .iter()
        .filter(|key| has(key))
        .find_map(|key| folders.user_folder(key));
    if let Some(added) = added {
        return Some(Place::There(added.to_owned()));
    }
    let own = then.iter().find_map(|key| folders.user_folder(key));
    if own == Some(message.folder.as_str()) {
        return Some(Place::There(message.folder.clone()));
    }
    if has(SENT) {
        return role(Role::Sent);
    }
    role(Role::Archive)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folders(names: &[&str]) -> Folders {
        let listed: Vec<icloud::Folder> = names
            .iter()
            .map(|name| icloud::Folder {
                name: (*name).into(),
                title: (*name).into(),
                delimiter: Some('/'),
                attributes: Vec::new(),
            })
            .collect();
        Folders::new(&listed)
    }

    fn apple() -> Folders {
        folders(&[
            "INBOX",
            "Sent Messages",
            "Drafts",
            "Deleted Messages",
            "Junk",
            "Archive",
            "Work",
            "Home",
        ])
    }

    fn message(folder: &str, flags: &[&str]) -> Indexed {
        Indexed {
            row: 1,
            folder: folder.into(),
            uid: 1,
            date: 0,
            size: 0,
            flags: flags.iter().map(|flag| (*flag).to_owned()).collect(),
            id: "m".into(),
            thread: "t".into(),
            message_id: None,
            sender: String::new(),
            subject: String::new(),
            bulk: false,
            version: 1,
        }
    }

    fn change(folder: &str, flags: &[&str], add: &[&str], remove: &[&str]) -> Edit {
        let own = |labels: &[&str]| -> Vec<String> {
            labels.iter().map(|label| (*label).to_owned()).collect()
        };
        edit(&apple(), &message(folder, flags), &own(add), &own(remove))
    }

    fn goes(folder: &str, add: &[&str], remove: &[&str]) -> Option<String> {
        change(folder, &["\\Seen"], add, remove)
            .to
            .map(|to| match to {
                Place::There(name) => name,
                Place::Missing(name) => format!("new {name}"),
            })
    }

    fn key(folder: &str) -> String {
        apple().labels(&message(folder, &["\\Seen"])).remove(0)
    }

    #[test]
    fn labels_move_messages_between_folders() {
        let to = |name: &str| Some(name.to_owned());
        assert_eq!(goes("INBOX", &[], &[INBOX]), to("Archive"));
        assert_eq!(goes("INBOX", &[TRASH], &[INBOX]), to("Deleted Messages"));
        assert_eq!(goes("INBOX", &[SPAM], &[INBOX]), to("Junk"));
        assert_eq!(goes("Junk", &[INBOX], &[SPAM]), to("INBOX"));
        assert_eq!(goes("Deleted Messages", &[], &[TRASH]), to("Archive"));
        assert_eq!(goes("INBOX", &[&key("Work")], &[INBOX]), to("Work"));
        assert_eq!(goes("Home", &[&key("Work")], &[]), to("Work"));
        assert_eq!(goes("Work", &[], &[&key("Work")]), to("Archive"));
        assert_eq!(goes("Work", &[INBOX], &[]), to("INBOX"));
    }

    #[test]
    fn what_was_sent_and_what_is_being_written_stay() {
        assert_eq!(goes("Sent Messages", &[], &[INBOX]), None);
        assert_eq!(goes("Drafts", &[], &[INBOX]), None);
        assert_eq!(goes("Drafts", &[INBOX], &[]), None);
        assert_eq!(
            goes("Drafts", &[TRASH], &[]).as_deref(),
            Some("Deleted Messages")
        );
        assert_eq!(goes("Archive", &[], &[INBOX]), None, "it's there already");
        assert_eq!(goes("Work", &[STARRED], &[]), None);
    }

    #[test]
    fn a_folder_there_isnt_is_made() {
        let bare = folders(&["INBOX"]);
        let edit = edit(&bare, &message("INBOX", &[]), &[], &[INBOX.to_owned()]);
        assert_eq!(edit.to, Some(Place::Missing("Archive")));
    }

    #[test]
    fn labels_set_flags() {
        let read = change("INBOX", &[], &[], &[UNREAD]);
        assert_eq!((read.give, read.take), (vec!["\\Seen"], vec![]));
        let unread = change("INBOX", &["\\Seen"], &[UNREAD], &[]);
        assert_eq!((unread.give, unread.take), (vec![], vec!["\\Seen"]));
        let starred = change("INBOX", &["\\Seen"], &[STARRED], &[]);
        assert_eq!(starred.give, ["\\Flagged"]);
        let again = change("INBOX", &["\\Seen", "\\Flagged"], &[STARRED], &[UNREAD]);
        assert_eq!(again, Edit::default(), "nothing to do");
        let snoozed = change("INBOX", &["\\Seen"], &[EXO_SNOOZED], &[]);
        assert_eq!(snoozed.give, ["$ExoSnoozed"]);
    }

    #[test]
    fn moving_to_other_and_back_marks_which() {
        let other = change("INBOX", &["\\Seen"], &[], &[CATEGORY_PERSONAL]);
        assert_eq!((other.give, other.take), (vec!["$ExoOther"], vec![]));
        let back = change("INBOX", &["\\Seen", "$ExoOther"], &[CATEGORY_PERSONAL], &[]);
        assert_eq!(
            (back.give, back.take),
            (vec!["$ExoImportant"], vec!["$ExoOther"])
        );
    }
}
