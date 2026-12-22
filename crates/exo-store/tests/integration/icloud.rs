//! An iCloud account synced over IMAP and sending over SMTP: what the store has is checked
//! against the folders and flags of the mock's mailbox. Most tests run twice, against a server
//! with every extension Exo uses and against one with none.

use crate::support;

use std::collections::{BTreeMap, BTreeSet};

use exo_store::{
    Address, Draft, DraftAction, DraftRecord, Error, ListId, Mutation, Remote, Search, Store,
    ThreadDetail, ThreadId,
};
use jiff::Timestamp;
use mock_servers::{Config, Extensions, Failure, Held, ICLOUD_PASSWORD, ICloudFault, ICloudServer};
use support::{TempDir, unpaced};

const ADDRESS: &str = "maya@brightmoor.co";
const SENT: &str = "Sent Messages";
const TRASH: &str = "Deleted Messages";
const BOTH: [Extensions; 2] = [Extensions::All, Extensions::None];

struct Mail {
    server: ICloudServer,
    dir: TempDir,
    store: Store,
}

impl Mail {
    async fn start(extensions: Extensions) -> Self {
        let server = ICloudServer::start(&Config::default(), extensions)
            .await
            .expect("mock starts");
        let dir = TempDir::new();
        let store = open(&server, &dir).await;
        Self { server, dir, store }
    }

    async fn synced(extensions: Extensions) -> Self {
        let mail = Self::start(extensions).await;
        mail.sync().await;
        mail
    }

    async fn sync(&self) {
        for _ in 0..80 {
            if !self.store.sync().await.expect("sync").backfilling {
                return;
            }
        }
        panic!("backfill never finished");
    }

    /// Every thread of `list`.
    async fn threads(&self, list: &ListId) -> Vec<ThreadId> {
        let mut ids = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .store
                .list(list, after.as_ref(), 50)
                .await
                .expect("lists");
            ids.extend(page.threads.into_iter().map(|thread| thread.id));
            match page.next {
                Some(next) => after = Some(next),
                None => return ids,
            }
        }
    }

    async fn detail(&self, id: &ThreadId) -> ThreadDetail {
        self.store
            .thread(id)
            .await
            .expect("reads")
            .expect("a stored thread")
    }

    /// The `Message-ID`s of the messages in `list` that carry `label`.
    async fn listed(&self, list: &ListId, label: &str) -> BTreeSet<String> {
        let mut ids = BTreeSet::new();
        for thread in self.threads(list).await {
            for message in self.detail(&thread).await.messages {
                if message.labels.iter().any(|has| has == label) {
                    ids.extend(message.rfc822_id);
                }
            }
        }
        ids
    }

    /// The `Message-ID`s of the messages in the server's `folder`.
    fn held(&self, folder: &str) -> BTreeSet<String> {
        ids(self.server.messages(folder))
    }

    /// The thread of an Inbox message with more than one message, all in the Inbox, or of one
    /// message alone.
    async fn inbox_thread(&self, several: bool) -> ThreadDetail {
        for id in self.threads(&ListId::Inbox).await {
            let detail = self.detail(&id).await;
            let inbox = |label: &String| label == "INBOX";
            if (detail.messages.len() > 1) == several
                && detail
                    .messages
                    .iter()
                    .all(|message| message.labels.iter().any(inbox))
            {
                return detail;
            }
        }
        panic!("no such thread");
    }

    async fn apply(&self, thread: &ThreadId, mutation: Mutation) -> exo_store::Undo {
        let undo = self
            .store
            .apply(std::slice::from_ref(thread), mutation)
            .await
            .expect("applies");
        self.flush().await;
        undo
    }

    async fn flush(&self) {
        let report = self.store.flush().await.expect("flushes");
        assert!(report.failed.is_empty(), "{:?}", report.failed);
    }

    /// The folder and flags each of `messages` has on the server.
    fn places(&self, messages: &BTreeSet<String>) -> BTreeMap<String, (String, BTreeSet<String>)> {
        let mut places = BTreeMap::new();
        for folder in self.server.folders() {
            for held in self.server.messages(&folder) {
                if messages.contains(&held.message_id) {
                    let before =
                        places.insert(held.message_id.clone(), (folder.clone(), held.flags));
                    assert!(before.is_none(), "{} is in one folder", held.message_id);
                }
            }
        }
        places
    }

    /// Asserts that every one of `messages` is in `folder`.
    fn assert_in(&self, messages: &BTreeSet<String>, folder: &str) {
        let places = self.places(messages);
        assert_eq!(places.len(), messages.len(), "none is lost");
        for (id, (place, _)) in places {
            assert_eq!(place, folder, "{id}");
        }
    }

    async fn find(&self, raw: &str) -> BTreeSet<String> {
        let mut search = Search::new(raw);
        loop {
            let page = self.store.search_gmail(&search).await.expect("searches");
            search.add_gmail(page);
            if search.gmail_done() {
                break;
            }
        }
        let results = self
            .store
            .search(&mut search, 500, true, 15)
            .await
            .expect("reads")
            .results;
        let mut found = BTreeSet::new();
        for result in results {
            for message in self.detail(&result.thread.id).await.messages {
                found.extend(message.rfc822_id);
            }
        }
        found
    }

    async fn save(&self, draft: Draft) {
        self.store.save_draft(draft).await.expect("saves");
    }

    /// The messages in `folder` with `subject`.
    fn titled(&self, folder: &str, subject: &str) -> Vec<Held> {
        let mut held = self.server.messages(folder);
        held.retain(|held| held.subject == subject);
        held
    }
}

