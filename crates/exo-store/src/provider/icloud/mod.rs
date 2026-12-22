//! iCloud Mail behind the seam: IMAP and SMTP, through [`Mail`], read as the store's rows.
//!
//! IMAP numbers messages by folder and keeps no conversations or history, so the account has an
//! index beside its store ([`index`]) that gives messages their ids and says what changed. The
//! mailbox is the truth: the index is made from it, and made again when it's lost.
//!
//! Apple has no API for other apps to read an account's rules, automatic reply or contact photos
//! with an app-specific password, so those are [`Error::Unsupported`] or empty.

mod calls;
mod drafts;
mod fetch;
mod folders;
mod index;
mod parse;
mod refresh;
mod search;
mod select;
mod triage;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures::future::BoxFuture;
use jiff::Timestamp;
use tokio::sync::{Mutex, watch};

pub(crate) use self::calls::GONE;
use self::calls::Mail;
use self::fetch::Depth;
use self::folders::{Folders, Role};
use self::index::{Filter, Index};
use self::refresh::Rotation;
use self::search::Searched;
use super::{
    Account, Changes, Cursors, DraftHandle, Fetched, Find, Found, Labelled, Labels, Listed,
    Listing, Parsed, Provider, Searching, Sent,
};
use crate::api::Failure;
use crate::bulk::{SenderRule, SenderRuleUndo};
use crate::connection::{Connection, Debounce, Outage};
use crate::contacts::{ContactList, PhotoMetadata, ProviderContacts};
use crate::db::Mailbox;
use crate::drafts::SendFailure;
use crate::error::{Error, ProviderError, Result};
use crate::ids::ThreadId;
use crate::model::Alias;
use crate::mutation::Step;
use crate::out_of_office::AutoReply;
use crate::query::{LabelIndex, SearchQuery};
use crate::quota::Lane;
use crate::sync::ATTEMPTS;
use crate::view::Router;

/// The domains of Apple's addresses. A name is the same person's at each.
const DOMAINS: [&str; 3] = ["icloud.com", "me.com", "mac.com"];

/// An iCloud Mail account.
pub(crate) struct ICloud {
    mail: Mail,
    index: Index,
    /// The mailbox's folders, once read.
    folders: RwLock<Option<Arc<Folders>>>,
    /// Held by a round of [`refresh`](Self::refresh), so that there's one at a time.
    round: Mutex<()>,
    /// Held while a folder is read into the index or changed, so that a change made while the
    /// folder was being read isn't written over with what was read before it.
    gate: Mutex<()>,
    rotation: std::sync::Mutex<Rotation>,
    searched: std::sync::Mutex<Option<Searched>>,
    /// The messages being moved, by row: where to, and the last UID that folder had. One whose
    /// answer was lost is still here when it's moved again.
    moving: std::sync::Mutex<HashMap<i64, (String, u32)>>,
}

impl ICloud {
    /// The account `client` is signed in to, with its index at `index`, for a store in `dir`
    /// whose outages end as `debounce` says.
    pub fn new(
        client: icloud::Client,
        base: Duration,
        debounce: Debounce,
        dir: &Path,
        index: &Path,
    ) -> Result<Self> {
        Ok(Self {
            mail: Mail::new(client, base, debounce, dir),
            index: Index::open(index).map_err(|error| Error::Io {
                path: index.to_owned(),
                source: std::io::Error::other(error),
            })?,
            folders: RwLock::new(None),
            round: Mutex::new(()),
            gate: Mutex::new(()),
            rotation: std::sync::Mutex::default(),
            searched: std::sync::Mutex::new(None),
            moving: std::sync::Mutex::default(),
        })
    }

    async fn ping(&self) -> Result<(), Failure> {
        self.mail
            .call(
                Lane::Act,
                1,
                |mut session| async move { session.noop().await },
            )
            .await
    }

