//! The triage pickers and the label flows around them: Move (`V`), Label (`L`), taking threads
//! out of the list on screen (`Y`, `[`, `]`), removing every label (`⇧Y`), and creating a label
//! from either picker after a confirmation. Choices are remembered in `labels_last_used`, which
//! both pickers list first.

use exo_auth::Provider;
use std::cmp::Ordering;

use exo_commands::{Command, Commands, Hint, Region, SubPalette, Toast, ToastKind, command_score};
use exo_store::{Label, ListId, Mutation};
use exo_ui::{AlertClick, AlertRun};
use jiff::Timestamp;

use crate::{
    Mail,
    account::Event,
    commands,
    mailbox::{ThreadSummary, compare_label_names},
    senders::SenderJob,
    triage_copy::{label_name, list_label, move_toast, removable_label},
};

/// Names the Move and Label pickers never offer to create.
const RESERVED: [&str; 16] = [
    "chat",
    "chatter",
    "chats",
    "done",
    "draft",
    "drafts",
    "important",
    "inbox",
    "other",
    "reminders",
    "sent",
    "snoozed",
    "star",
    "starred",
    "todo",
    "unread",
];
/// Move's built-in destinations after the recently used ones, last first: Spam, Trash, Done,
/// Important, Other.
const MOVE_ORDER: [&str; 5] = ["SH_OTHER", "SH_IMPORTANT", "SH_ARCHIVED", "TRASH", "SPAM"];
/// Google Calendar's settings, where invitations from anyone can be let in.
const CALENDAR_SETTINGS: &str = "https://calendar.google.com/calendar/u/0/r/settings";
/// `RSVP faster next time`'s text: the settings' place links to them, and their names are bold.
const RSVP_FASTER: &[AlertRun<'static>] = &[
    AlertRun::Text(
        "To RSVP faster next time, please update your Google Calendar settings.\n\nUnder ",
    ),
    AlertRun::Link("Event Settings"),
    AlertRun::Text(", change "),
    AlertRun::Strong("Add invitations to my calendar"),
    AlertRun::Text(" to "),
    AlertRun::Strong("From everyone"),
    AlertRun::Text("."),
];
/// The text of the alert for an answer from an unknown sender's invite: Google Calendar links to
/// where the sender is marked as known.
const UNKNOWN_SENDER: &[AlertRun<'static>] = &[
    AlertRun::Text(
        "Your RSVP cannot be saved because Google thinks you might not know the sender. Go to ",
    ),
    AlertRun::Link("Google Calendar"),
    AlertRun::Text(" to mark them as safe, then retry RSVPing."),
];

/// What a picker or its keys asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Open the Move picker (`V`).
    OpenMove,
    /// Open the Label picker (`L`).
    OpenLabel,
    /// Move the actionable threads to this destination.
    Move(String),
    /// Open `Move to Other` (true) or `Move to Important` (`MoveToImportantOrOther`).
    OpenImportantOrOther(bool),
    /// `Move conversation to Other` (true) or `… to Important`.
    MoveConversation(bool),
    /// Add this label to the actionable threads.
    AddLabel(String),
    /// Remove this label from the actionable threads.
    RemoveLabel(String),
    /// `Create label “{name}”`: ask, then create it and move these threads to it or label them.
    Create {
        /// The label's name.
        name: String,
        /// The threads the picker was opened for.
        threads: Vec<String>,
        /// Move them there (from this list) rather than label them.
        moving: Option<Option<String>>,
    },
    /// `Y` (0), `[` (1, then the next conversation) and `]` (-1, the previous): take the
    /// threads out of the list on screen.
    RemoveFromList(isize),
    /// `⇧Y`: remove every label and mark done.
    RemoveAll,
    /// `!`: the Mark Spam picker for one conversation with a sender to block, else report spam.
    MarkSpam,
    /// Block everything from this address or domain, after asking. `spam` when asked from the
    /// Mark Spam picker.
    Block {
        /// The address or domain.
        from: String,
        /// A domain, not an address.
        domain: bool,
        /// From the Mark Spam picker.
        spam: bool,
    },
    /// Move everything from this address or domain to Other (or Important), after asking
    /// (`MoveToImportantOrOther`'s "all" rows).
    MoveSender {
        /// The address or domain.
        from: String,
        /// A domain, not an address.
        domain: bool,
        /// Other rather than Important.
        other: bool,
    },
    /// An alert's action, by index.
    Alert(usize),
    /// ← / → / Tab in an alert.
    AlertSelect(isize),
}

/// The pickers' state between frames.
#[derive(Default)]
pub struct Pickers {
    alert: Option<Alert>,
    /// The label being created, and what happens once it exists.
    creating: Option<Creation>,
    /// The last block's undo token and what it blocked, which its undo unblocks.
    blocked: Option<(crate::account::UndoToken, String)>,
    /// Whether the account is Outlook/Microsoft (determines alert copy).
    provider: Provider,
}

/// An alert the pickers show: a confirmation, or the offline alert.
struct Alert {
    title: String,
    text: String,
    /// Right to left. The first is selected to start with and is what Enter does.
    actions: Vec<&'static str>,
    selected: usize,
    /// Keycaps continuing the text's last line, and the text after them.
    keys: Option<Keys>,
    /// What the first action does. Any other only closes the alert.
    then: Option<Then>,
}

/// Keycaps in an alert's text, after its last line.
#[derive(Clone, Debug)]
pub(crate) struct Keys {
    /// Their labels.
    pub caps: &'static [&'static str],
    /// The text after them.
    pub after: &'static str,
}

/// What an alert's first action does.
#[derive(Clone, Debug)]
enum Then {
    CreateLabel(Creation),
    Block {
        from: String,
        thread: String,
        spam: bool,
    },
    MoveSender {
        from: String,
        other: bool,
        thread: String,
    },
    Bulk(Box<crate::bulk::Plan>),
    /// Unsubscribe.
    Unsubscribe(Box<crate::unsubscribe::Plan>),
    /// Undo (or cancel) the bulk action with this token.
    Undo(crate::account::UndoToken),
    /// Sign this account out, though it has changes Gmail doesn't have yet.
    SignOut(String),
    /// Calendar refused an answer to an invite in conversation `thread`. The first action is
    /// `Open in Gmail`, and the second `See Message`.
    RsvpFailed(String),
    /// An invitation from a sender Calendar doesn't know, in conversation `thread`, was answered
    /// with its own link. The first action opens Calendar's settings, and the second is
    /// `See Message`.
    RsvpFasterNextTime(String),
    /// Calendar refused an answer to an invite in conversation `thread` from a sender it doesn't
    /// know. The first action opens `url`, which marks them as known, and the second is
    /// `See Message`.
    MarkSenderKnown {
        url: String,
        thread: String,
    },
    /// Update split `id` (named `name`) to definition `query`. The second action (and Escape)
    /// names the new split again.
    UpdateSplit {
        id: String,
        name: String,
        query: String,
    },
    /// Open Split Inbox Settings.
    OpenSplitSettings,
}

