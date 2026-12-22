//! The folders and what's in them.

use std::collections::BTreeSet;

use gmail::{Label, LabelType};
use jiff::Timestamp;
use mail_parser::MessageParser;

use crate::mail::StoredMessage;

/// Apple's folders, with the attributes that say what they're for (RFC 6154).
const FOLDERS: [(&str, &str); 6] = [
    ("INBOX", ""),
    ("Sent Messages", "\\Sent"),
    ("Drafts", "\\Drafts"),
    ("Deleted Messages", "\\Trash"),
    ("Junk", "\\Junk"),
    ("Archive", "\\Archive"),
];

/// A message as a test sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// Its number in the folder.
    pub uid: u32,
    /// Its flags and keywords.
    pub flags: BTreeSet<String>,
    /// Its bytes.
    pub raw: Vec<u8>,
    /// Its `Message-ID`, without angle brackets.
    pub message_id: String,
    /// Its subject, decoded.
    pub subject: String,
}

/// A message the outgoing server took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    /// Who it's from, in the envelope.
    pub from: String,
    /// Who it's to, in the envelope.
    pub to: Vec<String>,
    /// Its bytes.
    pub raw: Vec<u8>,
}

/// A message in a folder.
#[derive(Debug, Clone)]
pub(super) struct Message {
    pub uid: u32,
    pub flags: BTreeSet<String>,
    pub date: Timestamp,
    pub raw: Vec<u8>,
    /// When it last changed (RFC 7162).
    pub modseq: u64,
}

/// A folder.
#[derive(Debug, Clone)]
pub(super) struct Folder {
    pub name: String,
    pub attribute: &'static str,
    pub uid_validity: u32,
    pub uid_next: u32,
    pub modseq: u64,
    /// By UID, lowest first.
    pub messages: Vec<Message>,
}

/// Every folder.
#[derive(Debug)]
pub(super) struct Mailbox {
    folders: Vec<Folder>,
    modseq: u64,
}

impl Mailbox {
    /// Apple's folders, empty.
    pub fn new() -> Self {
        let mut mailbox = Self {
            folders: Vec::new(),
            modseq: 1,
        };
        for (name, attribute) in FOLDERS {
            mailbox.create(name);
            if let Some(folder) = mailbox.folder_mut(name) {
                folder.attribute = attribute;
            }
        }
        mailbox
    }

    pub fn names(&self) -> Vec<String> {
        self.folders
            .iter()
            .map(|folder| folder.name.clone())
            .collect()
    }

    pub fn folders(&self) -> &[Folder] {
        &self.folders
    }

    /// Folder `name`. `INBOX` is the only one whose case doesn't matter.
    pub fn folder(&self, name: &str) -> Option<&Folder> {
        let inbox = name.eq_ignore_ascii_case("INBOX");
        self.folders
            .iter()
            .find(|folder| folder.name == name || (inbox && folder.name == "INBOX"))
    }

    fn folder_mut(&mut self, name: &str) -> Option<&mut Folder> {
        let index = self
            .folders
            .iter()
            .position(|folder| folder.name.eq_ignore_ascii_case(name))?;
        self.folders.get_mut(index)
    }

    /// Makes folder `name`. Whether there was none.
    pub fn create(&mut self, name: &str) -> bool {
        if self.folder(name).is_some() {
            return false;
        }
        self.folders.push(Folder {
            name: name.to_owned(),
            attribute: "",
            uid_validity: 1_700_000_000 + self.folders.len() as u32,
            uid_next: 1,
            modseq: self.modseq,
            messages: Vec::new(),
        });
        true
    }

    /// Adds a message to folder `name`, and says its UID, or 0 when there's no such folder.
    pub fn add(
        &mut self,
        name: &str,
        raw: Vec<u8>,
        flags: BTreeSet<String>,
        date: Timestamp,
    ) -> u32 {
        self.modseq += 1;
        let modseq = self.modseq;
        let Some(folder) = self.folder_mut(name) else {
            return 0;
        };
        let uid = folder.uid_next;
        folder.uid_next += 1;
        folder.modseq = modseq;
        folder.messages.push(Message {
            uid,
            flags,
            date,
            raw,
            modseq,
        });
        uid
    }

    /// Adds or removes flags.
    pub fn flag(&mut self, name: &str, uids: &[u32], flags: &[String], add: bool) {
        self.modseq += 1;
        let modseq = self.modseq;
        let Some(folder) = self.folder_mut(name) else {
            return;
        };
        for message in &mut folder.messages {
            if !uids.contains(&message.uid) {
                continue;
            }
            for flag in flags {
                if add {
                    message.flags.insert(flag.clone());
                } else {
                    message.flags.remove(flag);
                }
            }
            message.modseq = modseq;
            folder.modseq = modseq;
        }
    }

    /// Copies messages, and says which UID became which.
    pub fn copy(&mut self, name: &str, uids: &[u32], to: &str) -> Vec<(u32, u32)> {
        let copied: Vec<Message> = self
            .folder(name)
            .into_iter()
            .flat_map(|folder| &folder.messages)
            .filter(|message| uids.contains(&message.uid))
            .cloned()
            .collect();
        copied
            .into_iter()
            .map(|message| {
                let uid = self.add(to, message.raw, message.flags, message.date);
                (message.uid, uid)
            })
            .collect()
    }

    /// Removes messages for good.
    pub fn remove(&mut self, name: &str, uids: &[u32]) {
        self.modseq += 1;
        let modseq = self.modseq;
        if let Some(folder) = self.folder_mut(name) {
            folder
                .messages
                .retain(|message| !uids.contains(&message.uid));
            folder.modseq = modseq;
        }
    }

    /// Folder `name`'s messages, for a test.
    pub fn held(&self, name: &str) -> Vec<Held> {
        self.folder(name)
            .into_iter()
            .flat_map(|folder| &folder.messages)
            .map(|message| {
                let parsed = MessageParser::default().parse_headers(&message.raw);
                let parsed = parsed.as_ref();
                Held {
                    uid: message.uid,
                    flags: message.flags.clone(),
                    raw: message.raw.clone(),
                    message_id: parsed
                        .and_then(|parsed| parsed.message_id())
                        .unwrap_or_default()
                        .to_owned(),
                    subject: parsed
                        .and_then(|parsed| parsed.subject())
                        .unwrap_or_default()
                        .to_owned(),
                }
            })
            .collect()
    }
}

/// The folder a Gmail message goes to, and its flags there.
pub(super) fn folder_of(message: &StoredMessage, labels: &[Label]) -> (String, BTreeSet<String>) {
    let has = |id: &str| message.labels.contains(id);
    let system = [
        ("TRASH", "Deleted Messages"),
        ("SPAM", "Junk"),
        ("DRAFT", "Drafts"),
        ("INBOX", "INBOX"),
        ("SENT", "Sent Messages"),
    ];
    let folder = system
        .iter()
        .find(|(label, _)| has(label))
        .map(|(_, folder)| (*folder).to_owned())
        .or_else(|| {
            labels
                .iter()
                .find(|label| {
                    label.kind == Some(LabelType::User) && label.id.as_deref().is_some_and(has)
                })
                .and_then(|label| label.name.clone())
        })
        .unwrap_or_else(|| "Archive".to_owned());
    let flags = [
        ("\\Seen", !has("UNREAD")),
        ("\\Flagged", has("STARRED")),
        ("\\Draft", has("DRAFT")),
    ];
    let flags = flags
        .into_iter()
        .filter(|(_, set)| *set)
        .map(|(flag, _)| flag.to_owned())
        .collect();
    (folder, flags)
}
