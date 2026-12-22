//! Out of Office Reply: the dialog that edits Gmail's vacation responder or Outlook's automatic
//! replies, the green status bar while replies go out, and the nudge to set one for out-of-office
//! days on the calendar.
//!
//! Exo reads and writes the provider's responder ([`exo_store::Store::auto_reply`],
//! [`exo_store::Store::update_auto_reply`]), and keeps a copy of it in the account's settings,
//! which the bar and the nudge go by. The copy is brought up to date when the mail opens, every
//! hour, when the dialog opens and when it saves. Out-of-office events on the primary calendar in
//! the next 35 days are looked for when the mail opens and every 15 minutes, and the nudge looks
//! at them 2 s after the mail shows and whenever new ones turn up.

mod alerts;
mod date_input;
mod dialog;
mod spelling;

use egui::{Context, Rect};
use exo_commands::{Command, Commands, Region, Toast};
use exo_editor::FormatCommand;
use exo_store::{
    AutoReply, CalendarEvent, OUT_OF_OFFICE_LOOKAHEAD, OutOfOfficeDays, OutOfOfficeResponder,
};

pub use alerts::Alert;
pub use dialog::{Control, Event as DialogEvent, Form};

use crate::{Mail, commands};

/// How often Gmail's responder is read: an hour.
const READ_EVERY: f64 = 3600.0;
/// How often the calendar is looked through: 15 minutes.
const EVENTS_EVERY: f64 = 900.0;
/// The nudge looks this long after the mail shows.
const NUDGE_AFTER: f64 = 2.0;
/// The palette's command.
const COMMAND: &str = "Out of Office Reply Settings";
/// The save's toast.
const SAVED: &str = "Out of Office Reply settings updated.";

/// What the commands, the menu row and the dialog ask for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// The dialog, or offline the alert.
    Open,
    /// Something in the dialog.
    Dialog(DialogEvent),
    /// A formatting key in the message.
    Format(FormatCommand),
    /// ⌘⇧– or ⌘⇧= on a date in the message, which moves it a day back or on.
    ShiftDate(i64),
    /// Something in an alert.
    Alert(AlertEvent),
}

/// What an alert's keys and buttons do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertEvent {
    /// Enter, which runs the selected one.
    Confirm,
    /// Escape.
    Dismiss,
    /// The arrows, which move the selection by one.
    Cycle(isize),
}

/// What the mail provider or Calendar answered, handed back to the UI thread.
enum Outcome {
    /// The provider's responder, read for the dialog or on the hour, or `Err` when it couldn't be.
    Read {
        generation: u64,
        settings: Result<AutoReply, ()>,
        dialog: bool,
    },
    /// What the provider kept of a save.
    Saved(Result<AutoReply, ()>),
    /// The primary calendar's events coming up.
    Events(Vec<CalendarEvent>),
}

/// Out of Office Reply's dialog, alerts and polls.
#[derive(Default)]
pub(crate) struct OutOfOffice {
    dialog: Option<dialog::Dialog>,
    alert: Option<(Alert, usize)>,
    /// Monotonic generation bumped on every read and save so out-of-order reads never overwrite
    /// newer state.
    read_generation: u64,
    /// When (in egui's time) Gmail and the calendar were last asked.
    read_at: Option<f64>,
    events_at: Option<f64>,
    /// When the mail first showed.
    shown_at: Option<f64>,
    /// The nudge should look at the events again.
    nudge_pending: bool,
}

impl OutOfOffice {
    /// The region with the keyboard: an alert's, or the dialog's.
    pub(crate) fn region(&self) -> Option<Region> {
        if self.alert.is_some() {
            Some(Region::Alert)
        } else {
            self.dialog
                .as_ref()
                .filter(|dialog| dialog.open)
                .map(|_| Region::Dialog)
        }
    }
}