#[derive(Clone, Debug)]
struct Creation {
    name: String,
    threads: Vec<String>,
    moving: Option<Option<String>>,
}

impl Pickers {
    /// Picker state for an account (alerts name `provider`).
    pub(crate) fn new(provider: Provider) -> Self {
        Self {
            provider,
            ..Self::default()
        }
    }

    /// Asks before running bulk action `plan`, and the first of `actions` runs it.
    pub(crate) fn confirm_bulk(
        &mut self,
        title: &str,
        text: String,
        keys: Option<Keys>,
        actions: Vec<&'static str>,
        plan: crate::bulk::Plan,
    ) {
        self.alert = Some(Alert {
            title: title.into(),
            text,
            actions,
            selected: 0,
            keys,
            then: Some(Then::Bulk(Box::new(plan))),
        });
    }

    /// Asks before undoing (or cancelling) the bulk action `token`, and the first of `actions`
    /// does it.
    pub(crate) fn confirm_undo(
        &mut self,
        title: &str,
        text: String,
        actions: Vec<&'static str>,
        token: crate::account::UndoToken,
    ) {
        self.alert = Some(Alert {
            title: title.into(),
            text,
            actions,
            selected: 0,
            keys: None,
            then: Some(Then::Undo(token)),
        });
    }

    /// Asks before signing `email` out when it has unsent changes, saying `text` about them.
    pub(crate) fn confirm_sign_out(&mut self, email: String, text: String) {
        let actions = crate::accounts::CONFIRM_ACTIONS.to_vec();
        self.alert = Some(Alert {
            title: crate::accounts::CONFIRM_TITLE.into(),
            text,
            actions,
            selected: 0,
            keys: None,
            then: Some(Then::SignOut(email)),
        });
    }

    /// Asks before unsubscribing as `plan` says (`Confirm` / `Cancel`).
    pub(crate) fn confirm_unsubscribe(
        &mut self,
        title: &str,
        text: String,
        plan: crate::unsubscribe::Plan,
    ) {
        self.alert = Some(Alert {
            title: title.into(),
            text,
            actions: vec!["Confirm", "Cancel"],
            selected: 0,
            keys: None,
            then: Some(Then::Unsubscribe(Box::new(plan))),
        });
    }

    /// Offers to block `from` for `thread`, which has nothing to unsubscribe from.
    pub(crate) fn confirm_block_instead(&mut self, from: String, thread: String) {
        let verb = if self.provider.has_folders() {
            "delete"
        } else {
            "trash"
        };
        let text = format!(
            "There isn't an unsubscribe link here.\n\nWould you like to block instead? This will {verb} all messages, including any future messages, from {}.",
            exo_ui::wbrise(&from)
        );
        self.alert = Some(Alert {
            title: "Block instead?".into(),
            text,
            actions: vec!["Block", "Cancel"],
            selected: 0,
            keys: None,
            then: Some(Then::Block {
                from,
                thread,
                spam: false,
            }),
        });
    }

    /// Asks `Update existing Split Inbox?` when a split named as `existing` is being made with
    /// definition `query`. Yes updates it, and No (or Escape) goes back to naming.
    pub(crate) fn ask_update_split(&mut self, existing: &exo_store::SplitInbox, query: &str) {
        let text = format!(
            "\"{}\" is already a Split Inbox. Would you like to update it?",
            existing.name()
        );
        let then = Then::UpdateSplit {
            id: existing.id.clone(),
            name: existing.name().to_owned(),
            query: query.to_owned(),
        };
        self.alert = Some(Alert {
            title: "Update existing Split Inbox?".into(),
            text,
            actions: vec!["Yes", "No"],
            selected: 0,
            keys: None,
            then: Some(then),
        });
    }

    /// The alert for a split whose definition is too long, with `Open settings` unless Split
    /// Inbox Settings is open (`settings_open`), and `Ok`.
    pub(crate) fn split_too_long(&mut self, settings_open: bool) {
        let actions = if settings_open {
            vec!["Ok"]
        } else {
            vec!["Open settings", "Ok"]
        };
        let then = (!settings_open).then_some(Then::OpenSplitSettings);
        self.alert = Some(Alert {
            title: "Sorry!".into(),
            text: crate::settings::SPLIT_TOO_LONG.into(),
            actions,
            selected: 0,
            keys: None,
            then,
        });
    }

    /// Calendar refused an invite card's answer. The alert offers to try in the provider's own app, or
    /// to go to the conversation.
    pub(crate) fn rsvp_failed(&mut self, thread: String) {
        let (text, open) = match self.provider {
            Provider::Microsoft => (
                "We couldn't RSVP due to an error in Outlook. Please try opening this message in Outlook to save your RSVP.".to_owned(),
                "Open in Outlook",
            ),
            Provider::ICloud => (
                "We couldn't RSVP due to an error in your calendar. Please try opening this message in iCloud Mail to save your RSVP.".to_owned(),
                "Open in iCloud",
            ),
            Provider::Google => (
                "We couldn't RSVP due to an error in Gmail. Please try opening this message in Gmail to save your RSVP.".to_owned(),
                "Open in Gmail",
            ),
        };
        self.alert = Some(Alert {
            title: "Sorry!".into(),
            text,
            actions: vec![open, "See Message"],
            selected: 0,
            keys: None,
            then: Some(Then::RsvpFailed(thread)),
        });
    }

    /// An invitation from a sender Calendar doesn't know was answered with its own link: how to
    /// have Calendar take such invitations, `Event settings` and `See Message`.
    pub(crate) fn rsvp_faster_next_time(&mut self, thread: String) {
        self.alert = Some(Alert {
            title: "RSVP faster next time".into(),
            text: RSVP_FASTER.iter().map(AlertRun::text).collect(),
            actions: vec!["Event settings", "See Message"],
            selected: 0,
            keys: None,
            then: Some(Then::RsvpFasterNextTime(thread)),
        });
    }

    /// Calendar refused an answer to an invite from a sender it doesn't know: `url` marks them as
    /// known, then the answer can go again.
    pub(crate) fn rsvp_unknown_sender(&mut self, url: String, thread: String) {
        self.alert = Some(Alert {
            title: "Sorry!".into(),
            text: UNKNOWN_SENDER.iter().map(AlertRun::text).collect(),
            actions: vec!["Open in Google Calendar", "See Message"],
            selected: 0,
            keys: None,
            then: Some(Then::MarkSenderKnown { url, thread }),
        });
    }