async fn open(server: &ICloudServer, dir: &TempDir) -> Store {
    Store::open_with(
        dir.path(),
        &format!("icloud {ADDRESS}"),
        Remote::icloud(
            server.endpoints(),
            ADDRESS,
            icloud::StaticPassword(ICLOUD_PASSWORD.to_owned()),
        ),
        unpaced(),
    )
    .await
    .expect("store opens")
}

fn ids(held: Vec<Held>) -> BTreeSet<String> {
    held.into_iter().map(|held| held.message_id).collect()
}

fn of(thread: &ThreadDetail) -> BTreeSet<String> {
    thread
        .messages
        .iter()
        .filter_map(|message| message.rfc822_id.clone())
        .collect()
}

fn letter(id: &str, subject: &str, answers: Option<&str>, body: &str) -> Vec<u8> {
    let answers = answers.map_or_else(String::new, |id| {
        format!("In-Reply-To: <{id}>\r\nReferences: <{id}>\r\n")
    });
    format!(
        "From: Ann Lee <ann@example.com>\r\nTo: Maya Okafor <{ADDRESS}>\r\nSubject: {subject}\r\n\
         Date: Tue, 17 Nov 2026 09:05:00 -0500\r\nMessage-ID: <{id}>\r\n{answers}\
         MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
    )
    .into_bytes()
}

/// A moment after the mock's "now".
fn now() -> Timestamp {
    "2026-11-17T14:05:00Z".parse().expect("a time")
}

fn draft(id: &str, subject: &str, body: &str, bcc: Option<&str>) -> Draft {
    let address = |name: &str, email: &str| Address {
        name: Some(name.into()),
        email: email.into(),
    };
    let record = DraftRecord {
        action: DraftAction::Compose,
        from: Some(address("Maya Okafor", ADDRESS)),
        to: vec![address("Ann", "ann@example.com")],
        cc: Vec::new(),
        bcc: bcc.map(|bcc| address("Bo", bcc)).into_iter().collect(),
        subject: subject.into(),
        body: body.into(),
        quoted_content: None,
        quoted_inlined: false,
        in_reply_to: None,
        in_reply_to_rfc822: None,
        references: Vec::new(),
        rfc822_id: format!("{id}@exo"),
        fingerprint: String::new(),
        attachments: Vec::new(),
        send_later: None,
        reminder: None,
    };
    let email = gmail::mime::Email {
        from: Some(gmail::mime::Mailbox::new("Maya Okafor", ADDRESS)),
        to: vec![gmail::mime::Mailbox::new("Ann", "ann@example.com")],
        bcc: bcc
            .map(|bcc| gmail::mime::Mailbox::new("Bo", bcc))
            .into_iter()
            .collect(),
        subject: subject.into(),
        html: Some(format!("<div>{body}</div>")),
        text: Some(body.into()),
        message_id: Some(format!("{id}@exo")),
        ..gmail::mime::Email::default()
    };
    Draft {
        id: id.into(),
        thread: None,
        adopted: None,
        record,
        raw: String::from_utf8(email.to_rfc822()).expect("MIME is ASCII"),
        complete: true,
        sending: false,
    }
}