/// Registers the palette's `Out of Office Reply Settings` and, while the dialog or an alert has
/// the keyboard, their keys.
pub(crate) fn register(commands: &mut Commands<commands::Action>, state: &OutOfOffice) {
    let act = commands::Action::OutOfOffice;
    commands.add(
        Command::new("OUT_OF_OFFICE_REPLY_SETTINGS", COMMAND, act(Action::Open))
            .aliases(["OOO Settings", "Out of Office Settings", "Vacation Mode"])
            .icon("data/settings"),
    );
    if state.alert.is_some() {
        crate::notice::register_alert_keys(
            commands,
            act(Action::Alert(AlertEvent::Confirm)),
            act(Action::Alert(AlertEvent::Dismiss)),
            |step| act(Action::Alert(AlertEvent::Cycle(step))),
        );
        return;
    }
    let Some(dialog) = state.dialog.as_ref().filter(|dialog| dialog.open) else {
        return;
    };
    const DIALOG: &[Region] = &[Region::Dialog];
    let key = |id: &'static str, event: DialogEvent, keys: &[&'static str]| {
        Command::shortcut(id, act(Action::Dialog(event)))
            .keys(keys.iter().copied())
            .regions(DIALOG)
    };
    let focus = dialog.focus();
    if !dialog.editor_wants_escape() {
        commands.add(key("OOO_ESCAPE", DialogEvent::Close, &["esc"]));
    }
    let focused_editor = dialog.focused_editor();
    let in_list = focused_editor.is_some_and(exo_editor::Editor::in_list);
    if !in_list {
        // Ghost text or a chosen suggestion takes Tab in a message editor.
        if !focused_editor.is_some_and(exo_editor::Editor::wants_tab) {
            commands.add(key("OOO_TAB", DialogEvent::Tab(1), &["tab"]));
        }
        commands.add(key("OOO_SHIFT_TAB", DialogEvent::Tab(-1), &["shift+tab"]));
    }
    match focus {
        Some(Control::Message | Control::ExternalMessage) => {
            if let Some(editor) = focused_editor {
                for command in FormatCommand::ALL
                    .into_iter()
                    .filter(|command| command.applies(editor))
                {
                    commands.add(
                        Command::shortcut(command.id(), act(Action::Format(command)))
                            .keys(command.keys().iter().copied())
                            .regions(DIALOG),
                    );
                }
            }
            // The date tooltip's keys, so what it promises works here too.
            if dialog.on_date() {
                commands.add(
                    Command::shortcut("OOO_PREVIOUS_DAY", act(Action::ShiftDate(-1)))
                        .key("mod+shift+-")
                        .regions(DIALOG),
                );
                commands.add(
                    Command::shortcut("OOO_NEXT_DAY", act(Action::ShiftDate(1)))
                        .key("mod+shift+=")
                        .regions(DIALOG),
                );
            }
        }
        Some(Control::Subject) | None => {}
        Some(Control::Start | Control::End) => {
            commands.add(key("OOO_DATE_ENTER", DialogEvent::Enter, &["enter"]));
            commands.add(key("OOO_DATE_DOWN", DialogEvent::Down, &["down"]));
        }
        Some(Control::StartTime | Control::EndTime) => {
            commands.add(key("OOO_TIME_ENTER", DialogEvent::Enter, &["enter"]));
        }
        Some(_) => {
            commands.add(key("OOO_ENTER", DialogEvent::Enter, &["enter"]));
            commands.add(key("OOO_SPACE", DialogEvent::Space, &["space"]));
        }
    }
}

impl Mail {
    /// The polls that are due, and the nudge, for a provider that can reply by itself. Call each
    /// frame before drawing.
    pub(crate) fn out_of_office_frame(&mut self, ctx: &Context) {
        if !self.account.provider().has_rules() {
            return;
        }
        let time = ctx.input(|input| input.time);
        if self
            .out_of_office
            .read_at
            .is_none_or(|at| time - at >= READ_EVERY)
        {
            self.out_of_office.read_at = Some(time);
            self.read_vacation(false);
        }
        if self
            .out_of_office
            .events_at
            .is_none_or(|at| time - at >= EVENTS_EVERY)
        {
            self.out_of_office.events_at = Some(time);
            self.read_events();
        }
        let shown = *self.out_of_office.shown_at.get_or_insert_with(|| {
            self.out_of_office.nudge_pending = true;
            time
        });
        let wait = shown + NUDGE_AFTER - time;
        if self.out_of_office.nudge_pending && wait <= 0.0 {
            self.maybe_nudge();
        } else if self.out_of_office.nudge_pending {
            ctx.request_repaint_after_secs(wait as f32);
        }
        let next = [
            self.out_of_office.read_at.map(|at| at + READ_EVERY),
            self.out_of_office.events_at.map(|at| at + EVENTS_EVERY),
        ]
        .into_iter()
        .flatten()
        .fold(f64::INFINITY, f64::min);
        ctx.request_repaint_after_secs((next - time).max(0.0) as f32);
    }

