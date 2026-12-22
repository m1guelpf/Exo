//! The mailbox's folders, and the label keys a message has from its folder and flags.
//!
//! A message is in one folder, which is one of its labels: a role (`INBOX`, `TRASH`, …) or a
//! folder of the user's own, whose key is a hash of its name. Its flags are others: no `\Seen` is
//! `UNREAD`, and `\Flagged` is `STARRED`. Apple sorts nothing into Important and Other for other
//! apps, so mail is Important unless it says it was sent to a list or by a machine. What the user
//! moves to one or the other is marked with a keyword, as Exo's reminders are, which the server
//! keeps like any flag ([`Mark`]).

use gmail::mime::fnv1a;

use super::index::Indexed;
use crate::ids::labels::{
    CATEGORY_PERSONAL, DRAFT, EXO_REMINDER_UNREAD, EXO_SNOOZED, INBOX, SENT, SPAM, STARRED, TRASH,
    UNREAD,
};
use crate::model::{Label, LabelKind};
use crate::provider::{Labels, Markers};

/// What a folder is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Role {
    Inbox,
    Sent,
    Drafts,
    Deleted,
    Junk,
    Archive,
}

impl Role {
    const ALL: [Self; 6] = [
        Self::Inbox,
        Self::Sent,
        Self::Drafts,
        Self::Deleted,
        Self::Junk,
        Self::Archive,
    ];

    /// The attribute a server marks the folder with (RFC 6154).
    fn attribute(self) -> &'static str {
        match self {
            Self::Inbox => "\\Inbox",
            Self::Sent => "\\Sent",
            Self::Drafts => "\\Drafts",
            Self::Deleted => "\\Trash",
            Self::Junk => "\\Junk",
            Self::Archive => "\\Archive",
        }
    }

    /// What Apple calls the folder.
    pub fn name(self) -> &'static str {
        match self {
            Self::Inbox => "INBOX",
            Self::Sent => "Sent Messages",
            Self::Drafts => "Drafts",
            Self::Deleted => "Deleted Messages",
            Self::Junk => "Junk",
            Self::Archive => "Archive",
        }
    }

    /// The label of a message in the folder. What's archived has none.
    fn label(self) -> Option<&'static str> {
        match self {
            Self::Inbox => Some(INBOX),
            Self::Sent => Some(SENT),
            Self::Drafts => Some(DRAFT),
            Self::Deleted => Some(TRASH),
            Self::Junk => Some(SPAM),
            Self::Archive => None,
        }
    }
}

/// Something Exo keeps on a message as a keyword.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mark {
    /// A reminder is set.
    Snoozed,
    /// A reminder brought it back, and it hasn't been read since.
    ReminderUnread,
    /// The user moved it to Important.
    Important,
    /// The user moved it to Other.
    Other,
}

impl Mark {
    /// The keyword.
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Snoozed => "$ExoSnoozed",
            Self::ReminderUnread => "$ExoReminderUnread",
            Self::Important => "$ExoImportant",
            Self::Other => "$ExoOther",
        }
    }
}

/// A folder Exo reads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Folder {
    /// Its name as the server spells it.
    name: String,
    /// Its name as people read it, with `/` between levels.
    title: String,
    role: Option<Role>,
}

/// The folders Exo reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Folders(Vec<Folder>);

impl Folders {
    /// The folders of `listed` that hold mail.
    pub fn new(listed: &[icloud::Folder]) -> Self {
        let mut folders: Vec<(&icloud::Folder, Folder)> = listed
            .iter()
            .filter(|folder| {
                !["\\Noselect", "\\NonExistent", "\\All", "\\Flagged"]
                    .iter()
                    .any(|attribute| folder.has(attribute))
                    // Where old versions of Notes kept its notes, as messages.
                    && folder.name != "Notes"
            })
            .map(|folder| {
                let title = match folder.delimiter {
                    Some(delimiter) if delimiter != '/' => folder.title.replace(delimiter, "/"),
                    _ => folder.title.clone(),
                };
                let name = folder.name.clone();
                (
                    folder,
                    Folder {
                        name,
                        title,
                        role: None,
                    },
                )
            })
            .collect();
        for role in Role::ALL {
            let named = |folder: &Folder| folder.name.eq_ignore_ascii_case(role.name());
            let found = folders
                .iter()
                .position(|(listed, folder)| folder.role.is_none() && listed.has(role.attribute()))
                .or_else(|| {
                    folders
                        .iter()
                        .position(|(_, folder)| folder.role.is_none() && named(folder))
                });
            if let Some(at) = found {
                folders[at].1.role = Some(role);
            }
        }
        let mut folders: Vec<Folder> = folders.into_iter().map(|(_, folder)| folder).collect();
        // The Inbox is read first, and the user's own folders last.
        folders.sort_by_key(|folder| {
            let place = Role::ALL
                .iter()
                .position(|role| folder.role == Some(*role))
                .unwrap_or(Role::ALL.len());
            (place, folder.name.clone())
        });
        Self(folders)
    }