    /// Shows an alert that only informs, with its OK.
    pub(crate) fn inform(&mut self, title: &str, text: String) {
        self.alert = Some(Alert {
            title: title.into(),
            text,
            actions: vec!["OK"],
            selected: 0,
            keys: None,
            then: None,
        });
    }

    /// An alert holds the keyboard.
    pub fn region(&self) -> Option<Region> {
        self.alert.as_ref().map(|_| Region::Alert)
    }

    /// Registers the alert's keys, while one shows (`Alert`'s Enter, Escape and arrows).
    pub fn register(&self, commands: &mut Commands<commands::Action>) {
        let Some(alert) = &self.alert else { return };
        let act = |action: Action| commands::Action::Pick(action);
        // Escape only closes it, through an index past the actions. The last action of most
        // alerts is Cancel, but two of `RsvpFailed`'s act.
        crate::notice::register_alert_keys(
            commands,
            act(Action::Alert(alert.selected)),
            act(Action::Alert(alert.actions.len())),
            |step| act(Action::AlertSelect(step)),
        );
    }
}

/// When `id` was last chosen in a picker.
fn last_used(id: &str, recent: &std::collections::BTreeMap<String, String>) -> Option<Timestamp> {
    recent.get(id).and_then(|at| at.parse().ok())
}

/// The pickers' order: the more recently used first, then (Move only) `MOVE_ORDER`, then by name.
fn compare(
    a: &(String, String),
    b: &(String, String),
    recent: &std::collections::BTreeMap<String, String>,
    built_in: &[&str],
) -> Ordering {
    match (last_used(&a.0, recent), last_used(&b.0, recent)) {
        (Some(a), Some(b)) => b.cmp(&a),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => {
            let rank = |id: &str| built_in.iter().position(|candidate| *candidate == id);
            match (rank(&a.0), rank(&b.0)) {
                (Some(a), Some(b)) => b.cmp(&a),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => compare_label_names(&a.1, &b.1),
            }
        }
    }
}

/// Whether the footer offers to create `query`, which it does when something is typed, it isn't
/// reserved, and no label in the picker has that name.
fn creatable<'a>(query: &str, names: impl IntoIterator<Item = &'a str>) -> bool {
    let lower = query.to_lowercase();
    !query.is_empty()
        && !RESERVED.contains(&lower.as_str())
        && !names.into_iter().any(|name| name.to_lowercase() == lower)
}

/// The Move picker for `threads`, moving them out of `current` (the label of the list on screen,
/// or none in search). It lists every place a thread can go except Starred (and Important and
/// Other with the unified inbox, or the one on screen), with `current` ticked and keys on Spam,
/// Trash and Done.
pub fn move_palette(
    threads: Vec<String>,
    current: Option<String>,
    labels: &[Label],
    unified: bool,
    recent: std::collections::BTreeMap<String, String>,
    provider: Provider,
) -> SubPalette<commands::Action> {
    let built_in = [
        "SH_IMPORTANT",
        "SH_OTHER",
        "INBOX",
        "TRASH",
        "SPAM",
        "SH_ARCHIVED",
    ]
    .map(|id| (id.to_owned(), label_name(id, labels, provider).to_owned()));
    let destinations: Vec<(String, String)> = built_in
        .into_iter()
        .chain(
            crate::lists::listed_labels_for(labels, provider)
                .map(|label| (label.id.clone(), label.name.clone())),
        )
        .collect();
    let names: Vec<String> = destinations.iter().map(|(_, name)| name.clone()).collect();
    let from = current.clone();
    let footer_threads = threads.clone();
    SubPalette::ordered("MOVE", "Move to …", "data/move", move |query| {
        let query = query.trim();
        let mut matches: Vec<(f64, &(String, String))> = destinations
            .iter()
            .filter_map(|destination| {
                let score = if query.is_empty() {
                    1.0
                } else {
                    command_score(&destination.1, query)
                };
                (score > 0.0).then_some((score, destination))
            })
            .collect();
        matches.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| compare(a.1, b.1, &recent, &MOVE_ORDER))
        });
        matches
            .into_iter()
            .filter(|(_, (id, _))| {
                !(matches!(id.as_str(), "SH_IMPORTANT" | "SH_OTHER")
                    && (unified || current.as_ref() == Some(id)))
            })
            .map(|(_, (id, name))| {
                let row = Command::new(
                    id.clone(),
                    name.clone(),
                    commands::Action::Pick(Action::Move(id.clone())),
                );
                match id.as_str() {
                    "TRASH" => row.key_code(["#"]),
                    "SPAM" => row.key_code(["!"]),
                    "SH_ARCHIVED" => row.key_code(["E"]),
                    _ if current.as_ref() == Some(id) => row.in_use(),
                    _ => row,
                }
            })
            .collect()
    })
    .footer(move |query| {
        let query = query.trim();
        creatable(query, names.iter().map(String::as_str))
            .then(|| create_row(query, footer_threads.clone(), Some(from.clone()), provider))
    })
}

/// The Label picker for `threads`, with Starred and the user's labels. Those on every thread are
/// ticked and listed first, and choosing one removes it. The recently used come next, then the
/// rest by name.
pub fn label_palette(
    threads: &[&ThreadSummary],
    labels: &[Label],
    recent: std::collections::BTreeMap<String, String>,
) -> SubPalette<commands::Action> {
    let candidates: Vec<(String, String)> = std::iter::once((
        "STARRED".to_owned(),
        label_name("STARRED", labels, Provider::Google).to_owned(),
    ))
    .chain(crate::lists::listed_labels(labels).map(|label| (label.id.clone(), label.name.clone())))
    .collect();
    let common: Vec<String> = candidates
        .iter()
        .filter(|(id, _)| !threads.is_empty() && threads.iter().all(|thread| thread.has_label(id)))
        .map(|(id, _)| id.clone())
        .collect();
    let prompt = if common.is_empty() {
        "Add label"
    } else {
        "Add or Remove label"
    };
    let ids: Vec<String> = threads.iter().map(|thread| thread.id.clone()).collect();
    let names: Vec<String> = candidates.iter().map(|(_, name)| name.clone()).collect();
    SubPalette::ordered("LABEL", prompt, "data/label", move |query| {
        let query = query.trim();
        let mut matches: Vec<(f64, &(String, String))> = candidates
            .iter()
            .filter_map(|label| {
                let on_all = common.contains(&label.0);
                let score = match query {
                    "" if on_all => 3.0,
                    "" if last_used(&label.0, &recent).is_some() => 2.0,
                    "" => 1.0,
                    query => match command_score(&label.1, query) {
                        score if score > 0.0 && on_all => score + 3.0,
                        score => score,
                    },
                };
                (score > 0.0).then_some((score, label))
            })
            .collect();
        matches.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| compare(a.1, b.1, &recent, &[]))
        });
        matches
            .into_iter()
            .map(|(_, (id, name))| {
                if common.contains(id) {
                    Command::new(
                        id.clone(),
                        name.clone(),
                        commands::Action::Pick(Action::RemoveLabel(id.clone())),
                    )
                    .in_use()
                } else {
                    Command::new(
                        id.clone(),
                        name.clone(),
                        commands::Action::Pick(Action::AddLabel(id.clone())),
                    )
                }
            })
            .collect()
    })
    .footer(move |query| {
        let query = query.trim();
        creatable(query, names.iter().map(String::as_str))
            .then(|| create_row(query, ids.clone(), None, Provider::Google))
    })
}

