//! Identifiers: the provider's thread ids, Exo's label keys and Exo's list ids.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A thread id, as the provider spells it (Gmail's thread id).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ThreadId(String);

impl ThreadId {
    /// Wraps a thread id.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The id as the provider spells it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ThreadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for ThreadId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl From<&str> for ThreadId {
    fn from(id: &str) -> Self {
        Self(id.to_owned())
    }
}

/// A thread list, as threads are routed into them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ListId {
    /// The Inbox, which is [`Important`](Self::Important) and [`Other`](Self::Other) together.
    Inbox,
    /// Inbox threads with an important message (`SH_IMPORTANT`).
    Important,
    /// Every other inbox thread (`SH_OTHER`).
    Other,
    /// Threads not in the inbox (`SH_ARCHIVED`).
    Done,
    /// `STARRED`.
    Starred,
    /// `SENT`.
    Sent,
    /// Threads with a Gmail draft (`DRAFT`).
    Drafts,
    /// `SPAM`.
    Spam,
    /// `TRASH`.
    Trash,
    /// Muted threads (`SH_MUTED`).
    Muted,
    /// Threads with a scheduled send (`SH_SCHEDULED`), soonest first. Exo keeps every one, so
    /// the list is never short of Gmail's.
    Scheduled,
    /// Threads with a reminder set (`SH_SNOOZED`), the soonest first.
    Reminders,
    /// Every thread (`SH_ALL`).
    All,
    /// Any other label by key, usually a user label (Gmail's `Label_12`).
    Label(String),
    /// A split inbox, by its id (`SH_SPLIT_INBOX_…`, [`SplitInbox::id`](crate::SplitInbox::id)).
    Split(String),
}

pub mod labels {
    //! Exo's label keys: the roles a message has (spelled as Gmail spells its system labels, so
    //! Gmail's ids are Exo's keys as they are) and Exo's virtual list ids. Every other key is the
    //! provider's own, for one of the account's labels.

    pub const INBOX: &str = "INBOX";
    pub const UNREAD: &str = "UNREAD";
    pub const STARRED: &str = "STARRED";
    pub const SENT: &str = "SENT";
    pub const DRAFT: &str = "DRAFT";
    pub const SPAM: &str = "SPAM";
    pub const TRASH: &str = "TRASH";
    pub const CHAT: &str = "CHAT";
    pub const CATEGORY_PERSONAL: &str = "CATEGORY_PERSONAL";
    pub const CATEGORY_SOCIAL: &str = "CATEGORY_SOCIAL";
    pub const CATEGORY_FORUMS: &str = "CATEGORY_FORUMS";
    pub const CATEGORY_PROMOTIONS: &str = "CATEGORY_PROMOTIONS";
    pub const CATEGORY_UPDATES: &str = "CATEGORY_UPDATES";

    pub const SH_IMPORTANT: &str = "SH_IMPORTANT";
    pub const SH_OTHER: &str = "SH_OTHER";
    pub const SH_ARCHIVED: &str = "SH_ARCHIVED";
    pub const SH_MUTED: &str = "SH_MUTED";
    pub const SH_SCHEDULED: &str = "SH_SCHEDULED";
    pub const SH_SNOOZED: &str = "SH_SNOOZED";
    pub const SH_ALL: &str = "SH_ALL";
    pub const SH_NO_REPLY: &str = "SH_NO_REPLY";
    pub const SH_SNIPPETS: &str = "SH_SNIPPETS";
    pub const SH_KNOWLEDGE_BASE: &str = "SH_KNOWLEDGE_BASE";
    pub const SH_SIGNATURES: &str = "SH_SIGNATURES";

    /// The names of Exo's hidden labels in Gmail, its markers: their parent, and those under
    /// it. The markers' keys are the ids Gmail gives them.
    pub const EXO_PARENT: &str = "[Exo]";
    pub const EXO_MUTED: &str = "[Exo]/Muted";
    /// A reminder is set.
    pub const EXO_SNOOZED: &str = "[Exo]/Is Snoozed";
    /// A reminder brought the thread back and it hasn't been read since.
    pub const EXO_REMINDER_UNREAD: &str = "[Exo]/ru";
}

/// A list filter. One at a time, a filter narrows the list on screen to the threads in another
/// list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Filter {
    /// `UNREAD`.
    Unread,
    /// `STARRED`.
    Starred,
    /// Important (`SH_IMPORTANT`).
    Important,
    /// Threads awaiting a reply, whose last message is the user's (`SH_NO_REPLY`).
    NoReply,
}

impl Filter {
    /// The list a thread must be in to pass.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Unread => labels::UNREAD,
            Self::Starred => labels::STARRED,
            Self::Important => labels::SH_IMPORTANT,
            Self::NoReply => labels::SH_NO_REPLY,
        }
    }
}

impl ListId {
    /// The id this list is stored under, in `list_ids` and `lists`.
    pub(crate) fn key(&self) -> &str {
        use labels::*;
        match self {
            Self::Inbox => INBOX,
            Self::Important => SH_IMPORTANT,
            Self::Other => SH_OTHER,
            Self::Done => SH_ARCHIVED,
            Self::Starred => STARRED,
            Self::Sent => SENT,
            Self::Drafts => DRAFT,
            Self::Spam => SPAM,
            Self::Trash => TRASH,
            Self::Muted => SH_MUTED,
            Self::Scheduled => SH_SCHEDULED,
            Self::Reminders => SH_SNOOZED,
            Self::All => SH_ALL,
            Self::Label(id) | Self::Split(id) => id,
        }
    }

    /// Whether everything in the list is Exo's own, so that it's all stored and there's nothing to
    /// wait for from the provider: scheduled sends and reminders.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Scheduled | Self::Reminders)
    }

    /// The membership rows a listing reads. The Inbox is Important plus Other. Reading the
    /// `INBOX` rows instead would include threads that a split takes out of Important and Other.
    pub(crate) fn members(&self) -> Vec<&str> {
        match self {
            Self::Inbox => vec![labels::SH_IMPORTANT, labels::SH_OTHER],
            other => vec![other.key()],
        }
    }
}