#[tokio::test]
async fn folders_and_flags_become_lists() {
    for extensions in BOTH {
        let mail = Mail::synced(extensions).await;
        let inbox = mail.listed(&ListId::Inbox, "INBOX").await;
        assert_eq!(inbox, mail.held("INBOX"), "{extensions:?}");
        let unread: BTreeSet<String> = ids(mail
            .server
            .messages("INBOX")
            .into_iter()
            .filter(|held| !held.flags.contains("\\Seen"))
            .collect());
        let shown = mail.listed(&ListId::Inbox, "UNREAD").await;
        assert!(!unread.is_empty() && unread.is_subset(&shown));
        assert!(shown.is_disjoint(&inbox.difference(&unread).cloned().collect()));

        for (list, label, folder) in [
            (ListId::Spam, "SPAM", "Junk"),
            (ListId::Trash, "TRASH", TRASH),
        ] {
            while mail.store.backfill(&list, 100).await.expect("backfills") {}
            assert_eq!(mail.listed(&list, label).await, mail.held(folder));
        }

        let titles: BTreeSet<String> = mail
            .store
            .labels()
            .await
            .expect("labels")
            .into_iter()
            .map(|label| label.name)
            .collect();
        assert!(titles.contains("Projects/Atlas Launch"), "{titles:?}");
    }
}

#[tokio::test]
async fn a_message_reads_as_it_was_sent() {
    let mail = Mail::synced(Extensions::All).await;
    let mut files = 0;
    for id in mail.threads(&ListId::Inbox).await.into_iter().take(40) {
        for message in mail.detail(&id).await.messages {
            for file in &message.attachments {
                let bytes = mail
                    .store
                    .part_data(
                        &file.message_id,
                        file.attachment_id.as_deref(),
                        &file.part_id,
                    )
                    .await
                    .expect("downloads");
                let id = message.rfc822_id.as_ref().expect("a Message-ID");
                let held = mail
                    .server
                    .folders()
                    .iter()
                    .flat_map(|folder| mail.server.messages(folder))
                    .find(|held| held.message_id == *id)
                    .expect("on the server");
                let parsed = mail_parser::MessageParser::default()
                    .parse(&held.raw)
                    .expect("a message");
                assert!(
                    parsed.parts.iter().any(|part| part.contents() == bytes),
                    "{} is one of the message's parts",
                    file.filename
                );
                files += 1;
            }
        }
    }
    assert!(files > 0, "some have files");
}

#[tokio::test]
async fn new_mail_joins_its_conversation_and_changes_elsewhere_arrive() {
    for extensions in BOTH {
        let mail = Mail::synced(extensions).await;
        let thread = mail.inbox_thread(false).await;
        let first = thread.messages[0].rfc822_id.clone().expect("a Message-ID");
        mail.server.deliver(
            "INBOX",
            &letter(
                "reply-1@example.com",
                "Re: that",
                Some(&first),
                "Caf\u{e9} at noon?",
            ),
            &[],
            now(),
        );
        mail.sync().await;
        let joined = mail.detail(&thread.id).await;
        assert_eq!(joined.messages.len(), 2, "{extensions:?}: {joined:?}");
        let new = joined.messages.last().expect("two");
        assert_eq!(new.rfc822_id.as_deref(), Some("reply-1@example.com"));
        assert!(
            new.snippet.contains("Caf\u{e9} at noon?"),
            "{}",
            new.snippet
        );
        assert!(new.labels.iter().any(|label| label == "UNREAD"));

        // Read and flagged in another app.
        let uid = mail.titled("INBOX", "Re: that")[0].uid;
        mail.server.flag("INBOX", uid, "\\Seen", true);
        mail.server.flag("INBOX", uid, "\\Flagged", true);
        mail.sync().await;
        let labels = mail.detail(&thread.id).await.messages[1].labels.clone();
        assert!(!labels.iter().any(|label| label == "UNREAD"), "{labels:?}");
        assert!(labels.iter().any(|label| label == "STARRED"), "{labels:?}");

        // Archived in another app, then deleted for good.
        mail.server.relocate("INBOX", uid, "Archive");
        mail.sync().await;
        let labels = mail.detail(&thread.id).await.messages[1].labels.clone();
        assert!(!labels.iter().any(|label| label == "INBOX"), "{labels:?}");
        let uid = mail.titled("Archive", "Re: that")[0].uid;
        mail.server.remove("Archive", uid);
        mail.sync().await;
        assert_eq!(mail.detail(&thread.id).await.messages.len(), 1);
    }
}