/// Someone a conversation's actions can block or move.
pub struct Sender {
    /// Their address.
    pub email: String,
    /// Their address's domain.
    pub domain: Option<String>,
}

/// The Mark Spam picker for `sender`, with no input. It offers to report spam, or to report it
/// and block the sender, or their domain unless it's a webmail one or one of `own`.
fn spam_palette(sender: &Sender, own: &[String]) -> SubPalette<commands::Action> {
    let block = |from: &str, domain: bool| {
        let action = commands::Action::Pick(Action::Block {
            from: from.to_owned(),
            domain,
            spam: true,
        });
        Command::new(
            format!("BLOCK_{from}"),
            format!("Mark Spam, and block {from}"),
            action,
        )
        .icon("data/unsubscribe")
    };
    let mut rows = vec![
        Command::new(
            "MARK_SPAM",
            "Mark Spam",
            commands::Action::Apply(Mutation::Spam),
        )
        .icon("data/spam"),
        block(&sender.email, false),
    ];
    if let Some(domain) = sender
        .domain
        .as_ref()
        .filter(|domain| !crate::format::names::is_popular_domain(domain) && !own.contains(domain))
    {
        rows.push(block(domain, true));
    }
    SubPalette::new("MARK_SPAM", "Mark Spam", "data/spam", rows).hide_input()
}

/// `Create label “{name}”` (or `Create folder “{name}”` on Outlook).
fn create_row(
    name: &str,
    threads: Vec<String>,
    moving: Option<Option<String>>,
    provider: Provider,
) -> Command<commands::Action> {
    let action = Action::Create {
        name: name.to_owned(),
        threads,
        moving,
    };
    let kind = if provider.has_folders() {
        "folder"
    } else {
        "label"
    };
    Command::new(
        "CREATE_LABEL",
        format!("Create {kind} “{name}”"),
        commands::Action::Pick(action),
    )
}

