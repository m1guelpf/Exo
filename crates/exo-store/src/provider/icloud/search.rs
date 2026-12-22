//! Searching: Exo's query as `UID SEARCH` criteria, asked of each folder, newest first, with each
//! hit kept only if what it says of itself doesn't rule it out, since the server searches for
//! parts of words and knows nothing of Exo's lists.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use jiff::Timestamp;

use super::ICloud;
use super::fetch::Depth;
use super::folders::{Folders, Role};
use super::index::Indexed;
use super::parse::{self, Read};
use crate::api::Failure;
use crate::error::Result;
use crate::ids::ThreadId;
use crate::provider::{Dated, Found, Searching};
use crate::query::{LabelIndex, SearchQuery};
use crate::quota::Lane;
use crate::view::{Router, ThreadView};

/// Messages a page of a select-all's search reads.
const FIND_PAGE: usize = 200;

/// The last search, whose later pages are asked for by where they start.
pub(super) struct Searched {
    query: String,
    messages: Arc<Vec<Indexed>>,
}

impl ICloud {
    /// A page of the messages `searching` finds, newest first.
    pub(super) async fn search(&self, searching: Searching<'_>, lane: Lane) -> Result<Found> {
        let from: usize = searching
            .page
            .and_then(|page| page.parse().ok())
            .unwrap_or_default();
        let folders = self.folders().await?;
        let messages = self
            .searched(
                searching.query,
                searching.labels,
                searching.router,
                from,
                lane,
            )
            .await?;
        let to = messages.len().min(from + searching.size as usize);
        let hits = self
            .hits(
                messages.get(from..to).unwrap_or_default(),
                &folders,
                searching.query,
                searching.labels,
                searching.router,
                lane,
            )
            .await?
            .into_iter()
            .map(|message| (message.thread, message.id))
            .collect();
        Ok(Found {
            hits,
            next: (to < messages.len()).then(|| to.to_string()),
        })
    }

    /// Every conversation `query` finds, newest first.
    pub(super) async fn find_threads(
        &self,
        query: &SearchQuery,
        labels: &LabelIndex,
        router: &Router,
    ) -> Result<Vec<ThreadId>> {
        self.threads_of(query, labels, router, |_, _| true).await
    }

    /// Every conversation a select-all's search `query` finds `dated` so against the cutoff
    /// `before`.
    pub(super) async fn find_search(
        &self,
        query: &SearchQuery,
        labels: &LabelIndex,
        router: &Router,
        before: Timestamp,
        dated: Dated<'_>,
    ) -> Result<Vec<ThreadId>> {
        let before = before.as_millisecond();
        self.threads_of(query, labels, router, |message, folders| match dated {
            Dated::AtOrBefore { label } => {
                message.date <= before
                    && label.is_none_or(|label| {
                        folders
                            .labels(message)
                            .iter()
                            .any(|carried| carried == label)
                    })
            }
            Dated::After => message.date > before,
        })
        .await
    }

    /// The conversations of `query`'s hits that `counts`, newest first.
    async fn threads_of(
        &self,
        query: &SearchQuery,
        labels: &LabelIndex,
        router: &Router,
        counts: impl Fn(&Indexed, &Folders) -> bool,
    ) -> Result<Vec<ThreadId>> {
        let folders = self.folders().await?;
        let messages = self.searched(query, labels, router, 0, Lane::Sync).await?;
        let mut found: Vec<ThreadId> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for chunk in messages.chunks(FIND_PAGE) {
            let hits = self
                .hits(chunk, &folders, query, labels, router, Lane::Sync)
                .await?;
            for message in hits {
                if counts(&message, &folders) && seen.insert(message.thread.clone()) {
                    found.push(ThreadId::new(message.thread));
                }
            }
        }
        Ok(found)
    }

    /// Every message the server finds for `query`, newest first: as it did for the page before,
    /// when this one starts `from` further on.
    async fn searched(
        &self,
        query: &SearchQuery,
        labels: &LabelIndex,
        router: &Router,
        from: usize,
        lane: Lane,
    ) -> Result<Arc<Vec<Indexed>>, Failure> {
        let last = || {
            self.searched
                .lock()
                .expect("the search lock is never poisoned")
        };
        if from > 0
            && let Some(searched) = last().as_ref()
            && searched.query == query.raw()
        {
            return Ok(searched.messages.clone());
        }
        let folders = self.folders().await?;
        let names = if query.includes_spam_trash() {
            folders.without(&[Role::Drafts])
        } else {
            folders.without(&[Role::Drafts, Role::Junk, Role::Deleted])
        };
        let criteria = query.to_imap(labels, &router.me.addresses);
        let messages = Arc::new(self.matching(&names, &criteria, lane).await?);
        *last() = Some(Searched {
            query: query.raw().to_owned(),
            messages: messages.clone(),
        });
        Ok(messages)
    }

    /// Those of `messages` that nothing they say of themselves rules out.
    async fn hits(
        &self,
        messages: &[Indexed],
        folders: &Folders,
        query: &SearchQuery,
        labels: &LabelIndex,
        router: &Router,
        lane: Lane,
    ) -> Result<Vec<Indexed>, Failure> {
        let known = self.known(messages, lane).await?;
        let read = self
            .read(&known, Depth::Headers, lane, crate::sync::ATTEMPTS)
            .await?;
        Ok(read
            .into_iter()
            .filter(|(indexed, raw)| {
                let row = parse::parse(
                    &Read {
                        indexed,
                        header: &raw.header,
                        parts: &raw.parts,
                        texts: &[],
                        full: false,
                    },
                    folders,
                )
                .message;
                let files = parse::files(&indexed.id, &raw.parts);
                let keys = row.label_ids.clone();
                let view =
                    ThreadView::new(indexed.thread.clone(), vec![row], &[], &BTreeSet::new());
                let lists = router.list_ids(&view, &[]);
                let carried: Vec<&str> = keys.iter().map(String::as_str).chain(lists).collect();
                query.may_match_message(&view, &files, &carried, labels, &router.me.addresses)
            })
            .map(|(indexed, _)| indexed.clone())
            .collect())
    }
}