    /// Asks the provider for its automatic reply responder.
    fn read_vacation(&mut self, for_dialog: bool) {
        self.out_of_office.read_generation += 1;
        let generation = self.out_of_office.read_generation;
        self.out_of_office.read_at = Some(self.ctx.input(|input| input.time));
        let ui = self.ui_sender();
        self.account.loader().run(
            |store| async move { store.auto_reply().await },
            move |result| {
                if let Err(error) = &result {
                    log::info!("reading the automatic reply responder: {error}");
                }
                ui.send(move |mail| {
                    mail.out_of_office_outcome(Outcome::Read {
                        generation,
                        settings: result.map_err(drop),
                        dialog: for_dialog,
                    });
                });
            },
        );
    }

    /// Asks Calendar for the primary calendar's events coming up.
    fn read_events(&self) {
        let ui = self.ui_sender();
        let from = self.now.timestamp();
        self.account.loader().run(
            move |store| async move {
                store
                    .upcoming_events("primary", from, from + OUT_OF_OFFICE_LOOKAHEAD)
                    .await
            },
            move |result| match result {
                Ok(events) => ui.send(move |mail| {
                    mail.out_of_office_outcome(Outcome::Events(events));
                }),
                Err(error) => log::info!("looking for out-of-office events: {error}"),
            },
        );
    }

    fn out_of_office_outcome(&mut self, outcome: Outcome) {
        let now = self.now.clone();
        match outcome {
            Outcome::Read {
                generation,
                settings,
                dialog,
            } => {
                if generation < self.out_of_office.read_generation {
                    return;
                }
                if let Ok(settings) = &settings {
                    let copy = OutOfOfficeResponder::sync_auto_reply(
                        settings,
                        self.account.settings().out_of_office_responder.as_ref(),
                        now.timestamp(),
                    );
                    if let Some(copy) = copy {
                        self.account.update_settings(|account| {
                            account.out_of_office_responder = Some(copy)
                        });
                    }
                }
                let Some(open) = self
                    .out_of_office
                    .dialog
                    .as_mut()
                    .filter(|open| dialog && open.open && open.loading)
                else {
                    return;
                };
                match settings {
                    Ok(_) => open.loaded(
                        self.account.settings().out_of_office_responder.as_ref(),
                        &now,
                    ),
                    Err(()) => self.out_of_office.alert = Some((Alert::SyncFailed, 0)),
                }
            }
            Outcome::Saved(result) => {
                if let Some(open) = self.out_of_office.dialog.as_mut() {
                    open.submitting = false;
                }
                match result {
                    Ok(kept) => {
                        if let Some(open) = self.out_of_office.dialog.as_mut() {
                            open.open = false;
                        }
                        let copy = OutOfOfficeResponder::from_auto_reply(&kept, now.timestamp());
                        self.account.update_settings(|account| {
                            account.out_of_office_responder = Some(copy)
                        });
                        self.commands.toast(Toast::new(SAVED).action(
                            COMMAND,
                            None,
                            commands::Action::OutOfOffice(Action::Open),
                        ));
                    }
                    Err(()) => {
                        if self.out_of_office.dialog.is_some() {
                            self.out_of_office.alert = Some((Alert::SaveFailed, 0));
                        }
                    }
                }
            }
            Outcome::Events(events) => {
                let detection = &self.account.settings().out_of_office_event_detection;
                if let Some(found) =
                    detection.detected(&events, self.account.email(), now.timestamp())
                {
                    self.account.update_settings(|account| {
                        account.out_of_office_event_detection.events = found
                    });
                    self.out_of_office.nudge_pending = true;
                }
            }
        }
    }