impl Mail {
    /// Carries out a picker's `action`.
    pub(crate) fn pick(&mut self, action: Action, now: f64) {
        let provider = self.account.provider();
        match action {
            Action::OpenMove => {
                let threads = crate::actionable(self.thread.as_ref(), &self.inbox)
                    .iter()
                    .map(|thread| thread.id.clone())
                    .collect();
                let settings = self.account.settings();
                let palette = move_palette(
                    threads,
                    self.current_label(),
                    &self.snapshot.labels,
                    settings.unified_inbox,
                    settings.labels_last_used.clone(),
                    provider,
                );
                self.commands.open_sub_palette(palette);
            }
            Action::OpenLabel if provider.has_folders() => {}
            Action::OpenLabel => {
                let threads = crate::actionable(self.thread.as_ref(), &self.inbox);
                let palette = label_palette(
                    &threads,
                    &self.snapshot.labels,
                    self.account.settings().labels_last_used.clone(),
                );
                self.commands.open_sub_palette(palette);
            }
            // One conversation going to Important or Other first asks whether it's just this one,
            // unless its sender's mail can't be moved.
            Action::Move(to)
                if provider.has_rules()
                    && matches!(to.as_str(), "SH_IMPORTANT" | "SH_OTHER")
                    && self.has_actionable_sender() =>
            {
                self.pick(Action::OpenImportantOrOther(to == "SH_OTHER"), now)
            }
            Action::Move(to) => {
                let ids = self.actionable_ids();
                self.move_threads(&ids, to, now);
            }
            Action::MoveConversation(other) => {
                let ids = self.actionable_ids();
                self.move_threads(
                    &ids,
                    if other { "SH_OTHER" } else { "SH_IMPORTANT" }.to_owned(),
                    now,
                );
            }
            Action::OpenImportantOrOther(other) if !provider.has_rules() => {
                self.pick(Action::MoveConversation(other), now)
            }
            Action::OpenImportantOrOther(other) => {
                let name = if other { "Other" } else { "Important" };
                let to = if other { "SH_OTHER" } else { "SH_IMPORTANT" };
                let mut rows = vec![Command::new(
                    to,
                    format!("Move conversation to {name}"),
                    commands::Action::Pick(Action::MoveConversation(other)),
                )];
                // Not in Spam or Trash. The sender's row shows unless it's you, and the domain's
                // unless it's a webmail one.
                if !matches!(self.list, ListId::Spam | ListId::Trash)
                    && let Some(sender) = self.actionable_sender()
                {
                    let row = |from: &str, domain: bool| {
                        let action = Action::MoveSender {
                            from: from.to_owned(),
                            domain,
                            other,
                        };
                        Command::new(
                            format!("{to}_{from}"),
                            format!("Move all conversations from {from} to {name}"),
                            commands::Action::Pick(action),
                        )
                    };
                    rows.push(row(&sender.email, false));
                    // Outlook Focused Inbox overrides apply per sender address, not to bare
                    // domains.
                    if !provider.has_folders()
                        && let Some(domain) = sender
                            .domain
                            .filter(|domain| !crate::format::names::is_popular_domain(domain))
                    {
                        rows.push(row(&domain, true));
                    }
                }
                self.commands.open_sub_palette(
                    SubPalette::new(
                        "MoveToImportantOrOther",
                        format!("Move to {name}"),
                        "data/move",
                        rows,
                    )
                    .hide_input(),
                );
            }
            Action::AddLabel(id) => {
                self.remember_label(&id);
                let ids = self.actionable_ids();
                self.triage_threads(&ids, Mutation::AddLabel(id), None, 0, now);
            }
            Action::RemoveLabel(id) => {
                let text = (id == "INBOX")
                    .then(|| crate::triage_copy::toast(&Mutation::MarkDone, &[], provider));
                let ids = self.actionable_ids();
                self.triage_threads(&ids, Mutation::RemoveLabel(id), text, 0, now);
            }
            Action::Create {
                name,
                threads,
                moving,
            } => {
                self.commands.close_palette();
                let (title, noun) = if provider.has_folders() {
                    ("Create Folder", "folder")
                } else {
                    ("Create Label", "label")
                };
                self.pickers.alert = Some(Alert {
                    title: title.into(),
                    text: format!("Would you like to create the {noun} \"{name}\"?"),
                    actions: vec!["Create", "Cancel"],
                    selected: 0,
                    keys: None,
                    then: Some(Then::CreateLabel(Creation {
                        name,
                        threads,
                        moving,
                    })),
                });
            }
            Action::MarkSpam if provider.has_folders() => self.triage(Mutation::Spam, now),
            Action::MarkSpam => {
                let threads = crate::actionable(self.thread.as_ref(), &self.inbox);
                let reportable = matches!(threads[..], [thread] if !thread.has_label("SPAM"))
                    && self.list != ListId::Spam;
                match self.actionable_sender().filter(|_| reportable) {
                    Some(sender) => self
                        .commands
                        .open_sub_palette(spam_palette(&sender, &self.own_domains())),
                    None => self.triage(Mutation::Spam, now),
                }
            }
            Action::Block { from, domain, spam } => {
                let Some(thread) = self.actionable_ids().into_iter().next() else {
                    return;
                };
                self.commands.close_palette();
                let verb = if provider.has_folders() {
                    "Delete"
                } else {
                    "Trash"
                };
                self.pickers.alert = Some(Alert {
                    title: if domain {
                        "Block domain"
                    } else {
                        "Block sender"
                    }
                    .into(),
                    text: format!(
                        "{verb} all messages, including any future messages, from {}?",
                        exo_ui::wbrise(&from)
                    ),
                    actions: vec!["Block", "Cancel"],
                    selected: 0,
                    keys: None,
                    then: Some(Then::Block { from, thread, spam }),
                });
            }
            Action::MoveSender { domain: true, .. } if provider.has_folders() => {}
            Action::MoveSender {
                from,
                domain,
                other,
            } => {
                let Some(thread) = self.actionable_ids().into_iter().next() else {
                    return;
                };
                self.commands.close_palette();
                let (what, name) = (
                    if domain { "domain" } else { "sender" },
                    if other { "Other" } else { "Important" },
                );
                self.pickers.alert = Some(Alert {
                    title: format!("Move {what} to {name}"),
                    text: format!("Move all messages, including any future messages, from {from}?"),
                    actions: vec!["Move", "Cancel"],
                    selected: 0,
                    keys: None,
                    then: Some(Then::MoveSender {
                        from,
                        other,
                        thread,
                    }),
                });
            }
            Action::RemoveFromList(direction) => self.remove_from_list(direction, now),
            Action::RemoveAll if provider.has_folders() => {}
            Action::RemoveAll => self.remove_all_labels(now),
            Action::Alert(index) => {
                let Some(alert) = self.pickers.alert.take() else {
                    return;
                };
                match (index, alert.then) {
                    (0, Some(Then::CreateLabel(creation))) => {
                        self.account.create_label(&creation.name);
                        self.pickers.creating = Some(creation);
                    }
                    (0, Some(Then::Block { from, thread, spam })) => {
                        self.block(from, thread, spam, now)
                    }
                    (
                        0,
                        Some(Then::MoveSender {
                            from,
                            other,
                            thread,
                        }),
                    ) => self.move_sender(from, other, thread, now),
                    (0, Some(Then::Bulk(plan))) => self.start_bulk(*plan),
                    (0, Some(Then::Unsubscribe(plan))) => self.unsubscribe_confirmed(*plan),
                    (0, Some(Then::Undo(token))) => self.account.undo(token),
                    (0, Some(Then::SignOut(email))) => {
                        self.request = Some(crate::accounts::Request::SignOut(email))
                    }
                    (0, Some(Then::RsvpFailed(thread))) => {
                        let app = match provider {
                            Provider::Google => crate::google_apps::App::Message(thread),
                            Provider::Microsoft => crate::google_apps::App::Outlook,
                            Provider::ICloud => crate::google_apps::App::ICloud,
                        };
                        self.open_url(&app.url(self.account.email(), &crate::compose::uuid_v4()));
                    }
                    (1, Some(Then::RsvpFailed(thread))) => self.open_thread(thread),
                    (
                        0,
                        Some(then @ (Then::RsvpFasterNextTime(_) | Then::MarkSenderKnown { .. })),
                    ) => self.open_alert_link(&then),
                    (
                        1,
                        Some(
                            Then::RsvpFasterNextTime(thread) | Then::MarkSenderKnown { thread, .. },
                        ),
                    ) => self.open_thread(thread),
                    (0, Some(Then::UpdateSplit { id, query, .. })) => {
                        self.update_existing_split(&id, &query, now)
                    }
                    (_, Some(Then::UpdateSplit { name, query, .. })) => {
                        self.rename_split(name, query)
                    }
                    (0, Some(Then::OpenSplitSettings)) => self.run(
                        commands::Action::Settings(crate::settings::Action::Open(
                            crate::settings::Dialog::SplitInbox,
                        )),
                        now,
                    ),
                    _ => {}
                }
            }
            Action::AlertSelect(delta) => {
                if let Some(alert) = &mut self.pickers.alert {
                    alert.selected = exo_ui::Alert::move_selection(
                        alert.selected,
                        alert.actions.len(),
                        delta,
                        true,
                    );
                }
            }
        }
    }

    /// Whether one conversation is actionable and has a sender (you included), which is
    /// everything but a new message being written.
    fn has_actionable_sender(&self) -> bool {
        matches!(crate::actionable(self.thread.as_ref(), &self.inbox)[..], [thread] if !thread.draft_only)
    }

    /// The label of the list that actions take threads out of. None while searching.
    fn current_label(&self) -> Option<String> {
        self.search.is_none().then(|| list_label(&self.list))
    }

    /// The one actionable conversation's sender, if it isn't you, which is whom the contact pane
    /// shows for it. Only a plain address, since blocking and moving put it in a Gmail filter and
    /// search (`senders::is_plain_address`). For others `!` reports spam alone.
    pub(crate) fn actionable_sender(&self) -> Option<Sender> {
        // One loaded row of a select-all that reaches further isn't one conversation.
        if self.thread.is_none() && !self.inbox.is_exact() {
            return None;
        }
        let [thread] = crate::actionable(self.thread.as_ref(), &self.inbox)[..] else {
            return None;
        };
        let email = thread.contact.as_ref()?.email.clone();
        if !crate::senders::is_plain_address(&email) {
            return None;
        }
        let domain = email
            .rsplit_once('@')
            .map(|(_, domain)| domain.to_lowercase());
        Some(Sender { email, domain })
    }