#[tokio::test]
async fn done_and_undo_move_a_conversation_between_folders() {
    for extensions in BOTH {
        let mail = Mail::synced(extensions).await;
        let thread = mail.inbox_thread(true).await;
        let messages = of(&thread);
        let undo = mail.apply(&thread.id, Mutation::MarkDone).await;
        mail.assert_in(&messages, "Archive");
        mail.sync().await;
        assert!(!mail.threads(&ListId::Inbox).await.contains(&thread.id));

        mail.store.undo(undo).await.expect("undoes");
        mail.flush().await;
        mail.assert_in(&messages, "INBOX");
        mail.sync().await;
        assert!(mail.threads(&ListId::Inbox).await.contains(&thread.id));
        assert_eq!(of(&mail.detail(&thread.id).await), messages);
    }
}

#[tokio::test]
async fn trash_and_junk_are_folders_and_star_and_unread_are_flags() {
    for extensions in BOTH {
        let mail = Mail::synced(extensions).await;
        let thread = mail.inbox_thread(false).await;
        let messages = of(&thread);
        let flags = || {
            let (_, (_, flags)) = mail.places(&messages).pop_first().expect("one message");
            flags
        };
        mail.apply(&thread.id, Mutation::Star).await;
        assert!(flags().contains("\\Flagged"));
        mail.apply(&thread.id, Mutation::Unstar).await;
        assert!(!flags().contains("\\Flagged"));
        mail.apply(&thread.id, Mutation::MarkRead).await;
        assert!(flags().contains("\\Seen"));
        mail.apply(&thread.id, Mutation::MarkUnread).await;
        assert!(!flags().contains("\\Seen"));

        mail.apply(&thread.id, Mutation::Trash).await;
        mail.assert_in(&messages, TRASH);
        mail.apply(&thread.id, Mutation::Untrash).await;
        mail.assert_in(&messages, "INBOX");
        mail.apply(&thread.id, Mutation::Spam).await;
        mail.assert_in(&messages, "Junk");
        mail.apply(&thread.id, Mutation::NotSpam).await;
        mail.assert_in(&messages, "INBOX");
        mail.sync().await;
        assert!(mail.threads(&ListId::Inbox).await.contains(&thread.id));
    }
}

#[tokio::test]
async fn a_conversation_moves_to_a_folder() {
    let mail = Mail::synced(Extensions::All).await;
    let thread = mail.inbox_thread(false).await;
    // Names travel in modified UTF-7.
    let folder = "Caf&AOk- &- co";
    mail.server.deliver(
        folder,
        &letter("cafe@example.com", "Menu", None, "Soup"),
        &[],
        now(),
    );
    mail.sync().await;
    let labels = mail.store.labels().await.expect("labels");
    let label = labels
        .into_iter()
        .find(|label| label.name == "Caf\u{e9} & co")
        .expect("the folder is a label");
    let to = Mutation::Move {
        from: Some("INBOX".into()),
        to: label.id.clone(),
    };
    mail.apply(&thread.id, to).await;
    mail.assert_in(&of(&thread), folder);
    mail.sync().await;
    assert!(
        mail.threads(&ListId::Label(label.id))
            .await
            .contains(&thread.id)
    );
}