    /// Shows the nudge if there are out-of-office days to offer a reply for and nothing else
    /// is in the way. A dialog or alert in the way holds it until it's gone.
    fn maybe_nudge(&mut self) {
        let blocked = self.out_of_office.dialog.is_some()
            || self.out_of_office.alert.is_some()
            || self.settings.dialog_open()
            || self.bulk_dialogs.is_open()
            || self.pickers.region().is_some();
        if blocked {
            return;
        }
        self.out_of_office.nudge_pending = false;
        let settings = self.account.settings();
        if settings
            .out_of_office_responder
            .as_ref()
            .is_some_and(OutOfOfficeResponder::is_enabled)
        {
            return;
        }
        let mut detection = settings.out_of_office_event_detection.clone();
        let Some(days) = detection.upcoming(&self.now) else {
            return;
        };
        if detection.nudge(&days, self.now.timestamp()) {
            self.account
                .update_settings(|account| account.out_of_office_event_detection = detection);
            self.commands.close_palette();
            self.out_of_office.alert = Some((
                Alert::Nudge {
                    days,
                    opt_out: false,
                    created: false,
                },
                0,
            ));
        }
    }

    /// The user just made `event` on `calendar`. An out-of-office event of theirs on the primary
    /// calendar, starting within a week, is offered a reply at once.
    pub(crate) fn out_of_office_created(&mut self, calendar: &str, event: &CalendarEvent) {
        let data = self.account.calendar().data();
        let own_key = self.account.key();
        let primary = data.calendars.as_ref().is_some_and(|calendars| {
            calendars.iter().any(|listed| {
                listed.account == own_key
                    && listed.calendar.id == calendar
                    && listed.calendar.primary
            })
        });
        let Some(days) =
            OutOfOfficeDays::created(event, self.account.email(), &self.now).filter(|_| primary)
        else {
            return;
        };
        let settings = self.account.settings();
        if settings
            .out_of_office_responder
            .as_ref()
            .is_some_and(OutOfOfficeResponder::is_enabled)
            || self.out_of_office.dialog.is_some()
            || self.out_of_office.alert.is_some()
        {
            return;
        }
        let mut detection = settings.out_of_office_event_detection.clone();
        if detection.nudge_created(&days, self.now.timestamp()) {
            self.account
                .update_settings(|account| account.out_of_office_event_detection = detection);
            self.out_of_office.alert = Some((
                Alert::Nudge {
                    days,
                    opt_out: false,
                    created: true,
                },
                0,
            ));
        }
    }

    /// Carries out `action`.
    pub(crate) fn out_of_office_run(&mut self, action: Action) {
        match action {
            Action::Open => self.open_out_of_office(None),
            Action::Format(command) => {
                if let Some(open) = self.out_of_office.dialog.as_mut() {
                    open.run_format(command);
                }
            }
            Action::ShiftDate(days) => {
                let today = self.now.clone();
                if let Some(open) = self.out_of_office.dialog.as_mut() {
                    open.shift_date(days, &today);
                }
            }
            Action::Dialog(event) => self.out_of_office_dialog(event),
            Action::Alert(event) => {
                let Some((alert, selected)) = self.out_of_office.alert.as_mut() else {
                    return;
                };
                let count = alert.actions().len();
                match event {
                    AlertEvent::Cycle(step) => {
                        *selected = exo_ui::Alert::move_selection(*selected, count, step, true)
                    }
                    AlertEvent::Confirm => {
                        let selected = *selected;
                        self.out_of_office_alert(Some(selected));
                    }
                    AlertEvent::Dismiss => self.out_of_office_alert(None),
                }
            }
        }
    }

    /// Opens the dialog, which reads the provider, or an alert while offline. `days` are the
    /// nudge's.
    fn open_out_of_office(&mut self, days: Option<OutOfOfficeDays>) {
        self.commands.close_palette();
        if !self.snapshot.connection.is_online() {
            self.out_of_office.alert = Some((Alert::Offline, 0));
            return;
        }
        self.out_of_office.dialog = Some(dialog::Dialog::new_for(
            self.account.email(),
            self.account.is_outlook(),
            days,
            &self.now,
        ));
        self.read_vacation(true);
    }

