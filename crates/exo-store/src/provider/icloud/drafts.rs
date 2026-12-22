//! Drafts, and sending them.
//!
//! A draft is a message in Drafts, so a draft's id and its message's are one id. IMAP can't
//! change a message, so a changed draft is added again and the old one deleted; the draft's id
//! follows the new one.
//!
//! Sending is three steps, none of which the server takes with the others: the message goes to
//! the outgoing server, a copy goes to Sent Messages, and the draft goes away. The index notes
//! when the first is done, so that whatever stops the rest, trying again never sends the message
//! a second time.

use std::sync::Arc;

use gmail::mime::fnv1a;
use gmail::{Progress, Transfer};
use icloud::Command;
use jiff::Timestamp;

use super::ICloud;
use super::calls::{enter, gone};
use super::folders::Role;
use super::index::{Indexed, Listed};
use super::parse;
use crate::api::Failure;
use crate::db::Mailbox;
use crate::drafts::SendFailure;
use crate::error::ProviderError;
use crate::provider::{DraftHandle, Sent};
use crate::quota::Lane;

/// Tries at putting a sent message in Sent Messages.
const COPY_ATTEMPTS: u32 = 3;

impl ICloud {
    /// The message draft `id` holds now: itself, while it's in Drafts.
    pub(super) async fn draft_message(&self, id: &str) -> Result<Option<String>, Failure> {
        Ok(self.draft(id).await?.map(|message| message.id))
    }

    /// Draft `id`, while it's in Drafts.
    async fn draft(&self, id: &str) -> Result<Option<Indexed>, Failure> {
        let folders = self.folders().await?;
        Ok(self
            .index
            .message(id)?
            .filter(|message| folders.role(&message.folder) == Some(Role::Drafts)))
    }

    /// The drafts whose Message-ID is `rfc822_id`.
    pub(super) async fn drafts_with(&self, rfc822_id: &str) -> Result<Vec<String>, Failure> {
        Ok(self
            .in_folder(Role::Drafts, rfc822_id)
            .await?
            .into_iter()
            .map(|message| message.id)
            .collect())
    }

    /// The sent message with Message-ID `rfc822_id`, if there is one.
    pub(super) async fn find_sent(&self, rfc822_id: &str) -> Result<Option<Sent>, Failure> {
        Ok(self
            .in_folder(Role::Sent, rfc822_id)
            .await?
            .into_iter()
            .next()
            .map(sent))
    }

    /// A new draft holding `raw`.
    pub(super) async fn create_draft(
        &self,
        raw: &[u8],
        progress: Option<&Progress>,
    ) -> Result<DraftHandle, Failure> {
        let made = self
            .put(Role::Drafts, &["\\Draft", "\\Seen"], raw, progress, 1)
            .await?;
        Ok(DraftHandle {
            thread: made.as_ref().map(|draft| draft.thread.clone()),
            id: made.as_ref().map(|draft| draft.id.clone()),
            message: made.map(|draft| draft.id),
        })
    }

    /// Draft `id` holding `raw` now: a new draft of it, and `id` deleted.
    pub(super) async fn update_draft(
        &self,
        id: &str,
        raw: &[u8],
        progress: Option<&Progress>,
    ) -> Result<DraftHandle, Failure> {
        let made = self.create_draft(raw, progress).await?;
        // The new draft is the one kept; the old one stays in Drafts until it's deleted.
        if let Err(failure) = self.delete_draft(id).await {
            log::warn!("deleting an edited draft's old copy: {}", failure.message());
        }
        Ok(made)
    }

    /// Deletes draft `id`. One that's gone already is.
    pub(super) async fn delete_draft(&self, id: &str) -> Result<(), Failure> {
        let _gate = self.gate.lock().await;
        let Some(draft) = self.draft(id).await? else {
            return Ok(());
        };
        let validity = self.uid_validity(&draft.folder)?;
        let (folder, uid) = (draft.folder.as_str(), draft.uid);
        self.mail
            .call(Lane::Act, 1, |mut session| async move {
                enter(&mut session, folder, validity).await?;
                session.expunge(&uid.to_string()).await
            })
            .await?;
        self.index.remove(folder, &[uid])?;
        Ok(())
    }