    /// The domains of your addresses, which are never offered for blocking.
    pub(crate) fn own_domains(&self) -> Vec<String> {
        std::iter::once(self.account.email())
            .chain(
                self.snapshot
                    .aliases
                    .iter()
                    .map(|alias| alias.email.as_str()),
            )
            .filter_map(|email| email.rsplit_once('@'))
            .map(|(_, domain)| domain.to_lowercase())
            .collect()
    }

    /// Blocks `from`: it joins the block list, `thread` goes to Trash at once, and a provider rule
    /// and a relabel trash everything from them, now and later.
    fn block(&mut self, from: String, thread: String, spam: bool, now: f64) {
        self.account
            .update_settings(|settings| settings.blocked_senders.push(from.clone()));
        let text = if spam {
            format!("Marked as spam, and blocked {from}.")
        } else {
            format!("Blocked {from}.")
        };
        if let Some(token) = self.triage_threads(
            std::slice::from_ref(&thread),
            Mutation::Trash,
            Some(text),
            0,
            now,
        ) {
            self.account.sender_job(
                SenderJob::Block {
                    from: from.clone(),
                    thread,
                },
                token,
            );
            self.pickers.blocked = Some((token, from));
        }
    }

    /// Moves `thread` to Other (or Important) and, through a provider rule and a relabel,
    /// everything from `from` in the inbox and to come.
    fn move_sender(&mut self, from: String, other: bool, thread: String, now: f64) {
        let to = if other { "SH_OTHER" } else { "SH_IMPORTANT" };
        let text = format!(
            "Moving to {}: {from}.",
            if other { "Other" } else { "Important" }
        );
        let split = self.search.is_none() && matches!(self.list, ListId::Split(_));
        let mutation = Mutation::Move {
            from: self.current_label(),
            to: to.to_owned(),
        };
        if let Some(token) =
            self.triage_threads(std::slice::from_ref(&thread), mutation, Some(text), 0, now)
        {
            self.account.sender_job(
                SenderJob::Importance {
                    from,
                    other,
                    thread,
                },
                token,
            );
        }
        if split {
            self.commands.hide_toast();
            let name = if other { "Other" } else { "Important" };
            self.commands.hint(Hint::new().text(format!(
                "This conversation cannot move as it matches both this Split Inbox and {name}."
            )));
        }
    }

    /// An undo ran, so a block it undoes comes off the block list.
    pub(crate) fn picker_undone(&mut self, token: crate::account::UndoToken) {
        if let Some((_, from)) = self
            .pickers
            .blocked
            .take_if(|(blocked, _)| *blocked == token)
        {
            self.account.update_settings(|settings| {
                settings.blocked_senders.retain(|blocked| *blocked != from)
            });
        }
    }

    /// The ids of the threads actions apply to.
    pub(crate) fn actionable_ids(&self) -> Vec<String> {
        crate::actionable(self.thread.as_ref(), &self.inbox)
            .iter()
            .map(|thread| thread.id.clone())
            .collect()
    }

    /// Records in `labels_last_used` that label `id` was just chosen, as an ISO time with
    /// milliseconds.
    fn remember_label(&mut self, id: &str) {
        let now = format!("{:.3}", Timestamp::now());
        self.account.update_settings(|settings| {
            settings.labels_last_used.insert(id.to_owned(), now);
        });
    }

    /// Moves `threads` from the list on screen to `to`. From a split inbox to the Inbox, Important
    /// or Other, the move happens but a hint says it can't take the thread out of the split.
    fn move_threads(&mut self, threads: &[String], to: String, now: f64) {
        let from = self.current_label();
        self.move_threads_from(threads, from, to, now);
    }

    /// Moves `threads` from `from` to `to`. From a split inbox to the Inbox, Important or Other,
    /// the move happens but a hint says it can't take the thread out of the split.
    fn move_threads_from(
        &mut self,
        threads: &[String],
        from: Option<String>,
        to: String,
        now: f64,
    ) {
        self.remember_label(&to);
        let text = move_toast(
            from.as_deref(),
            &to,
            &self.snapshot.labels,
            self.account.provider(),
        );
        let blocked = match to.as_str() {
            "INBOX" => Some("Inbox"),
            "SH_IMPORTANT" => Some("Important"),
            "SH_OTHER" => Some("Other"),
            _ => None,
        }
        .filter(|_| self.search.is_none() && matches!(self.list, ListId::Split(_)));
        // A bulk move (`None` here) says nothing of splits.
        let moved = self.triage_threads(threads, Mutation::Move { from, to }, Some(text), 0, now);
        if let Some(name) = blocked.filter(|_| moved.is_some()) {
            self.commands.hide_toast();
            self.commands.hint(Hint::new().text(format!(
                "This conversation cannot move as it matches both this Split Inbox and {name}."
            )));
        }
    }

    /// `Y`, `[` and `]`, which take the list's label off the actionable threads. With a
    /// `direction`, the cursor moves that way after.
    fn remove_from_list(&mut self, direction: isize, now: f64) {
        // Search results have no label, so they leave the inbox.
        let label = if self.search.is_some() {
            Some("INBOX".to_owned())
        } else {
            removable_label(&self.list)
        };
        let Some(label) = label else { return };
        let threads = crate::actionable(self.thread.as_ref(), &self.inbox);
        let affected = threads.iter().any(|thread| {
            if label == "INBOX" {
                !thread.done
            } else {
                thread.has_label(&label)
            }
        });
        if !affected {
            if direction != 0 {
                self.inbox.clear_selection();
                self.step(direction);
            }
            return;
        }
        let ids: Vec<String> = threads.iter().map(|thread| thread.id.clone()).collect();
        let provider = self.account.provider();
        let text = match label.as_str() {
            "INBOX" => "Marked as Done.".to_owned(),
            label => match label_name(label, &self.snapshot.labels, provider) {
                "" => "Removed from label.".to_owned(),
                name => format!("Removed from {name}."),
            },
        };
        self.triage_threads(
            &ids,
            Mutation::RemoveLabel(label),
            Some(text),
            direction,
            now,
        );
        // Search results stay listed, so the cursor just moves on.
        if self.search.is_some() && direction != 0 {
            self.step(direction);
        }
    }

    /// `⇧Y`: takes off every label the threads show (and Spam and Trash) and marks them done.
    fn remove_all_labels(&mut self, now: f64) {
        if self.refuse_unloaded("remove all labels") {
            return;
        }
        let mut labels: Vec<String> = crate::lists::user_labels(&self.snapshot.labels)
            .map(|label| label.id.clone())
            .collect();
        labels.extend(["TRASH", "SPAM", "INBOX"].map(str::to_owned));
        let threads = crate::actionable(self.thread.as_ref(), &self.inbox);
        let affected: Vec<&&ThreadSummary> = threads
            .iter()
            .filter(|thread| labels.iter().any(|label| thread.has_label(label)))
            .collect();
        if affected.is_empty() {
            return;
        }
        let text = if affected.iter().all(|thread| thread.has_label("INBOX")) {
            "Removed all labels and marked as Done."
        } else {
            "Removed all labels."
        };
        let ids: Vec<String> = threads.iter().map(|thread| thread.id.clone()).collect();
        self.triage_threads(
            &ids,
            Mutation::RemoveLabels(labels),
            Some(text.to_owned()),
            0,
            now,
        );
    }