    fn out_of_office_dialog(&mut self, event: DialogEvent) {
        let now = self.now.clone();
        let Some(open) = self.out_of_office.dialog.as_mut() else {
            return;
        };
        let event = match event {
            DialogEvent::Tab(step) => {
                open.tab(step, &now);
                None
            }
            DialogEvent::Enter => open.enter(&now),
            DialogEvent::Space => open.space(&now),
            DialogEvent::Down => {
                open.down(&now);
                None
            }
            other => Some(other),
        };
        match event {
            Some(DialogEvent::Close) => {
                if open.changed() {
                    self.out_of_office.alert = Some((Alert::Discard, 0));
                } else {
                    open.open = false;
                }
            }
            Some(DialogEvent::Save) => {
                open.commit_dates(&now);
                if open.save_disabled() {
                    return;
                }
                open.submitting = true;
                let reply = open.auto_reply();
                self.out_of_office.read_generation += 1;
                let ui = self.ui_sender();
                self.account.loader().run(
                    move |store| async move { store.update_auto_reply(&reply).await },
                    move |result| {
                        if let Err(error) = &result {
                            log::warn!("saving the automatic reply responder: {error}");
                        }
                        ui.send(move |mail| {
                            mail.out_of_office_outcome(Outcome::Saved(result.map_err(drop)));
                        });
                    },
                );
            }
            Some(DialogEvent::PastedFile) => {
                self.out_of_office.alert = Some((
                    Alert::PastedFile {
                        email: self.account.email().to_owned(),
                        outlook: self.account.is_outlook(),
                    },
                    0,
                ))
            }
            _ => {}
        }
    }

    /// The alert's action `index` ran, or (`None`) Escape dismissed it.
    fn out_of_office_alert(&mut self, index: Option<usize>) {
        let Some((alert, _)) = self.out_of_office.alert.take() else {
            return;
        };
        match alert {
            // `ok`, Escape and the close all close the dialog too.
            Alert::SyncFailed => {
                if let Some(open) = self.out_of_office.dialog.as_mut() {
                    open.open = false;
                }
            }
            Alert::Discard if index == Some(0) => {
                if let Some(open) = self.out_of_office.dialog.as_mut() {
                    open.open = false;
                }
            }
            Alert::Nudge { days, opt_out, .. } => {
                // A checked box opts out, whichever button ran; Escape leaves it.
                if index.is_some() && opt_out {
                    let at = self.now.timestamp().to_string();
                    self.account.update_settings(|account| {
                        account.out_of_office_event_detection.opted_out_at = Some(at)
                    });
                }
                if index == Some(0) {
                    self.open_out_of_office(Some(days));
                }
            }
            Alert::Offline | Alert::SaveFailed | Alert::Discard | Alert::PastedFile { .. } => {}
        }
    }

    /// Draws the dialog and the alert over `page`.
    pub(crate) fn show_out_of_office(&mut self, ui: &mut egui::Ui, page: Rect) {
        let ctx = ui.ctx().clone();
        let now = self.now.clone();
        if let Some(open) = self.out_of_office.dialog.as_mut() {
            let shown = open.show(&ctx, page, &now);
            // A date in the message shows its day in the right pane, behind the dialog.
            if let Some(day) = open
                .take_day()
                .and_then(|text| crate::thread::dates::resolve(&text, &now))
            {
                self.calendar_show_day(day);
            }
            match shown {
                None => self.out_of_office.dialog = None,
                Some(Some(event)) => self.out_of_office_dialog(event),
                Some(None) => {}
            }
        }
        let tz = now.time_zone().clone();
        let Some((alert, selected)) = self.out_of_office.alert.as_mut() else {
            return;
        };
        let (clicked, link) = alert.show_modal(&ctx, page, *selected, &tz);
        if link && let Some(url) = alert.link() {
            self.open_url(&url);
        }
        if let Some(index) = clicked {
            self.out_of_office_alert(Some(index));
        }
    }

    /// Whether the Out of Office Reply status bar shows, because Gmail's replies are going out
    /// now.
    pub(crate) fn out_of_office(&self) -> bool {
        self.account
            .settings()
            .out_of_office_responder
            .as_ref()
            .is_some_and(|copy| copy.is_out_of_office(self.now.timestamp()))
    }

    /// The Out of Office Reply dialog's form, once it's loaded, for tests.
    pub fn out_of_office_form(&self) -> Option<&Form> {
        self.out_of_office
            .dialog
            .as_ref()
            .filter(|open| open.open && !open.loading)
            .map(|open| &open.form)
    }

    /// The control with the keyboard in the Out of Office Reply dialog, for tests.
    pub fn out_of_office_focus(&self) -> Option<Control> {
        self.out_of_office
            .dialog
            .as_ref()
            .and_then(dialog::Dialog::focus)
    }

    /// The Out of Office Reply alert showing, with its title and text, for tests.
    pub fn out_of_office_alert_text(&self) -> Option<(&'static str, String)> {
        self.out_of_office
            .alert
            .as_ref()
            .map(|(alert, _)| (alert.title(), alert.text(self.now.time_zone())))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        Clock,
        account::{Account, Credentials},
    };