    /// Every folder's name, the Inbox first.
    pub fn names(&self) -> Vec<String> {
        self.0.iter().map(|folder| folder.name.clone()).collect()
    }

    /// Whether Exo reads folder `name`.
    pub fn is_read(&self, name: &str) -> bool {
        self.0.iter().any(|folder| folder.name == name)
    }

    /// The folder for `role`, by name. `None` when the mailbox has none.
    pub fn folder(&self, role: Role) -> Option<&str> {
        self.0
            .iter()
            .find(|folder| folder.role == Some(role))
            .map(|folder| folder.name.as_str())
    }

    /// What folder `name` is for.
    pub fn role(&self, name: &str) -> Option<Role> {
        self.0.iter().find(|folder| folder.name == name)?.role
    }

    /// The user's folder whose key is `key`, by name.
    pub fn user_folder(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|folder| folder.role.is_none() && folder_key(&folder.name) == key)
            .map(|folder| folder.name.as_str())
    }

    /// The label of the user's folder `name`.
    pub fn user_label(&self, name: &str) -> Option<Label> {
        self.0
            .iter()
            .find(|folder| folder.role.is_none() && folder.name == name)
            .map(|folder| Label {
                id: folder_key(&folder.name),
                name: folder.title.clone(),
                kind: LabelKind::User,
                text_color: None,
                background_color: None,
                hidden: false,
            })
    }

    /// The names of the folders but those for `roles`.
    pub fn without(&self, roles: &[Role]) -> Vec<String> {
        self.0
            .iter()
            .filter(|folder| folder.role.is_none_or(|role| !roles.contains(&role)))
            .map(|folder| folder.name.clone())
            .collect()
    }

    /// The label keys of `message`.
    pub fn labels(&self, message: &Indexed) -> Vec<String> {
        let role = self.role(&message.folder);
        let mut labels: Vec<String> = Vec::new();
        match role {
            Some(role) => labels.extend(role.label().map(str::to_owned)),
            None => labels.push(folder_key(&message.folder)),
        }
        let is_draft = role == Some(Role::Drafts);
        // What the user wrote was never unread, whichever app forgot to say so.
        if !message.has("\\Seen") && !is_draft && role != Some(Role::Sent) {
            labels.push(UNREAD.to_owned());
        }
        if message.has("\\Flagged") {
            labels.push(STARRED.to_owned());
        }
        let mark = |mark: Mark| message.has(mark.keyword());
        if mark(Mark::Important) || (!mark(Mark::Other) && !message.bulk) {
            labels.push(CATEGORY_PERSONAL.to_owned());
        }
        if mark(Mark::Snoozed) {
            labels.push(EXO_SNOOZED.to_owned());
        }
        if mark(Mark::ReminderUnread) {
            labels.push(EXO_REMINDER_UNREAD.to_owned());
        }
        labels
    }

    /// The account's labels: the roles, the user's folders, and Exo's markers.
    pub fn label_list(&self) -> Labels {
        let label = |id: &str, name: &str, kind: LabelKind, hidden: bool| Label {
            id: id.to_owned(),
            name: name.to_owned(),
            kind,
            text_color: None,
            background_color: None,
            hidden,
        };
        let mut labels: Vec<Label> = [
            INBOX,
            SENT,
            DRAFT,
            SPAM,
            TRASH,
            UNREAD,
            STARRED,
            CATEGORY_PERSONAL,
        ]
        .into_iter()
        .map(|id| label(id, id, LabelKind::System, false))
        .collect();
        labels.extend(
            self.0
                .iter()
                .filter_map(|folder| self.user_label(&folder.name)),
        );
        labels.extend(
            [EXO_SNOOZED, EXO_REMINDER_UNREAD].map(|id| label(id, id, LabelKind::User, true)),
        );
        Labels {
            labels,
            markers: Markers {
                // Mail has no mute to sync with.
                muted: None,
                snoozed: Some(EXO_SNOOZED.to_owned()),
                reminder_unread: Some(EXO_REMINDER_UNREAD.to_owned()),
            },
        }
    }
}