    /// Moves the cursor one row in `direction`, or from a thread opens that conversation.
    pub(crate) fn step(&mut self, direction: isize) {
        if self.thread.is_some() {
            self.next_conversation(direction);
        } else {
            self.inbox.move_cursor(direction);
        }
    }

    /// Handles what the account says about a label being created.
    pub(crate) fn label_event(&mut self, event: Event, now: f64) {
        let Some(creation) = self.pickers.creating.take() else {
            return;
        };
        match event {
            Event::LabelCreated(label) => match creation.moving {
                Some(from) => self.move_threads_from(&creation.threads, from, label.id, now),
                None => {
                    self.remember_label(&label.id);
                    let text = format!("Added to label {}.", label.name);
                    self.triage_threads(
                        &creation.threads,
                        Mutation::AddLabel(label.id),
                        Some(text),
                        0,
                        now,
                    );
                }
            },
            Event::LabelNotCreated { offline: true } => {
                self.pickers.alert = Some(Alert {
                    title: "Sorry!".into(),
                    // The offline alert.
                    text: "We're working hard to make Exo fully function offline. In the meantime, please check your internet connection and try again.".into(),
                    actions: vec!["OK"],
                    selected: 0,
                    keys: None,
                    then: None,
                });
            }
            _ => {
                let message = if self.account.provider().has_folders() {
                    "Sorry! Failed to create folder."
                } else {
                    "Sorry! Failed to create label."
                };
                self.commands
                    .toast(Toast::new(message).kind(ToastKind::Error));
            }
        }
    }

    /// The pickers' alert, its title and text, if one shows. For tests.
    pub fn alert(&self) -> Option<(&str, &str)> {
        self.pickers
            .alert
            .as_ref()
            .map(|alert| (alert.title.as_str(), alert.text.as_str()))
    }

    /// Draws the pickers' alert, if one shows, over `page`.
    pub(crate) fn show_picker_alert(&mut self, ui: &mut egui::Ui, page: egui::Rect) {
        let Some(alert) = &self.pickers.alert else {
            return;
        };
        // Over any dialog it was asked from (Bulk Actions' `Undo action`).
        let (clicked, _) = exo_ui::Alert::modal(ui.ctx(), "picker-alert", page, |ui| {
            let shown = exo_ui::Alert {
                title: &alert.title,
                text: &alert.text,
                actions: &alert.actions,
                selected: alert.selected,
            };
            let runs = match &alert.then {
                Some(Then::RsvpFasterNextTime(_)) => Some(RSVP_FASTER),
                Some(Then::MarkSenderKnown { .. }) => Some(UNKNOWN_SENDER),
                _ => None,
            };
            match (&alert.keys, runs) {
                (Some(keys), _) => shown
                    .show_with_keys(ui, page, &alert.text, keys.caps, keys.after)
                    .map(AlertClick::Action),
                (None, Some(runs)) => shown.show_runs(ui, page, runs),
                (None, None) => shown.show(ui, page).map(AlertClick::Action),
            }
        });
        match clicked {
            Some(AlertClick::Action(index)) => {
                let now = ui.input(|input| input.time);
                self.pick(Action::Alert(index), now);
            }
            // A link in the text opens its page and leaves the alert up.
            Some(AlertClick::Link(_)) => {
                if let Some(then) = self
                    .pickers
                    .alert
                    .as_ref()
                    .and_then(|alert| alert.then.clone())
                {
                    self.open_alert_link(&then);
                }
            }
            None => {}
        }
    }