    fn test_mail(name: &str) -> (Mail, std::path::PathBuf) {
        let ctx = egui::Context::default();
        let _ = exo_ui::install(&ctx);
        let dir = std::env::temp_dir().join(format!(
            "exo-ooo-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let endpoints =
            gmail::Endpoints::mock(&"http://127.0.0.1:9/".parse().expect("mock origin"));
        let account = Account::open(
            &dir,
            Credentials::Gmail {
                email: "maya@brightmoor.co".into(),
                endpoints,
                tokens: Arc::new(gmail::StaticToken("dev".into())),
            },
            ctx.clone(),
        )
        .expect("account opens");
        let mail = Mail::new(&ctx, &crate::assets_dir(), account, Clock::system());
        (mail, dir)
    }

    #[test]
    fn saved_outcome_updates_account_responder_even_when_dialog_already_closed() {
        let (mut mail, dir) = test_mail("saved-closed");
        assert!(mail.out_of_office.dialog.is_none());

        let kept = AutoReply::Gmail(gmail::VacationSettings {
            enable_auto_reply: Some(true),
            response_subject: Some("Away".into()),
            response_body_html: Some("<div>Back Monday</div>".into()),
            ..gmail::VacationSettings::default()
        });
        mail.out_of_office_outcome(Outcome::Saved(Ok(kept)));

        let saved = mail
            .account
            .settings()
            .out_of_office_responder
            .as_ref()
            .expect("responder saved even with dialog closed");
        assert!(saved.is_enabled());
        assert_eq!(saved.google.response_subject, "Away");

        mail.discard();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_read_generation_cannot_overwrite_newer_responder_state() {
        let (mut mail, dir) = test_mail("stale-gen");
        mail.out_of_office.read_generation = 2;

        let fresh = AutoReply::Gmail(gmail::VacationSettings {
            enable_auto_reply: Some(true),
            response_subject: Some("Fresh".into()),
            response_body_html: Some("<div>Fresh</div>".into()),
            ..gmail::VacationSettings::default()
        });
        mail.out_of_office_outcome(Outcome::Read {
            generation: 2,
            settings: Ok(fresh),
            dialog: false,
        });
        assert_eq!(
            mail.account
                .settings()
                .out_of_office_responder
                .as_ref()
                .map(|r| r.google.response_subject.as_str()),
            Some("Fresh")
        );

        let stale = AutoReply::Gmail(gmail::VacationSettings {
            enable_auto_reply: Some(false),
            response_subject: Some("Stale".into()),
            response_body_html: Some("<div>Stale</div>".into()),
            ..gmail::VacationSettings::default()
        });
        mail.out_of_office_outcome(Outcome::Read {
            generation: 1,
            settings: Ok(stale),
            dialog: false,
        });
        assert_eq!(
            mail.account
                .settings()
                .out_of_office_responder
                .as_ref()
                .map(|r| (r.is_enabled(), r.google.response_subject.as_str())),
            Some((true, "Fresh")),
            "out-of-order read with lower generation must be ignored"
        );

        mail.discard();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn outlook_saved_outcome_updates_responder_and_status_bar() {
        let (mut mail, dir) = test_mail("outlook-saved");
        let kept = AutoReply::Outlook(exo_store::OutlookAutoReply {
            status: exo_store::AutoReplyStatus::AlwaysEnabled,
            external_audience: exo_store::ExternalAudience::ContactsOnly,
            internal_reply_html: "<div>Inside org</div>".into(),
            external_reply_html: "<div>Outside org</div>".into(),
            start_time: None,
            end_time: None,
        });
        mail.out_of_office_outcome(Outcome::Saved(Ok(kept)));
        assert!(mail.out_of_office());
        let saved = mail
            .account
            .settings()
            .out_of_office_responder
            .as_ref()
            .and_then(|r| r.outlook.as_ref())
            .expect("outlook responder saved");
        assert_eq!(saved.internal_reply_html, "<div>Inside org</div>");
        assert_eq!(saved.external_reply_html, "<div>Outside org</div>");
        assert_eq!(
            saved.external_audience,
            exo_store::ExternalAudience::ContactsOnly
        );

        mail.discard();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
