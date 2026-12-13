//! Backfill walks a list's pages back in time, fetches the rows of only the threads that are
//! missing or stale (bodies come after, see `bodies`), and records how far each list is
//! covered.

use std::collections::{HashMap, HashSet};

use futures::{StreamExt, stream};
use jiff::Timestamp;

use super::ATTEMPTS;
use crate::db::{self, ListCursor, ListEntry, MessageRow, ThreadRow};
use crate::error::{Error, Result};
use crate::ids::ListId;
use crate::provider::{Fetched, Listing, Selection};
use crate::quota::Lane;
use crate::store::{Inner, Store, load_views, reindex};
use crate::truth;

/// Threads per page. A page holds the sync lock, which the next history check
/// waits for, and the rows of ten threads take a few seconds of the budget's refill.
const PAGE_SIZE: u32 = 10;
/// `threads.get` calls in flight at once.
const FETCH_CONCURRENCY: usize = 5;
/// How many of a contact's conversations Gmail is asked for.
pub const RECENT_THREADS: u32 = 5;
/// How far back the All Mail pass goes.
const WINDOW_MS: i64 = 31 * 24 * 60 * 60 * 1000;
/// Inbox, Important and Other stop at this many threads.
pub(crate) const LIST_CAP: u32 = 1250;
/// The list on screen is backfilled ahead of everything but the user's own calls
/// ([`Lane::Show`]) until it has a screenful.
const FIRST_SCREEN: u32 = 25;
/// The list on screen is backfilled this far (the app's first read) before a round moves on.
pub(crate) const ON_SCREEN_AHEAD: u32 = 100;

/// Where a backfill pass stops, if not when Gmail runs out of pages.
#[derive(Clone, Copy)]
pub(super) enum Limit {
    /// Only when Gmail runs out.
    None,
    /// Once the pass reaches threads older than this many milliseconds.
    Window(i64),
    /// After this many threads.
    Cap(u32),
}

/// The passes `sync` advances one page at a time, before one per enabled split.
const PLAN: [(ListId, Limit); 4] = [
    (ListId::All, Limit::Window(WINDOW_MS)),
    (ListId::Inbox, Limit::Cap(LIST_CAP)),
    (ListId::Important, Limit::Cap(LIST_CAP)),
    (ListId::Other, Limit::Cap(LIST_CAP)),
];
/// The other lists people open most, which each round tops up a page at a time until they have
/// [`WARM`] threads stored without a gap, so they open full, offline too. The inbox lists and the
/// splits have passes of their own, and reminders and scheduled sends are all stored.
pub(crate) const WARMED: [ListId; 5] = [
    ListId::Sent,
    ListId::Starred,
    ListId::Done,
    ListId::Drafts,
    ListId::Muted,
];
/// Two screenfuls.
const WARM: u32 = 2 * FIRST_SCREEN;

impl Inner {
    /// One page of every background pass (All Mail, Inbox, Important, Other and every split),
    /// then one of each [`WARMED`] list short of [`WARM`] threads, then a page of the bodies the
    /// app shows first (`bodies`). Returns whether any has more to do.
    pub(super) async fn backfill_round(&self) -> Result<bool> {
        let splits = self.router().splits;
        let on_screen = self
            .on_screen
            .read()
            .expect("on-screen lock is never poisoned")
            .clone();
        let mut more = false;
        for (list, limit) in passes(&splits.routed_ids(), on_screen.as_ref()) {
            let shown = on_screen.as_ref() == Some(&list);
            let show = if shown { FIRST_SCREEN } else { 0 };
            loop {
                let page = {
                    let _sync = self.lock_sync().await?;
                    self.backfill_page(&list, limit, show).await?
                };
                if !(shown && page.more && page.seen < ON_SCREEN_AHEAD) {
                    more |= page.more;
                    break;
                }
            }
        }
        for list in &WARMED {
            if self.is_warm(list).await? {
                continue;
            }
            // Gmail is asked only past what All Mail's pass covers, since a list's first page
            // starts where that pass ends.
            let page = {
                let _sync = self.lock_sync().await?;
                self.backfill_page(list, Limit::None, 0).await
            };
            match page {
                Ok(page) => more |= page.more,
                // Muted's label gone (deleted in Gmail, say) leaves the list to fill when it's
                // opened, and the round goes on.
                Err(error @ (Error::Gmail(_) | Error::NotSynced(_))) => {
                    log::warn!("filling {list:?} ahead: {error}");
                }
                Err(error) => return Err(error),
            }
        }
        let bodies = {
            let _sync = self.lock_sync().await?;
            self.body_page().await?
        };
        Ok(more || bodies)
    }

