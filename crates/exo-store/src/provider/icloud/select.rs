//! Listing. The index has every message's folder, date and flags, so a list is a query of it,
//! newest first, grouped into conversations. Lists the mailbox knows nothing of (Important,
//! Other, the splits, Done) list what holds them (the Inbox, every folder) and the store routes
//! their threads, as it does everything it stores.

use std::collections::HashSet;

use icloud::Command;

use super::ICloud;
use super::calls::enter;
use super::folders::{Folders, Mark, Role};
use super::index::{Filter, Indexed};
use crate::api::Failure;
use crate::bulk::{Scope, label_of};
use crate::error::Result;
use crate::ids::labels::{DRAFT, INBOX, SENT};
use crate::ids::{ListId, ThreadId};
use crate::provider::{Dated, Find, Listed, Listing, Selection};
use crate::quota::Lane;
use crate::sync::ATTEMPTS;

/// Messages read from the index at once.
const PAGE: u32 = 200;

impl ICloud {
    /// A page of the conversations `listing` asks for.
    pub(super) async fn list(&self, listing: Listing<'_>, lane: Lane) -> Result<Listed> {
        let folders = self.folders().await?;
        let max = listing.max as usize;
        let filter = match listing.selection {
            Selection::List(list) => selection(list, &folders),
            Selection::Contact(email) => {
                let threads = self
                    .with_contact(email, listing.before, max, &folders, lane)
                    .await?;
                return Ok(Listed {
                    threads,
                    next: None,
                });
            }
        };
        let start = match (
            listing.page.as_deref().and_then(parse_place),
            listing.before,
        ) {
            (Some(place), Some(before)) => place.min((before, 0)),
            (Some(place), None) => place,
            (None, Some(before)) => (before, 0),
            (None, None) => (i64::MAX, i64::MAX),
        };
        let mut threads: Vec<(String, u64)> = Vec::new();
        let mut at = start;
        loop {
            let page = self.page(&filter, at, lane).await?;
            let Some(last) = page.last() else {
                return Ok(Listed {
                    threads,
                    next: None,
                });
            };
            let more = page.len() == PAGE as usize;
            let end = (last.date, last.row);
            for message in page {
                if threads.len() == max {
                    return Ok(Listed {
                        threads,
                        next: Some(format!("{}:{}", at.0, at.1)),
                    });
                }
                at = (message.date, message.row);
                // Its conversation is listed where its newest message here is.
                if message.id.is_empty()
                    || self
                        .index
                        .has_newer(&filter, &message)
                        .map_err(Failure::from)?
                {
                    continue;
                }
                let version = self
                    .index
                    .thread_version(&message.thread)
                    .map_err(Failure::from)?;
                threads.push((message.thread, version));
            }
            if !more {
                return Ok(Listed {
                    threads,
                    next: None,
                });
            }
            at = end;
        }
    }

    /// The messages `filter` passes from before `at`, [`PAGE`] at most, with their conversations
    /// known. One that turned out to be gone has no id.
    async fn page(
        &self,
        filter: &Filter,
        at: (i64, i64),
        lane: Lane,
    ) -> Result<Vec<Indexed>, Failure> {
        let page = self.index.page(filter, at, PAGE)?;
        if page.iter().all(|message| !message.id.is_empty()) {
            return Ok(page);
        }
        self.identify(page.clone(), lane).await?;
        let known = self
            .index
            .at(&page.iter().map(|message| message.row).collect::<Vec<_>>())?;
        // Those gone stay in their place, so that the page is still as long as it was.
        Ok(page
            .into_iter()
            .map(|message| {
                known
                    .iter()
                    .find(|known| known.row == message.row)
                    .cloned()
                    .unwrap_or(message)
            })
            .collect())
    }

    /// The newest `max` conversations with `email`, drafts left out, that have mail from before
    /// `before`.
    async fn with_contact(
        &self,
        email: &str,
        before: Option<i64>,
        max: usize,
        folders: &Folders,
        lane: Lane,
    ) -> Result<Vec<(String, u64)>, Failure> {
        let field = |name: &str| Command::new(name).string(email);
        let criteria = Command::new("OR ")
            .then(field("FROM "))
            .raw(" OR ")
            .then(field("TO "))
            .raw(" ")
            .then(field("CC "));
        let names = folders.without(&[Role::Drafts]);
        let mut found = self.matching(&names, &criteria, lane).await?;
        found.retain(|message| before.is_none_or(|before| message.date < before));
        let mut threads: Vec<(String, u64)> = Vec::new();
        for chunk in found.chunks(PAGE as usize) {
            for message in self.known(chunk, lane).await? {
                if threads.len() == max {
                    return Ok(threads);
                }
                if !threads.iter().any(|(thread, _)| *thread == message.thread) {
                    let version = self.index.thread_version(&message.thread)?;
                    threads.push((message.thread, version));
                }
            }
        }
        Ok(threads)
    }

    /// The messages in folders `names` that the server finds for `criteria`, newest first.
    pub(super) async fn matching(
        &self,
        names: &[String],
        criteria: &Command,
        lane: Lane,
    ) -> Result<Vec<Indexed>, Failure> {
        let mut found = Vec::new();
        for name in names {
            let validity = self.uid_validity(name)?;
            let uids = self
                .mail
                .call(lane, ATTEMPTS, |mut session| async move {
                    session.select(name).await?;
                    enter(&mut session, name, validity).await?;
                    session.search(criteria.clone()).await
                })
                .await?;
            found.push((name, uids));
        }
        let find = || -> Result<Vec<Indexed>, Failure> {
            let mut messages = Vec::new();
            for (name, uids) in &found {
                messages.extend(self.index.find(name, uids)?);
            }
            Ok(messages)
        };
        let count: usize = found.iter().map(|(_, uids)| uids.len()).sum();
        let mut found = find()?;
        if found.len() < count {
            // Some came since the last round.
            self.refresh(lane).await?;
            found = find()?;
        }
        found.sort_by_key(|message| std::cmp::Reverse((message.date, message.row)));
        Ok(found)
    }