    /// Opens the page an RSVP alert's first action and its text's link go to: Calendar's
    /// settings as the account, or where the sender is marked as known.
    fn open_alert_link(&self, then: &Then) {
        match then {
            Then::RsvpFasterNextTime(_) => {
                let mut settings =
                    url::Url::parse(CALENDAR_SETTINGS).expect("Calendar's settings page is a URL");
                settings
                    .query_pairs_mut()
                    .append_pair("authuser", self.account.email());
                self.open_url(settings.as_str());
            }
            Then::MarkSenderKnown { url, .. } => self.open_url(url),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exo_store::LabelKind;

    fn label(id: &str, name: &str) -> Label {
        Label {
            id: id.into(),
            name: name.into(),
            kind: LabelKind::User,
            text_color: None,
            background_color: None,
            hidden: false,
        }
    }

    fn titles(palette: &SubPalette<commands::Action>, query: &str) -> Vec<String> {
        palette.titles(query)
    }

    fn labels() -> Vec<Label> {
        vec![
            label("Label_1", "Projects"),
            label("Label_2", "Clients"),
            label("Label_3", "Receipts 10"),
            label("Label_4", "Receipts 9"),
            label("Label_9", "[Exo]/Muted"),
        ]
    }

    #[test]
    fn move_lists_spam_trash_done_then_the_rest_by_name() {
        let palette = move_palette(
            vec!["t".into()],
            Some("INBOX".into()),
            &labels(),
            true,
            Default::default(),
            Provider::Google,
        );
        assert_eq!(
            titles(&palette, ""),
            [
                "Spam",
                "Trash",
                "Done",
                "Clients",
                "Inbox",
                "Projects",
                "Receipts 9",
                "Receipts 10"
            ]
        );
        let split = move_palette(
            vec!["t".into()],
            Some("SH_IMPORTANT".into()),
            &labels(),
            false,
            Default::default(),
            Provider::Google,
        );
        assert_eq!(titles(&split, "")[..4], ["Spam", "Trash", "Done", "Other"]);
    }

    #[test]
    fn outlook_move_uses_folder_names_and_hides_deleted_items_subfolders() {
        let mut list = labels();
        list.push(label("Label_del", "Deleted Items/Old"));
        let palette = move_palette(
            vec!["t".into()],
            Some("INBOX".into()),
            &list,
            true,
            Default::default(),
            Provider::Microsoft,
        );
        let shown = titles(&palette, "");
        assert_eq!(shown[..3], ["Junk Email", "Deleted Items", "Done"]);
        assert!(!shown.iter().any(|name| name.contains("Deleted Items/")));
        assert_eq!(titles(&palette, "BrandNew"), ["Create folder “BrandNew”"]);
    }

    #[test]
    fn recently_used_labels_come_first() {
        let recent = [
            ("Label_1".to_owned(), "2026-11-16T10:00:00.000Z".to_owned()),
            ("Label_4".to_owned(), "2026-11-17T10:00:00.000Z".to_owned()),
        ]
        .into();
        let palette = move_palette(
            vec!["t".into()],
            Some("INBOX".into()),
            &labels(),
            true,
            recent,
            Provider::Google,
        );
        assert_eq!(
            titles(&palette, "")[..3],
            ["Receipts 9", "Projects", "Spam"]
        );
    }

    #[test]
    fn create_is_offered_for_new_unreserved_names() {
        assert!(creatable("Travel", ["Projects", "Clients"]));
        assert!(!creatable("clients", ["Projects", "Clients"]));
        assert!(!creatable("Todo", ["Projects"]));
        assert!(!creatable("", ["Projects"]));
    }

    #[test]
    fn move_toasts_say_when_threads_leave_the_inbox() {
        let labels = labels();
        assert_eq!(
            move_toast(Some("INBOX"), "Label_1", &labels, Provider::Google),
            "Moved and Marked Done."
        );
        assert_eq!(
            move_toast(Some("INBOX"), "TRASH", &labels, Provider::Google),
            "Moved and Marked Done."
        );
        assert_eq!(
            move_toast(Some("SH_ARCHIVED"), "Label_1", &labels, Provider::Google),
            "Moved to Projects."
        );
        assert_eq!(
            move_toast(Some("Label_2"), "SH_ARCHIVED", &labels, Provider::Google),
            "Moved and Marked Done."
        );
        assert_eq!(
            move_toast(Some("SH_IMPORTANT"), "SH_OTHER", &labels, Provider::Google),
            "Moved to Other."
        );
        assert_eq!(
            move_toast(Some("SH_SNOOZED"), "INBOX", &labels, Provider::Google),
            "Reminder removed and moved to Inbox."
        );
        assert_eq!(
            crate::triage_copy::move_text(
                Some("SH_SNOOZED"),
                "Label_1",
                &labels,
                true,
                Provider::Google
            ),
            "Reminder removed and moving to Projects."
        );
        assert_eq!(
            move_toast(Some("SH_SNOOZED"), "SH_ARCHIVED", &labels, Provider::Google),
            "Moved and Marked Done.",
            "done comes first"
        );
        assert_eq!(
            move_toast(Some("Label_2"), "SPAM", &labels, Provider::Google),
            "Marked as Spam."
        );
    }

    #[test]
    fn picker_alert_moves_right_to_left_and_wraps_tab_from_zero() {
        let mut pickers = Pickers::default();
        pickers.rsvp_failed("thread-1".into());
        let ctx = egui::Context::default();
        exo_ui::install(&ctx).expect("system fonts load");
        let page = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let step_key = |pickers: &mut Pickers, key: egui::Key, modifiers: egui::Modifiers| {
            let mut commands = Commands::new();
            commands.set_region(Region::Alert);
            pickers.register(&mut commands);
            let mut primed = ctx.run_ui(egui::RawInput::default(), |ui| {
                let _ = commands.show(ui.ctx(), page);
            });
            primed.textures_delta.clear();
            let mut raw = egui::RawInput::default();
            raw.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            });
            let mut actions = Vec::new();
            let mut out = ctx.run_ui(raw, |ui| {
                actions = commands.dispatch(ui.ctx());
            });
            out.textures_delta.clear();
            for action in actions {
                if let commands::Action::Pick(Action::AlertSelect(delta)) = action
                    && let Some(alert) = &mut pickers.alert
                {
                    alert.selected = exo_ui::Alert::move_selection(
                        alert.selected,
                        alert.actions.len(),
                        delta,
                        true,
                    );
                }
            }
            pickers.alert.as_ref().expect("alert open").selected
        };
        assert_eq!(
            step_key(&mut pickers, egui::Key::Tab, egui::Modifiers::NONE),
            1,
            "Tab wraps from 0 to Cancel/See Message"
        );
        assert_eq!(
            step_key(&mut pickers, egui::Key::ArrowRight, egui::Modifiers::NONE),
            0,
            "ArrowRight moves visually right back to 0"
        );
        assert_eq!(
            step_key(&mut pickers, egui::Key::ArrowLeft, egui::Modifiers::NONE),
            1,
            "ArrowLeft moves visually left to 1"
        );
    }

    #[test]
    fn label_created_for_move_uses_captured_source_list_even_after_navigation() {
        let ctx = egui::Context::default();
        let dir = std::env::temp_dir().join(format!(
            "exo-pickers-move-from-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let endpoints =
            gmail::Endpoints::mock(&"http://127.0.0.1:9/".parse().expect("mock origin"));
        let account = crate::account::Account::open(
            &dir,
            crate::account::Credentials::Gmail {
                email: "maya@brightmoor.co".into(),
                endpoints,
                tokens: std::sync::Arc::new(gmail::StaticToken("dev".into())),
            },
            ctx.clone(),
        )
        .expect("account opens");
        let mut mail = Mail::new(&ctx, &crate::assets_dir(), account, crate::Clock::system());
        let created = label("Label_new", "Travel");
        std::sync::Arc::make_mut(&mut mail.snapshot).labels =
            vec![label("Label_old", "Projects"), created.clone()];
        mail.inbox.set_threads(vec![ThreadSummary {
            id: "t1".into(),
            participants: Vec::new(),
            recipients: false,
            drafts: 0,
            draft_only: false,
            subject: "Trip".into(),
            snippet: String::new(),
            labels: vec!["Projects".into()],
            label_ids: vec!["INBOX".into(), "Label_old".into()],
            received: Timestamp::UNIX_EPOCH,
            unread: false,
            starred: false,
            done: false,
            muted: false,
            attachment: crate::mailbox::Attachments::None,
            contact: None,
            removed_by: vec![Mutation::Move {
                from: Some("Label_old".into()),
                to: "Label_new".into(),
            }],
            messages: 1,
            search: None,
            failure: None,
            sending: false,
            scheduled: None,
            reminder: None,
            files: Vec::new(),
        }]);

        // Move creation was initiated from `Label_old`, then the user navigated to `Inbox`
        // before Gmail answered with `Event::LabelCreated`.
        mail.pickers.creating = Some(Creation {
            name: "Travel".into(),
            threads: vec!["t1".into()],
            moving: Some(Some("Label_old".into())),
        });
        mail.list = ListId::Inbox;
        mail.label_event(Event::LabelCreated(created), 1.0);

        assert_eq!(
            mail.toast_text(),
            Some("Moved to Travel."),
            "captured source `Label_old` determines the move toast, not the current Inbox list"
        );
        assert!(
            mail.departing.is_empty(),
            "mutation used captured `from: Some(\"Label_old\")`, matching `removed_by`"
        );
        drop(mail);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