    /// Backfills the next page of `list`, in [`Lane::Show`] while the pass has listed fewer
    /// than `show` threads and in [`Lane::Sync`] after. The caller holds the sync lock.
    pub(super) async fn backfill_page(
        &self,
        list: &ListId,
        limit: Limit,
        show: u32,
    ) -> Result<Page> {
        let mut db = self.db.clone();
        let mut cursor = ListCursor::filter_by_id(list.key())
            .first()
            .exec(&mut db)
            .await?;
        // When a list without a pass of its own is scrolled past what All Mail covers, it starts
        // where the All Mail pass ends rather than listing everything again.
        if cursor.is_none() && matches!(limit, Limit::None) && *list != ListId::All {
            cursor = ListCursor::filter_by_id(ListId::All.key())
                .first()
                .exec(&mut db)
                .await?
                .filter(|all| !all.complete)
                .and_then(|all| {
                    let reached = all.min_sort?;
                    Some(ListCursor {
                        id: list.key().to_owned(),
                        page_token: None,
                        min_sort: Some(reached),
                        complete: false,
                        seen: 0,
                        before: Some(reached),
                    })
                });
        }
        let now = self.backfill_now.unwrap_or_else(Timestamp::now);
        if cursor
            .as_ref()
            .is_some_and(|cursor| finished(cursor, limit, now))
        {
            return Ok(Page {
                listed: 0,
                seen: cursor.map_or(0, |cursor| cursor.seen),
                more: false,
            });
        }
        let router = self.router();
        let lane = if cursor.as_ref().map_or(0, |cursor| cursor.seen) < show {
            Lane::Show
        } else {
            Lane::Sync
        };
        let before = cursor.as_ref().and_then(|cursor| cursor.before);
        let page = self
            .mail
            .list(
                Listing {
                    selection: Selection::List(list),
                    router: &router,
                    page: cursor.as_ref().and_then(|cursor| cursor.page_token.clone()),
                    before,
                    max: PAGE_SIZE,
                },
                lane,
            )
            .await?;
        let listed = page.threads;
        let ids: Vec<String> = listed.iter().map(|(id, _)| id.clone()).collect();
        let fetched = self.fetch_stale(lane, &listed).await?;

        let next = page.next;
        let mut write = self.begin(&mut db).await?;
        for rows in fetched {
            if let Some(id) = truth::save_rows(write.exec(), rows).await? {
                reindex(write.exec(), &id, &router).await?;
            }
        }
        // Everything Gmail lists after the oldest thread of this page is still unseen.
        let views = load_views(write.exec(), &ids).await?;
        let min_sort = views
            .values()
            .map(|view| view.listed_at())
            .chain(cursor.as_ref().and_then(|cursor| cursor.min_sort))
            .min();
        let seen = cursor.as_ref().map_or(0, |cursor| cursor.seen)
            + u32::try_from(ids.len()).unwrap_or(u32::MAX);
        let updated = ListCursor::upsert_by_id(list.key())
            .page_token(next.clone())
            .min_sort(min_sort)
            .complete(next.is_none())
            .seen(seen)
            .before(before)
            .exec(write.exec())
            .await?;
        write.publish().await?;
        Ok(Page {
            listed: ids.len(),
            seen: updated.seen,
            more: !finished(&updated, limit, now),
        })
    }
}

impl Inner {
    /// Whether `list` has [`WARM`] threads stored without a gap, or everything Gmail has.
    async fn is_warm(&self, list: &ListId) -> Result<bool> {
        let mut db = self.db.clone();
        let Some(bound) = db::coverage(&mut db, list).await? else {
            return Ok(false);
        };
        if bound == i64::MIN {
            return Ok(true);
        }
        let fields = ListEntry::fields();
        let covered = ListEntry::filter(
            fields
                .list_id()
                .in_list(list.members())
                .and(fields.sort().ge(bound)),
        )
        .limit(WARM as usize)
        .exec(&mut db)
        .await?;
        Ok(covered.len() >= WARM as usize)
    }
}

/// What one [`Inner::backfill_page`] did.
pub(super) struct Page {
    /// Threads Gmail listed on the page.
    pub listed: usize,
    /// Threads the pass has listed so far.
    pub seen: u32,
    /// The pass has more to do.
    pub more: bool,
}