    /// `messages` with their conversations known. Those gone are left out.
    pub(super) async fn known(
        &self,
        messages: &[Indexed],
        lane: Lane,
    ) -> Result<Vec<Indexed>, Failure> {
        self.identify(messages.to_vec(), lane).await?;
        let rows: Vec<i64> = messages.iter().map(|message| message.row).collect();
        self.index.at(&rows).map_err(Failure::from)
    }

    /// Every conversation of a select-all's list that `find` asks for: those with a message
    /// dated at or before the cutoff (carrying the label, if one is given, and passing the
    /// filter), or those with mail since it.
    pub(super) async fn find(&self, find: Find<'_>) -> Result<Vec<ThreadId>> {
        let cutoff = find.cutoff;
        let list = match &cutoff.scope {
            Scope::List(list) => list,
            Scope::Search(raw) => {
                let query = crate::query::SearchQuery::parse(raw);
                return self
                    .find_search(&query, find.labels, find.router, cutoff.before, find.dated)
                    .await;
            }
        };
        let wanted = cutoff.filter.map(label_of).transpose()?;
        let folders = self.folders().await?;
        let filter = selection(list, &folders);
        let before = cutoff.before.as_millisecond();
        let mut found: Vec<ThreadId> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut at = match find.dated {
            Dated::AtOrBefore { .. } => (before.saturating_add(1), 0),
            Dated::After => (i64::MAX, i64::MAX),
        };
        loop {
            let page = self.page(&filter, at, Lane::Sync).await?;
            let Some(last) = page.last() else {
                return Ok(found);
            };
            at = (last.date, last.row);
            for message in &page {
                if matches!(find.dated, Dated::After) && message.date <= before {
                    return Ok(found);
                }
                if message.id.is_empty() {
                    continue;
                }
                let labels = folders.labels(message);
                let has = |label: &str| labels.iter().any(|carried| carried == label);
                let counts = match find.dated {
                    Dated::AtOrBefore { label } => wanted.is_none_or(has) && label.is_none_or(has),
                    // What's new since isn't a draft, nor the user's own reply outside Sent.
                    Dated::After => {
                        !has(DRAFT) && (*list == ListId::Sent || !has(SENT) || has(INBOX))
                    }
                };
                if counts && seen.insert(message.thread.clone()) {
                    found.push(ThreadId::new(message.thread.as_str()));
                }
            }
        }
    }
}

/// A place in a listing, as its page token has it.
fn parse_place(token: &str) -> Option<(i64, i64)> {
    let (date, row) = token.split_once(':')?;
    Some((date.parse().ok()?, row.parse().ok()?))
}

/// The messages `list` lists. A list the mailbox has nothing for has no folders.
fn selection(list: &ListId, folders: &Folders) -> Filter {
    let role = |role: Role| Filter {
        folders: folders
            .folder(role)
            .map(str::to_owned)
            .into_iter()
            .collect(),
        flag: None,
    };
    let all = |flag: Option<&str>| Filter {
        folders: folders.names(),
        flag: flag.map(str::to_owned),
    };
    match list {
        ListId::All => all(None),
        ListId::Inbox | ListId::Important | ListId::Other | ListId::Split(_) => role(Role::Inbox),
        ListId::Done => Filter {
            folders: folders.without(&[Role::Inbox, Role::Junk, Role::Deleted]),
            flag: None,
        },
        ListId::Starred => all(Some("\\Flagged")),
        ListId::Sent => role(Role::Sent),
        ListId::Drafts => role(Role::Drafts),
        ListId::Spam => role(Role::Junk),
        ListId::Trash => role(Role::Deleted),
        // Every reminder is local (`db::coverage`), so this only finds what carries the marker.
        ListId::Reminders => all(Some(Mark::Snoozed.keyword())),
        // Mail has no mute, and a scheduled message is a draft until it's sent.
        ListId::Muted | ListId::Scheduled => Filter::default(),
        ListId::Label(key) => Filter {
            folders: folders
                .user_folder(key)
                .map(str::to_owned)
                .into_iter()
                .collect(),
            flag: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_tokens_are_read_back() {
        assert_eq!(parse_place("170:4"), Some((170, 4)));
        assert_eq!(parse_place("-5:4"), Some((-5, 4)));
        assert_eq!(parse_place("next"), None);
    }

    #[test]
    fn lists_are_of_the_folders_that_hold_them() {
        let folders = Folders::new(&["INBOX", "Sent Messages", "Junk", "Archive", "Work"].map(
            |name| icloud::Folder {
                name: name.into(),
                title: name.into(),
                delimiter: Some('/'),
                attributes: Vec::new(),
            },
        ));
        let of = |list: &ListId| selection(list, &folders).folders;
        assert_eq!(of(&ListId::Important), ["INBOX"]);
        assert_eq!(of(&ListId::Done), ["Sent Messages", "Archive", "Work"]);
        assert!(of(&ListId::Trash).is_empty(), "there's none");
        assert!(of(&ListId::Muted).is_empty());
        assert_eq!(of(&ListId::All).len(), 5);
    }
}