#[tokio::test]
async fn important_and_other_are_kept_on_the_server() {
    let mail = Mail::synced(Extensions::All).await;
    let important = mail.threads(&ListId::Important).await;
    let thread = important.first().expect("some mail is Important").clone();
    let to = Mutation::Move {
        from: Some("SH_IMPORTANT".into()),
        to: "SH_OTHER".into(),
    };
    mail.apply(&thread, to).await;
    mail.sync().await;
    assert!(mail.threads(&ListId::Other).await.contains(&thread));

    // Another Mac, which has only what the server says.
    let dir = TempDir::new();
    let store = open(&mail.server, &dir).await;
    let other = Mail {
        server: ICloudServer::start(&Config::default(), Extensions::All)
            .await
            .expect("starts"),
        dir,
        store,
    };
    other.sync().await;
    assert!(other.threads(&ListId::Other).await.contains(&thread));
}

#[tokio::test]
async fn a_move_whose_answer_was_lost_is_done_once() {
    for (extensions, command) in [(Extensions::All, "MOVE"), (Extensions::None, "COPY")] {
        let mail = Mail::synced(extensions).await;
        let thread = mail.inbox_thread(true).await;
        mail.server.fail(ICloudFault {
            command,
            times: 1,
            failure: Failure::AnswerLost,
        });
        mail.store
            .apply(std::slice::from_ref(&thread.id), Mutation::MarkDone)
            .await
            .expect("applies");
        let first = mail.store.flush().await.expect("flushes");
        assert_eq!(first.completed, 0, "{first:?}");
        // It waits a moment before it tries again.
        let done = async {
            while mail.store.flush().await.expect("flushes").completed == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), done)
            .await
            .expect("is done in the end");
        mail.assert_in(&of(&thread), "Archive");
    }
}

#[tokio::test]
async fn a_search_finds_mail_by_word_and_sender() {
    for extensions in BOTH {
        let mail = Mail::synced(extensions).await;
        mail.server.deliver(
            "Archive",
            &letter(
                "old-1@example.com",
                "Greenhouse",
                None,
                "The zinnias need water.",
            ),
            &["\\Seen"],
            "2019-05-01T12:00:00Z".parse().expect("a time"),
        );
        let expected = BTreeSet::from(["old-1@example.com".to_owned()]);
        assert_eq!(mail.find("zinnias").await, expected, "{extensions:?}");
        assert_eq!(
            mail.find("subject:greenhouse from:ann@example.com").await,
            expected
        );
        assert_eq!(
            mail.find("zinnias from:nobody@example.com").await,
            BTreeSet::new()
        );
    }
}

#[tokio::test]
async fn a_draft_is_replaced_when_it_changes_and_deleted_when_discarded() {
    for extensions in BOTH {
        let mail = Mail::synced(extensions).await;
        let id = "draft00000000000001";
        mail.save(draft(id, "Lunch", "Hi", None)).await;
        let report = mail.store.push_drafts().await.expect("pushes");
        assert_eq!(report.saved, [id], "{report:?}");
        let drafts = mail.titled("Drafts", "Lunch");
        assert_eq!(drafts.len(), 1);
        assert!(drafts[0].flags.contains("\\Draft"));

        mail.save(draft(id, "Lunch tomorrow", "Hi there", None))
            .await;
        mail.store.push_drafts().await.expect("pushes");
        assert!(mail.titled("Drafts", "Lunch").is_empty(), "{extensions:?}");
        assert_eq!(mail.titled("Drafts", "Lunch tomorrow").len(), 1);
        mail.sync().await;
        let stored = mail.store.draft(id).await.expect("reads").expect("stored");
        let thread = mail.detail(&stored.thread.expect("a conversation")).await;
        assert_eq!(thread.messages.len(), 1, "one draft: {thread:?}");

        mail.store.discard_draft(id).await.expect("discards");
        mail.store.push_drafts().await.expect("pushes");
        assert!(mail.titled("Drafts", "Lunch tomorrow").is_empty());
    }
}

#[tokio::test]
async fn a_draft_whose_answer_was_lost_is_saved_once() {
    for extensions in BOTH {
        let mail = Mail::synced(extensions).await;
        let id = "draft00000000000004";
        mail.save(draft(id, "Dinner", "Hi", None)).await;
        mail.server.fail(ICloudFault {
            command: "APPEND",
            times: 1,
            failure: Failure::AnswerLost,
        });
        for _ in 0..3 {
            let _ = mail.store.push_drafts().await;
        }
        assert_eq!(mail.titled("Drafts", "Dinner").len(), 1, "{extensions:?}");
    }
}