impl Inner {
    /// Fetches in `lane` the rows ([`rows`](crate::provider::Provider::rows)) of the
    /// `(id, version)` pairs the provider listed that are missing locally or changed since they
    /// were stored.
    pub(crate) async fn fetch_stale(
        &self,
        lane: Lane,
        listed: &[(String, u64)],
    ) -> Result<Vec<Fetched>> {
        let mut db = self.db.clone();
        let ids: Vec<&str> = listed.iter().map(|(id, _)| id.as_str()).collect();
        let stored: HashMap<String, u64> =
            ThreadRow::filter(ThreadRow::fields().id().in_list(ids.as_slice()))
                .exec(&mut db)
                .await?
                .into_iter()
                .map(|thread| (thread.id, thread.version))
                .collect();
        let stale: Vec<String> = listed
            .iter()
            .filter(|(id, version)| stored.get(id).is_none_or(|stored| version > stored))
            .map(|(id, _)| id.clone())
            .collect();
        // What a changed thread already has is never fetched in full again.
        let mut messages: HashMap<String, HashSet<String>> = HashMap::new();
        for row in MessageRow::filter(MessageRow::fields().thread_id().in_list(stale.as_slice()))
            .exec(&mut db)
            .await?
        {
            messages.entry(row.thread_id).or_default().insert(row.id);
        }
        let mail = &self.mail;
        let fetched = stream::iter(stale)
            .map(|id| {
                let stored = messages.remove(&id).unwrap_or_default();
                async move { mail.rows(&id, &stored, lane, ATTEMPTS).await }
            })
            .buffer_unordered(FETCH_CONCURRENCY)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;
        Ok(fetched.into_iter().flatten().collect())
    }
}

impl Store {
    /// Brings the latest conversations with `email` into the store from the provider, for when
    /// local mail doesn't reach back far enough. It fetches the newest [`RECENT_THREADS`]
    /// threads from, to, copying or blind-copying `email`, drafts left out, unless they're stored
    /// and current, through the store's retry policy. [`recent_threads`](Self::recent_threads) then
    /// lists them.
    ///
    /// # Errors
    /// As [`sync`](Self::sync).
    pub async fn fetch_recent_threads(&self, email: &str) -> Result<()> {
        let inner = &self.inner;
        // Saving a thread needs the account's identity, but it doesn't need to wait for a sync.
        inner.bootstrapped().await?;
        let listed = inner
            .mail
            .list(
                Listing {
                    selection: Selection::Contact(email),
                    router: &inner.router(),
                    page: None,
                    before: None,
                    max: RECENT_THREADS,
                },
                Lane::Show,
            )
            .await?
            .threads;
        let fetched = inner.fetch_stale(Lane::Show, &listed).await?;
        if fetched.is_empty() {
            return Ok(());
        }
        let router = inner.router();
        let mut db = inner.db.clone();
        let mut write = inner.begin(&mut db).await?;
        for rows in fetched {
            if let Some(id) = truth::save_rows(write.exec(), rows).await? {
                reindex(write.exec(), &id, &router).await?;
            }
        }
        write.publish().await
    }
}

/// A round's passes: the [`PLAN`], then one per routed split, with the list on screen moved to
/// the front.
fn passes(splits: &[&str], on_screen: Option<&ListId>) -> Vec<(ListId, Limit)> {
    let mut passes: Vec<(ListId, Limit)> = PLAN
        .into_iter()
        .chain(
            splits
                .iter()
                .map(|id| (ListId::Split((*id).to_owned()), Limit::Cap(LIST_CAP))),
        )
        .collect();
    if let Some(at) = passes.iter().position(|(list, _)| Some(list) == on_screen) {
        let shown = passes.remove(at);
        passes.insert(0, shown);
    }
    passes
}

fn finished(cursor: &ListCursor, limit: Limit, now: Timestamp) -> bool {
    cursor.complete
        || match limit {
            Limit::None => false,
            Limit::Window(window) => cursor
                .min_sort
                .is_some_and(|oldest| oldest < now.as_millisecond() - window),
            Limit::Cap(cap) => cursor.seen >= cap,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_on_screen_goes_first() {
        let split = ListId::Split("vip".into());
        let order = |on_screen: Option<&ListId>| {
            passes(&["vip"], on_screen)
                .into_iter()
                .map(|(list, _)| list)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            order(None),
            [
                ListId::All,
                ListId::Inbox,
                ListId::Important,
                ListId::Other,
                split.clone()
            ]
        );
        assert_eq!(
            order(Some(&ListId::Important)),
            [
                ListId::Important,
                ListId::All,
                ListId::Inbox,
                ListId::Other,
                split.clone()
            ]
        );
        assert_eq!(
            order(Some(&split)),
            [
                split.clone(),
                ListId::All,
                ListId::Inbox,
                ListId::Important,
                ListId::Other
            ]
        );
        assert_eq!(
            order(Some(&ListId::Starred)),
            order(None),
            "lists without a pass don't change the round"
        );
    }

    #[test]
    fn window_limit_uses_reference_time() {
        let now: Timestamp = "2026-11-17T14:00:00Z".parse().expect("ts");
        let cursor = |oldest_ms: i64| ListCursor {
            id: ListId::All.key().to_owned(),
            page_token: Some("next".into()),
            min_sort: Some(oldest_ms),
            complete: false,
            seen: 10,
            before: None,
        };
        let cutoff = now.as_millisecond() - WINDOW_MS;
        assert!(!finished(&cursor(cutoff), Limit::Window(WINDOW_MS), now));
        assert!(finished(&cursor(cutoff - 1), Limit::Window(WINDOW_MS), now));
    }
}