/// The label key of the user's folder `name`.
fn folder_key(name: &str) -> String {
    format!("Folder_{:016x}", fnv1a(name.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(name: &str, attributes: &[&str]) -> icloud::Folder {
        icloud::Folder {
            name: name.into(),
            title: name.into(),
            delimiter: Some('/'),
            attributes: attributes.iter().map(|text| (*text).to_owned()).collect(),
        }
    }

    fn message(folder: &str, flags: &[&str], bulk: bool) -> Indexed {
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
            bulk,
            version: 1,
        }
    }

    /// The folders of an iCloud account that has one of its own.
    fn apple() -> Folders {
        Folders::new(&[
            listed("Work/Billing", &[]),
            listed("INBOX", &["\\Noinferiors"]),
            listed("Archive", &["\\Archive"]),
            listed("Deleted Messages", &["\\Trash"]),
            listed("Drafts", &["\\Drafts"]),
            listed("Junk", &["\\Junk"]),
            listed("Notes", &[]),
            listed("Sent Messages", &["\\Sent"]),
            listed("Work", &["\\Noselect"]),
        ])
    }

    #[test]
    fn roles_come_from_attributes_and_else_from_apples_names() {
        let marked = apple();
        assert_eq!(marked.folder(Role::Deleted), Some("Deleted Messages"));
        let bare = Folders::new(&[
            listed("Inbox", &[]),
            listed("Sent Messages", &[]),
            listed("Deleted Messages", &[]),
        ]);
        assert_eq!(bare.folder(Role::Inbox), Some("Inbox"));
        assert_eq!(bare.folder(Role::Sent), Some("Sent Messages"));
        assert_eq!(bare.folder(Role::Archive), None);
        // The attribute wins over a folder that only has the name.
        let both = Folders::new(&[listed("Junk", &[]), listed("Spam", &["\\Junk"])]);
        assert_eq!(both.folder(Role::Junk), Some("Spam"));
    }

    #[test]
    fn the_inbox_is_first_and_notes_arent_mail() {
        let folders = apple();
        assert_eq!(folders.names()[0], "INBOX");
        assert_eq!(folders.names().last().unwrap(), "Work/Billing");
        assert!(!folders.is_read("Notes") && !folders.is_read("Work"));
    }

    #[test]
    fn labels_come_from_the_folder_and_the_flags() {
        let folders = apple();
        let labels = |folder, flags: &[&str], bulk| folders.labels(&message(folder, flags, bulk));
        assert_eq!(
            labels("INBOX", &[], false),
            [INBOX, UNREAD, CATEGORY_PERSONAL]
        );
        assert_eq!(
            labels("INBOX", &["\\Seen", "\\Flagged"], true),
            [INBOX, STARRED]
        );
        assert_eq!(labels("Archive", &["\\Seen"], true), [""; 0]);
        assert_eq!(labels("Drafts", &[], true), [DRAFT]);
        let work = labels("Work/Billing", &["\\Seen"], true);
        assert_eq!(folders.user_folder(&work[0]), Some("Work/Billing"));
        assert_eq!(folders.user_folder(INBOX), None);
    }

    #[test]
    fn a_move_to_important_or_other_wins_over_the_headers() {
        let folders = apple();
        let important = |flags: &[&str], bulk| {
            folders
                .labels(&message("INBOX", flags, bulk))
                .contains(&CATEGORY_PERSONAL.to_owned())
        };
        assert!(important(&["$exoimportant"], true), "in any case");
        assert!(!important(&["$ExoOther"], false));
    }

    #[test]
    fn the_users_folders_are_labels() {
        let labels = apple().label_list().labels;
        let own: Vec<&str> = labels
            .iter()
            .filter(|label| label.kind == LabelKind::User && !label.hidden)
            .map(|label| label.name.as_str())
            .collect();
        assert_eq!(own, ["Work/Billing"]);
    }
}