    /// Sends draft `id`.
    pub(super) async fn send_draft(&self, id: &str) -> Result<Sent, Failure> {
        let Some(draft) = self.draft(id).await? else {
            return Err(gone("the draft"));
        };
        let Some(raw) = self.raw(&draft).await? else {
            return Err(gone("the draft"));
        };
        // Which version of the draft went: an edited one is another message to send.
        let version = format!(
            "{} {:016x}",
            draft.message_id.as_deref().unwrap_or_default(),
            fnv1a(&raw)
        );
        if !self.index.was_sent(&version)? {
            let (from, to) = envelope(&raw, self.mail.email());
            self.mail
                .send(&from, &to, &parse::without_bcc(&raw))
                .await?;
            self.index.set_sent(&version)?;
        }
        match self.file_sent(&draft, &raw).await {
            Ok(sent) => Ok(sent),
            // It went. What's left is done once iCloud answers again.
            Err(Failure::Transient(error)) => Err(Failure::Offline(error)),
            Err(Failure::Permanent(error)) => {
                log::warn!("a sent message has no copy in Sent Messages: {error}");
                Ok(Sent {
                    message: None,
                    thread: Some(draft.thread),
                })
            }
            Err(failure) => Err(failure),
        }
    }

    /// Puts sent draft `draft` in Sent Messages, unless it's there, and takes it out of Drafts.
    async fn file_sent(&self, draft: &Indexed, raw: &[u8]) -> Result<Sent, Failure> {
        let there = match &draft.message_id {
            Some(message_id) => self
                .in_folder(Role::Sent, message_id)
                .await?
                .into_iter()
                .next(),
            None => None,
        };
        let copy = match there {
            Some(copy) => Some(copy),
            None => {
                self.put(Role::Sent, &["\\Seen"], raw, None, COPY_ATTEMPTS)
                    .await?
            }
        };
        if let Err(failure) = self.delete_draft(&draft.id).await {
            log::warn!("deleting a sent draft: {}", failure.message());
        }
        Ok(copy.map_or_else(
            || Sent {
                message: None,
                thread: Some(draft.thread.clone()),
            },
            sent,
        ))
    }

    /// Adds `raw` to `role`'s folder, making it if there's none. Returns the message there.
    async fn put(
        &self,
        role: Role,
        flags: &[&str],
        raw: &[u8],
        progress: Option<&Progress>,
        attempts: u32,
    ) -> Result<Option<Indexed>, Failure> {
        let mut folders = self.folders().await?;
        if folders.folder(role).is_none() {
            self.mail
                .call(Lane::Act, attempts, |mut session| async move {
                    session.create(role.name()).await
                })
                .await?;
            self.refresh(Lane::Act).await?;
            folders = self.folders().await?;
        }
        let Some(folder) = folders.folder(role) else {
            return Err(gone(role.name()));
        };
        let _gate = self.gate.lock().await;
        let now = Timestamp::now();
        let progress: Option<icloud::Progress> = progress.cloned().map(|progress| {
            Arc::new(move |done: u64, total: u64| {
                progress(Transfer {
                    done,
                    total: Some(total),
                });
            }) as icloud::Progress
        });
        let progress = progress.as_ref();
        let uid = self
            .mail
            .call(Lane::Act, attempts, |mut session| async move {
                session
                    .append(folder, flags, Some(now), raw.to_vec(), progress)
                    .await
            })
            .await?;
        let headers = parse::identity(parse::split_header(raw).0);
        let uid = match (uid, &headers.message_id) {
            (Some(uid), _) => Some(uid),
            (None, Some(message_id)) => self.uids_with(folder, message_id).await?.last().copied(),
            (None, None) => None,
        };
        let Some(uid) = uid else {
            return Ok(None);
        };
        // The server keeps dates to the second.
        let date = now.as_second() * 1000;
        self.index.add(
            folder,
            &[Listed {
                uid,
                date,
                size: u32::try_from(raw.len()).unwrap_or(u32::MAX),
                flags: flags.iter().map(|flag| (*flag).to_owned()).collect(),
            }],
            false,
        )?;
        let mut added = self.index.find(folder, &[uid])?;
        if let Some(message) = added.iter().find(|message| message.id.is_empty()) {
            self.index.identify(&[(message.row, headers)])?;
            added = self.index.find(folder, &[uid])?;
        }
        Ok(added.pop())
    }