    /// Who the account is: its address at each of Apple's domains, and the name on the last
    /// message it sent, since iCloud has no other to give.
    async fn whoami(&self) -> Result<Account> {
        let email = self.mail.email().to_owned();
        let mut addresses = vec![email.to_lowercase()];
        if let Some((name, domain)) = email.to_lowercase().split_once('@')
            && DOMAINS.contains(&domain)
        {
            addresses.extend(
                DOMAINS
                    .iter()
                    .filter(|other| **other != domain)
                    .map(|other| format!("{name}@{other}")),
            );
        }
        let folders = self.folders().await?;
        let sent = Filter {
            folders: folders
                .folder(Role::Sent)
                .map(str::to_owned)
                .into_iter()
                .collect(),
            flag: None,
        };
        let newest = self
            .index
            .page(&sent, (i64::MAX, i64::MAX), 1)
            .map_err(Failure::from)?;
        let name = self
            .read(&newest, Depth::Headers, Lane::Show, ATTEMPTS)
            .await?
            .first()
            .and_then(|(_, raw)| {
                let headers = parse::headers(&raw.header);
                let from = parse::value(&headers, "From").map(Mailbox::parse_list)?;
                from.into_iter().next()?.name
            })
            .filter(|name| !name.trim().is_empty());
        Ok(Account {
            addresses,
            name: name.clone(),
            aliases: vec![Alias {
                email,
                name,
                signature: None,
                default: true,
                primary: true,
                active: true,
            }],
        })
    }
}

impl Provider for ICloud {
    fn connection(&self) -> watch::Receiver<Connection> {
        self.mail.connection()
    }

    fn down(&self, outage: Outage) {
        self.mail.down(outage);
    }

    fn reached(&self, mail: bool) {
        self.mail.reached(mail);
    }