#[tokio::test]
async fn a_message_is_sent_once_and_kept_in_sent() {
    for extensions in BOTH {
        let mail = Mail::synced(extensions).await;
        let id = "draft00000000000002";
        mail.save(draft(id, "Plans", ".leading dot", Some("bo@example.com")))
            .await;
        mail.store.push_drafts().await.expect("pushes");
        // It goes out, but the copy in Sent fails, so that's tried again.
        mail.server.fail(ICloudFault {
            command: "APPEND",
            times: 1,
            failure: Failure::HungUp,
        });
        mail.store
            .send_draft(id, Timestamp::now())
            .await
            .expect("sends now");
        let mut sent = Vec::new();
        for _ in 0..3 {
            sent.extend(mail.store.push_drafts().await.expect("pushes").sent);
        }
        assert_eq!(sent.len(), 1, "{extensions:?}: {sent:?}");

        let went = mail.server.sent();
        assert_eq!(went.len(), 1, "sent once");
        assert_eq!(went[0].from, ADDRESS);
        assert_eq!(went[0].to, ["ann@example.com", "bo@example.com"]);
        let text = String::from_utf8_lossy(&went[0].raw).into_owned();
        assert!(!text.to_lowercase().contains("bcc:"), "{text}");
        assert!(text.contains("\r\n.leading dot"), "{text}");

        let copies = mail.titled(SENT, "Plans");
        assert_eq!(copies.len(), 1, "one copy");
        assert!(copies[0].flags.contains("\\Seen"));
        assert!(mail.titled("Drafts", "Plans").is_empty());
        assert!(mail.store.draft(id).await.expect("reads").is_none());
        mail.sync().await;
        assert!(mail.threads(&ListId::Sent).await.contains(&sent[0].thread));
    }
}

#[tokio::test]
async fn a_refused_recipient_fails_the_send() {
    let mail = Mail::synced(Extensions::All).await;
    let id = "draft00000000000003";
    mail.save(draft(id, "Nobody", "Hi", None)).await;
    mail.store.push_drafts().await.expect("pushes");
    mail.server.fail(ICloudFault {
        command: "RCPT",
        times: 1,
        failure: Failure::Refused("550 5.1.1 User unknown"),
    });
    mail.store
        .send_draft(id, Timestamp::now())
        .await
        .expect("sends now");
    let report = mail.store.push_drafts().await.expect("pushes");
    assert!(report.sent.is_empty(), "{report:?}");
    assert!(mail.server.sent().is_empty());
    assert!(mail.titled(SENT, "Nobody").is_empty());
    assert!(mail.store.draft(id).await.expect("reads").is_some(), "kept");
}

#[tokio::test]
async fn an_outage_shows_and_what_was_done_meanwhile_goes_out_after() {
    let mut mail = Mail::synced(Extensions::All).await;
    let thread = mail.inbox_thread(false).await;
    mail.server.disconnect().await;
    mail.store
        .apply(std::slice::from_ref(&thread.id), Mutation::MarkDone)
        .await
        .expect("applies");
    let _ = mail.store.flush().await;
    assert!(mail.store.sync().await.is_err());
    mail.assert_in(&of(&thread), "INBOX");

    mail.server.reconnect().await.expect("comes back");
    mail.sync().await;
    mail.flush().await;
    mail.assert_in(&of(&thread), "Archive");
    let mut connection = mail.store.connection();
    let back = async {
        while !connection.borrow_and_update().is_online() {
            mail.sync().await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), back)
        .await
        .expect("shows as online again");
}

#[tokio::test]
async fn a_revoked_password_signs_the_account_out() {
    let mut mail = Mail::synced(Extensions::All).await;
    mail.server
        .change_password("another-password")
        .await
        .expect("restarts");
    let error = mail.store.sync().await.expect_err("is refused");
    assert!(matches!(error, Error::Unauthorized(_)), "{error:?}");
}