    /// The messages in `role`'s folder with Message-ID `message_id`, the newest first, as the
    /// server has them now.
    async fn in_folder(&self, role: Role, message_id: &str) -> Result<Vec<Indexed>, Failure> {
        let message_id = message_id.trim_matches(['<', '>']);
        let folders = self.folders().await?;
        let Some(folder) = folders.folder(role) else {
            return Ok(Vec::new());
        };
        let uids = self.uids_with(folder, message_id).await?;
        let _gate = self.gate.lock().await;
        let have = self.index.uids(folder)?;
        let new: Vec<u32> = uids
            .iter()
            .copied()
            .filter(|uid| !have.contains(uid))
            .collect();
        if !new.is_empty()
            && let Some(validity) = self.uid_validity(folder)?
        {
            self.list_uids(folder, validity, &icloud::uid_set(&new), false, Lane::Act)
                .await?;
        }
        let found = self.index.find(folder, &uids)?;
        let mut found = self.known(&found, Lane::Act).await?;
        found.retain(|message| message.message_id.as_deref() == Some(message_id));
        found.sort_by_key(|message| std::cmp::Reverse(message.uid));
        Ok(found)
    }

    /// The UIDs of `folder`'s messages with Message-ID `message_id`, in order.
    async fn uids_with(&self, folder: &str, message_id: &str) -> Result<Vec<u32>, Failure> {
        let criteria = Command::new("HEADER Message-ID ").string(message_id);
        let criteria = &criteria;
        let mut uids = self
            .mail
            .call(Lane::Act, 2, |mut session| async move {
                session.select(folder).await?;
                session.search(criteria.clone()).await
            })
            .await?;
        uids.sort_unstable();
        Ok(uids)
    }
}

fn sent(message: Indexed) -> Sent {
    Sent {
        message: Some(message.id),
        thread: Some(message.thread),
    }
}

/// Who `raw` is from and everyone it goes to, each once. A message that doesn't say who it's
/// from is from `me`.
fn envelope(raw: &[u8], me: &str) -> (String, Vec<String>) {
    let headers = parse::headers(parse::split_header(raw).0);
    let addresses = |name: &str| {
        headers
            .iter()
            .filter(|header| header.name.eq_ignore_ascii_case(name))
            .flat_map(|header| Mailbox::parse_list(&header.value))
            .map(|mailbox| mailbox.email)
            .collect::<Vec<_>>()
    };
    let from = addresses("From").into_iter().next();
    let mut to: Vec<String> = Vec::new();
    for address in ["To", "Cc", "Bcc"].into_iter().flat_map(addresses) {
        if !to.iter().any(|known| known.eq_ignore_ascii_case(&address)) {
            to.push(address);
        }
    }
    (from.unwrap_or_else(|| me.to_owned()), to)
}

/// Why iCloud refused to send a message, from its answer.
pub(super) fn refusal(error: &ProviderError) -> SendFailure {
    let ProviderError::ICloud(icloud::Error::Smtp(reply)) = error else {
        return SendFailure::Other;
    };
    match (reply.enhanced(), reply.code) {
        (Some("5.3.4" | "5.2.3"), _) => SendFailure::TooLarge,
        // Apple's limits on how many messages and recipients a day.
        (Some("5.4.5" | "5.7.28" | "5.5.3"), _) | (None, 452) => SendFailure::QuotaExceeded,
        (Some(code), _) if code.starts_with("5.1.") => SendFailure::InvalidRecipients,
        (None, 552) => SendFailure::TooLarge,
        (None, 550 | 553) => SendFailure::InvalidRecipients,
        _ => SendFailure::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everyone_a_message_names_gets_it_once() {
        let raw = b"From: Ada <ada@icloud.com>\r\nTo: bo@x.com, \"Cy, Jr\" <cy@x.com>\r\n\
Cc: BO@x.com\r\nBcc: di@x.com\r\n\r\nTo: not@x.com\r\n";
        let (from, to) = envelope(raw, "me@icloud.com");
        assert_eq!(from, "ada@icloud.com");
        assert_eq!(to, ["bo@x.com", "cy@x.com", "di@x.com"]);
        assert_eq!(
            envelope(b"To: a@x\r\n\r\n", "me@icloud.com").0,
            "me@icloud.com"
        );
    }

    #[test]
    fn refusals_say_why() {
        let why = |code, text: &str| {
            refusal(&ProviderError::ICloud(icloud::Error::Smtp(icloud::Reply {
                code,
                text: text.into(),
            })))
        };
        assert_eq!(why(552, "5.3.4 too big"), SendFailure::TooLarge);
        assert_eq!(why(550, "5.1.1 who?"), SendFailure::InvalidRecipients);
        assert_eq!(why(550, "5.7.1 no"), SendFailure::Other);
        assert_eq!(why(553, "bad address"), SendFailure::InvalidRecipients);
    }
}