    fn check(&self) -> BoxFuture<'_, Result<(), Failure>> {
        Box::pin(self.ping())
    }

    fn start(&self) -> BoxFuture<'_, Result<Cursors>> {
        Box::pin(self.start())
    }

    fn labels(&self) -> BoxFuture<'_, Result<Labels>> {
        Box::pin(self.labels())
    }

    fn account(&self) -> BoxFuture<'_, Result<Account>> {
        Box::pin(self.whoami())
    }

    fn changes<'a>(&'a self, since: &'a Cursors) -> BoxFuture<'a, Result<Option<Changes>>> {
        Box::pin(self.changes(since))
    }

    fn list<'a>(&'a self, listing: Listing<'a>, lane: Lane) -> BoxFuture<'a, Result<Listed>> {
        Box::pin(self.list(listing, lane))
    }

    fn rows<'a>(
        &'a self,
        id: &'a str,
        stored: &'a HashSet<String>,
        lane: Lane,
        attempts: u32,
    ) -> BoxFuture<'a, Result<Option<Fetched>, Failure>> {
        Box::pin(self.rows(id, stored, lane, attempts))
    }

    fn thread<'a>(
        &'a self,
        id: &'a str,
        lane: Lane,
        attempts: u32,
    ) -> BoxFuture<'a, Result<Option<Fetched>, Failure>> {
        Box::pin(self.thread(id, lane, attempts))
    }

    fn message<'a>(
        &'a self,
        id: &'a str,
        full: bool,
        lane: Lane,
        attempts: u32,
    ) -> BoxFuture<'a, Result<Option<Parsed>, Failure>> {
        Box::pin(self.message(id, full, lane, attempts))
    }

    fn bodies<'a>(
        &'a self,
        _thread: &'a str,
        missing: &'a [String],
        lane: Lane,
        attempts: u32,
    ) -> BoxFuture<'a, Result<Vec<Parsed>, Failure>> {
        Box::pin(self.bodies(missing, lane, attempts))
    }

    fn part<'a>(
        &'a self,
        message: &'a str,
        attachment: Option<&'a str>,
        part: &'a str,
        lane: Lane,
        progress: Option<::gmail::Progress>,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(self.part(message, attachment, part, lane, progress))
    }

    fn search<'a>(&'a self, searching: Searching<'a>, lane: Lane) -> BoxFuture<'a, Result<Found>> {
        Box::pin(self.search(searching, lane))
    }

    fn find<'a>(&'a self, find: Find<'a>) -> BoxFuture<'a, Result<Vec<ThreadId>>> {
        Box::pin(self.find(find))
    }

    fn find_threads<'a>(
        &'a self,
        query: &'a str,
        labels: &'a LabelIndex,
        router: &'a Router,
    ) -> BoxFuture<'a, Result<Vec<ThreadId>>> {
        Box::pin(async move {
            let parsed = SearchQuery::parse(query);
            self.find_threads(&parsed, labels, router).await
        })
    }

    fn set_sender_rule<'a>(
        &'a self,
        _from: &'a str,
        _rule: SenderRule,
    ) -> BoxFuture<'a, Result<SenderRuleUndo>> {
        Box::pin(async { Err(Error::Unsupported("Sender rules")) })
    }

    fn undo_sender_rule<'a>(&'a self, _undo: &'a SenderRuleUndo) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Err(Error::Unsupported("Sender rules")) })
    }

    fn delete_block_rules<'a>(&'a self, _from: &'a str) -> BoxFuture<'a, Result<usize>> {
        Box::pin(async { Err(Error::Unsupported("Sender rules")) })
    }

    fn thread_source<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<serde_json::Value>> {
        Box::pin(self.thread_source(id))
    }

    fn auto_reply(&self) -> BoxFuture<'_, Result<AutoReply>> {
        Box::pin(async { Err(Error::Unsupported("Automatic replies")) })
    }

    fn update_auto_reply<'a>(&'a self, _reply: &'a AutoReply) -> BoxFuture<'a, Result<AutoReply>> {
        Box::pin(async { Err(Error::Unsupported("Automatic replies")) })
    }

    fn sync_contacts<'a>(
        &'a self,
        _account: &'a str,
        _kept: Option<&'a ProviderContacts>,
        listed: Timestamp,
    ) -> BoxFuture<'a, Result<(ProviderContacts, bool)>> {
        Box::pin(async move {
            let none = ProviderContacts {
                listed,
                saved: ContactList::default(),
                directory: ContactList::default(),
                other: ContactList::default(),
            };
            Ok((none, true))
        })
    }

    fn my_photo_metadata(&self) -> BoxFuture<'_, Result<Option<PhotoMetadata>>> {
        Box::pin(async { Ok(None) })
    }

    fn contact_photo<'a>(&'a self, _locator: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>>> {
        Box::pin(async { Ok(None) })
    }

    fn apply<'a>(&'a self, thread: &'a str, step: &'a Step) -> BoxFuture<'a, Result<(), Failure>> {
        Box::pin(self.apply(thread, step))
    }

    fn relabel_messages<'a>(
        &'a self,
        ids: &'a [String],
        add: &'a [String],
        remove: &'a [String],
    ) -> BoxFuture<'a, Result<(), Failure>> {
        Box::pin(self.relabel_messages(ids, add, remove, Lane::Sync, crate::bulk::ATTEMPTS))
    }

    fn relabel_thread<'a>(
        &'a self,
        id: &'a str,
        add: &'a [String],
        remove: &'a [String],
    ) -> BoxFuture<'a, Result<(), Failure>> {
        Box::pin(self.relabel_thread(id, add, remove, Lane::Sync, crate::bulk::ATTEMPTS))
    }

    fn thread_labels<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Labelled>, Failure>> {
        Box::pin(self.thread_labels(id))
    }

    fn draft_message<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<String>, Failure>> {
        Box::pin(self.draft_message(id))
    }

    fn find_draft<'a>(
        &'a self,
        message: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, Failure>> {
        Box::pin(self.draft_message(message))
    }

    fn drafts_with<'a>(
        &'a self,
        rfc822_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, Failure>> {
        Box::pin(self.drafts_with(rfc822_id))
    }

    fn create_draft<'a>(
        &'a self,
        raw: &'a [u8],
        _thread: Option<&'a str>,
        progress: Option<&'a ::gmail::Progress>,
    ) -> BoxFuture<'a, Result<DraftHandle, Failure>> {
        Box::pin(self.create_draft(raw, progress))
    }

    fn update_draft<'a>(
        &'a self,
        id: &'a str,
        raw: &'a [u8],
        _thread: Option<&'a str>,
        progress: Option<&'a ::gmail::Progress>,
    ) -> BoxFuture<'a, Result<DraftHandle, Failure>> {
        Box::pin(self.update_draft(id, raw, progress))
    }

    fn send_draft<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Sent, Failure>> {
        Box::pin(self.send_draft(id))
    }

    fn find_sent<'a>(&'a self, rfc822_id: &'a str) -> BoxFuture<'a, Result<Option<Sent>, Failure>> {
        Box::pin(self.find_sent(rfc822_id))
    }

    fn delete_draft<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Failure>> {
        Box::pin(self.delete_draft(id))
    }

    fn refusal(&self, error: &ProviderError) -> SendFailure {
        drafts::refusal(error)
    }
}