#[tokio::test]
async fn a_store_opened_again_only_asks_for_what_changed() {
    let mail = Mail::synced(Extensions::All).await;
    let inbox = mail.threads(&ListId::Inbox).await;
    let Mail { server, dir, store } = mail;
    drop(store);
    server.take_commands();
    let store = open(&server, &dir).await;
    let mail = Mail { server, dir, store };
    assert_eq!(mail.threads(&ListId::Inbox).await, inbox);
    mail.store.sync().await.expect("syncs");
    mail.server.take_commands();
    mail.store.sync().await.expect("syncs");
    let commands = mail.server.take_commands();
    assert!(
        commands.iter().all(|command| !command.contains("FETCH")),
        "{commands:?}"
    );
}

#[tokio::test]
async fn a_new_folder_takes_a_conversation() {
    let mail = Mail::synced(Extensions::All).await;
    let label = mail
        .store
        .create_label("Reçus 2026")
        .await
        .expect("creates");
    assert_eq!(label.name, "Reçus 2026");
    // IMAP writes names its own way.
    assert!(mail.server.folders().contains(&"Re&AOc-us 2026".to_owned()));
    let thread = mail.inbox_thread(false).await;
    mail.apply(
        &thread.id,
        Mutation::Move {
            to: label.id.clone(),
            from: Some("INBOX".into()),
        },
    )
    .await;
    let places = mail.places(&of(&thread));
    assert!(
        places
            .values()
            .all(|(folder, _)| folder == "Re&AOc-us 2026")
    );
    mail.sync().await;
    assert!(
        mail.threads(&ListId::Label(label.id))
            .await
            .contains(&thread.id)
    );
    // One by that name is there already.
    assert!(mail.store.create_label("Reçus 2026").await.is_err());
}

/// The addresses the account has, primary first.
async fn addresses(store: &Store) -> Vec<String> {
    let aliases = store.aliases().await.expect("reads");
    aliases.into_iter().map(|alias| alias.email).collect()
}

#[tokio::test]
async fn a_domain_of_the_accounts_own_sends_and_receives() {
    let server = ICloudServer::start(&Config::default(), Extensions::All)
        .await
        .expect("mock starts");
    // One that iCloud lists, one that shows only by the mail it got, and one it can't send from.
    server.add_address("maya@lovelace.example", true);
    server.add_address("hello@studio.example", false);
    let delivered = |to: &str, id: &str| {
        let mut raw = format!("Original-recipient: rfc822;{to}\r\n").into_bytes();
        raw.extend(letter(id, "Hello there", None, "Hi"));
        raw
    };
    for (to, id) in [
        ("hello@studio.example", "one@example.com"),
        ("list@elsewhere.example", "two@example.com"),
    ] {
        server.deliver("INBOX", &delivered(to, id), &[], now());
    }
    let dir = TempDir::new();
    let store = open(&server, &dir).await;
    let mail = Mail { server, dir, store };
    mail.sync().await;
    mail.sync().await;
    assert_eq!(
        addresses(&mail.store).await,
        [ADDRESS, "maya@lovelace.example", "hello@studio.example"]
    );

    // Sending as it is sending from it, to iCloud and to whom it's to.
    let id = "draft00000000000009";
    let mut draft = draft(id, "From my domain", "Hi", None);
    let own = "maya@lovelace.example";
    draft.raw = draft.raw.replace(ADDRESS, own);
    draft.record.from = Some(Address {
        name: Some("Maya Okafor".into()),
        email: own.into(),
    });
    draft.record.to = vec![Address {
        name: None,
        email: "hello@studio.example".into(),
    }];
    draft.raw = draft.raw.replace("ann@example.com", "hello@studio.example");
    mail.save(draft).await;
    mail.store.push_drafts().await.expect("pushes");
    mail.store
        .send_draft(id, Timestamp::now())
        .await
        .expect("sends now");
    let sent = mail.store.push_drafts().await.expect("pushes").sent;
    assert_eq!(sent.len(), 1);
    let went = &mail.server.sent()[0];
    assert_eq!(went.from, own);
    assert_eq!(went.to, ["hello@studio.example"]);
    let text = String::from_utf8_lossy(&went.raw).into_owned();
    assert!(text.contains(&format!("<{own}>")), "{text}");

    // What came back is from the account itself.
    mail.sync().await;
    assert_eq!(mail.titled("INBOX", "From my domain").len(), 1);
    let detail = mail.detail(&sent[0].thread).await;
    assert!(
        detail
            .messages
            .iter()
            .any(|message| message.labels.iter().any(|label| label == "INBOX"))
    );
}

#[tokio::test]
async fn each_address_goes_by_the_name_it_last_sent_with() {
    let mail = Mail::start(Extensions::All).await;
    for (email, listed) in [("maya@lovelace.example", true), ("hi@studio.example", true)] {
        mail.server.add_address(email, listed);
    }
    let later = |minutes| now() + jiff::Span::new().minutes(minutes);
    // The newest of all has no name.
    for (from, at) in [
        ("Maya of Lovelace <maya@lovelace.example>", 1),
        ("Maya O <maya@brightmoor.co>", 2),
        ("maya@brightmoor.co", 3),
    ] {
        let raw = format!(
            "From: {from}\r\nTo: ann@example.com\r\nSubject: Hi\r\nMessage-ID: <{at}@x.example>\r\n\r\nHi\r\n"
        );
        mail.server
            .deliver("Sent Messages", raw.as_bytes(), &["\\Seen"], later(at));
    }
    mail.sync().await;
    let names: Vec<_> = mail.store.aliases().await.expect("reads");
    let names: Vec<_> = names
        .iter()
        .map(|alias| (alias.email.as_str(), alias.name.as_deref()))
        .collect();
    assert_eq!(
        names,
        [
            (ADDRESS, Some("Maya O")),
            ("maya@lovelace.example", Some("Maya of Lovelace")),
            ("hi@studio.example", Some("Maya O")),
        ]
    );
}

#[tokio::test]
async fn an_address_icloud_will_not_send_from_is_no_alias() {
    let mail = Mail::synced(Extensions::All).await;
    assert_eq!(addresses(&mail.store).await, [ADDRESS]);
    // One added since is there after the account is read again.
    mail.server.add_address("maya@lovelace.example", true);
    let store = open(&mail.server, &TempDir::new()).await;
    store.sync().await.expect("syncs");
    assert_eq!(addresses(&store).await, [ADDRESS, "maya@lovelace.example"]);
}

#[tokio::test]
async fn contacts_come_from_icloud_and_only_changes_are_read_again() {
    let mail = Mail::start(Extensions::All).await;
    let (contacts, complete) = mail.store.sync_contacts().await.expect("syncs");
    assert!(complete);
    let known = mail.server.files("card").len();
    assert!(known > 3 && contacts.saved.contacts.len() >= known);

    mail.server.take_commands();
    let photo = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let card = format!(
        "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Lee;Ann;;;\r\nFN:Ann Lee\r\nORG:Lee & Co;Sales\r\n\
         TITLE:Owner\r\nitem1.EMAIL;type=INTERNET;type=pref:ann@lee.example\r\n\
         EMAIL;type=HOME:ann@home.example\r\nPHOTO;ENCODING=b;TYPE=PNG:{photo}\r\nEND:VCARD\r\n"
    );
    mail.server.put_file("card", "ann.vcf", &card);
    let (contacts, _) = mail.store.sync_contacts().await.expect("syncs");
    let found: Vec<_> = contacts
        .saved
        .contacts
        .iter()
        .filter(|contact| contact.name.as_deref() == Some("Ann Lee"))
        .collect();
    let emails: Vec<&str> = found.iter().map(|found| found.email.as_str()).collect();
    assert_eq!(emails, ["ann@lee.example", "ann@home.example"]);
    assert_eq!(found[0].company.as_deref(), Some("Lee & Co"));
    assert_eq!(found[0].title.as_deref(), Some("Owner"));
    let locator = found[0].photo.clone().expect("a photo");
    let bytes = mail.store.contact_photo(&locator).await.expect("reads");
    assert!(bytes.is_some_and(|bytes| bytes.starts_with(b"\x89PNG")));

    mail.server.delete_file("card", "ann.vcf");
    let (contacts, _) = mail.store.sync_contacts().await.expect("syncs");
    assert!(
        contacts
            .saved
            .contacts
            .iter()
            .all(|contact| contact.name.as_deref() != Some("Ann Lee"))
    );
    assert_eq!(
        mail.store.contact_photo(&locator).await.expect("reads"),
        None
    );
}
