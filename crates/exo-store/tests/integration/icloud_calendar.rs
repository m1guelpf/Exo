//! iCloud Calendar over `CalDAV`: what the store shows is checked against the files of the mock,
//! which refuses the ones Apple would. Changes other apps make are files written as they write
//! them.

use crate::support;

use exo_store::{
    AccessRole, CalendarChange, CalendarEvent, CalendarOutcome, CalendarProviderKind,
    ConferenceKind, Cut, EventAttendee, EventPatch, EventPerson, EventReminders, EventTime,
    Frequency, Recurrence, RecurrenceEnd, Refusal, Remote, RsvpStatus, ShowAs, Store,
};
use jiff::civil::{Date, date};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};
use mock_servers::{Config, Extensions, Failure, ICLOUD_PASSWORD, ICloudFault, ICloudServer};
use support::{TempDir, unpaced};

const ADDRESS: &str = "maya@brightmoor.co";
const ACCOUNT: &str = "icloud maya@brightmoor.co";
const HOME: &str = "/1234567/calendars/home/";

fn new_york() -> TimeZone {
    TimeZone::get("America/New_York").expect("a zone")
}

/// `hour` on `day` of December 2026 in New York.
fn at(day: i8, hour: i8) -> EventTime {
    let at = date(2026, 12, day).at(hour, 0, 0, 0);
    EventTime::from_zoned(&at.to_zoned(new_york()).expect("exists"), false)
}

fn stamp(day: i8, hour: i8) -> Timestamp {
    at(day, hour).timestamp(&new_york()).expect("a time")
}

struct Mail {
    server: ICloudServer,
    _dir: TempDir,
    store: Store,
    token: std::cell::Cell<u64>,
}

impl Mail {
    async fn start() -> Self {
        let server = ICloudServer::start(&Config::default(), Extensions::All)
            .await
            .expect("mock starts");
        let dir = TempDir::new();
        let store = Store::open_with(
            dir.path(),
            ACCOUNT,
            Remote::icloud(
                server.endpoints(),
                ADDRESS,
                icloud::StaticPassword(ICLOUD_PASSWORD.to_owned()),
            ),
            unpaced(),
        )
        .await
        .expect("store opens");
        store.sync_calendars(ACCOUNT).await.expect("lists");
        Self {
            server,
            _dir: dir,
            store,
            token: std::cell::Cell::new(1),
        }
    }

    /// Queues `change` and sends what's queued.
    async fn send(&self, change: CalendarChange) -> Vec<CalendarOutcome> {
        let token = self.token.replace(self.token.get() + 1);
        self.store
            .queue_calendar_change(token, change, None)
            .await
            .expect("queues");
        self.flush(false).await
    }

    /// Sends what's due, or with `all` also what waits for another try.
    async fn flush(&self, all: bool) -> Vec<CalendarOutcome> {
        let mut outcomes = Vec::new();
        let (due, _) = self.store.due_calendar_changes(all).await.expect("reads");
        for queued in due {
            let outcome = self.store.send_calendar_change(&queued).await;
            outcomes.push(outcome.expect("sends"));
        }
        outcomes
    }

    async fn sent(&self, change: CalendarChange) {
        assert_eq!(self.send(change).await, [CalendarOutcome::Sent]);
    }

    /// The events of the account's own calendar on `days`, as iCloud has them.
    async fn events(&self, days: std::ops::Range<Date>) -> Vec<CalendarEvent> {
        let tz = new_york();
        self.store
            .sync_events(HOME, days.clone(), &tz)
            .await
            .expect("syncs");
        self.store
            .events(&[HOME.to_owned()], days, &tz)
            .await
            .expect("reads")
            .into_iter()
            .map(|stored| stored.event)
            .collect()
    }

    /// December's events called `title`.
    async fn titled(&self, title: &str) -> Vec<CalendarEvent> {
        let mut events = self.events(date(2026, 12, 1)..date(2027, 1, 1)).await;
        events.retain(|event| event.summary.as_deref() == Some(title));
        events
    }

    /// The file of event `id`.
    fn file(&self, id: &str) -> Option<String> {
        let file = self.server.files("Home").remove(&format!("{id}.ics"))?;
        Some(file.replace("\r\n ", ""))
    }

    fn put(&self, id: &str, lines: &str) {
        let lines = lines.trim().replace('\n', "\r\n");
        self.server.put_file(
            "Home",
            &format!("{id}.ics"),
            &format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n{lines}\r\nEND:VCALENDAR\r\n"),
        );
    }

    /// A daily series of five at 9 in December, from the 7th.
    async fn standup(&self) {
        self.sent(CalendarChange::Create {
            calendar: HOME.to_owned(),
            event: CalendarEvent {
                recurrence: Some(Recurrence {
                    frequency: Frequency::Daily,
                    interval: 1,
                    end: RecurrenceEnd::After(5),
                }),
                ..event("standup", "Standup", 7, 9)
            },
        })
        .await;
    }
}

/// An hour's event on `day` of December.
fn event(id: &str, title: &str, day: i8, hour: i8) -> CalendarEvent {
    CalendarEvent {
        id: Some(id.to_owned()),
        summary: Some(title.to_owned()),
        start: Some(at(day, hour)),
        end: Some(at(day, hour + 1)),
        ..CalendarEvent::default()
    }
}

fn guest(email: &str) -> EventAttendee {
    EventAttendee {
        email: Some(email.to_owned()),
        ..EventAttendee::default()
    }
}

fn edit(id: &str, series: Option<&str>, patch: EventPatch) -> CalendarChange {
    CalendarChange::Edit {
        calendar: HOME.to_owned(),
        id: id.to_owned(),
        series_id: series.map(str::to_owned),
        patch,
        notify: true,
        shift: None,
        shown: Vec::new(),
    }
}

fn delete(id: &str, series: Option<&str>) -> CalendarChange {
    CalendarChange::Delete {
        calendar: HOME.to_owned(),
        id: id.to_owned(),
        series_id: series.map(str::to_owned),
        notify: true,
        comment: None,
    }
}

fn days(events: &[CalendarEvent]) -> Vec<(i8, i8)> {
    events
        .iter()
        .filter_map(|event| {
            let start = event.start.as_ref()?.zoned(&new_york())?;
            Some((start.day(), start.hour()))
        })
        .collect()
}

#[tokio::test]
async fn calendars_have_their_names_colors_and_rights() {
    let mail = Mail::start().await;
    let calendars = mail.store.calendars().await.expect("reads");
    assert!(calendars.iter().all(|listed| {
        listed.account == ACCOUNT
            && listed.email == ADDRESS
            && listed.provider == CalendarProviderKind::ICloud
    }));
    let own: Vec<_> = calendars
        .iter()
        .filter(|listed| listed.calendar.primary)
        .collect();
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].calendar.id, HOME);
    assert_eq!(own[0].calendar.summary, "Home");
    assert_eq!(own[0].calendar.access_role, AccessRole::Owner);
    assert!(!own[0].calendar.supports_meet() && !own[0].calendar.supports_teams());
    let color = own[0]
        .calendar
        .background_color
        .as_deref()
        .expect("a color");
    assert_eq!(color.len(), 7, "{color}");
    // Reminders is a list of tasks.
    assert!(
        calendars
            .iter()
            .all(|listed| listed.calendar.summary != "Reminders")
    );
    assert!(
        calendars
            .iter()
            .any(|listed| listed.calendar.access_role == AccessRole::Reader)
    );
}

#[tokio::test]
async fn a_window_has_every_instance_of_the_fixtures() {
    let mail = Mail::start().await;
    let events = mail.events(date(2026, 11, 16)..date(2026, 11, 30)).await;
    let syncs: Vec<_> = events
        .iter()
        .filter(|event| event.summary.as_deref() == Some("Weekly product sync"))
        .collect();
    assert_eq!(syncs.len(), 2);
    for sync in syncs {
        let start = sync
            .start
            .as_ref()
            .and_then(|start| start.zoned(&new_york()));
        assert_eq!(start.expect("starts").hour(), 10);
        assert!(sync.recurring_event_id.is_some());
        assert!(sync.attendees.iter().any(|guest| guest.is_self));
        assert_eq!(sync.my_rsvp(ADDRESS), Some(RsvpStatus::Accepted));
        assert_eq!(sync.location.as_deref(), Some("Hudson Room"));
    }
}

#[tokio::test]
async fn an_event_made_in_exo_is_one_icloud_takes_and_reads_back_the_same() {
    let mail = Mail::start().await;
    let made = CalendarEvent {
        description: Some(
            "<div>Bring <b>notes</b> &amp; <a href=\"https://example.com/a\">the plan</a></div>\
             <div>Thanks</div>"
                .to_owned(),
        ),
        location: Some("Room 4, 2nd floor; left".to_owned()),
        attendees: vec![
            EventAttendee {
                organizer: true,
                response_status: RsvpStatus::Accepted,
                ..guest(ADDRESS)
            },
            EventAttendee {
                optional: true,
                display_name: Some("Ann \"Annie\" Lee".to_owned()),
                ..guest("ann@example.com")
            },
        ],
        reminders: EventReminders::Custom(vec![10, 60]),
        ..event("planning", "Planning: Q1 — déjà vu", 9, 14)
    };
    mail.sent(CalendarChange::Create {
        calendar: "primary".to_owned(),
        event: made.clone(),
    })
    .await;

    let file = mail.file("planning").expect("written");
    assert!(file.contains("DTSTART;TZID=America/New_York:20261209T140000"));
    assert!(file.contains("BEGIN:VTIMEZONE") && file.contains("BEGIN:DAYLIGHT"));
    assert!(file.contains("ORGANIZER:mailto:maya@brightmoor.co"));

    let found = mail.titled("Planning: Q1 — déjà vu").await;
    let [found] = found.as_slice() else {
        panic!("{found:?}");
    };
    assert_eq!(found.id.as_deref(), Some("planning"));
    assert_eq!((&found.start, &found.end), (&made.start, &made.end));
    assert_eq!(found.location, made.location);
    assert_eq!(
        found.description.as_deref(),
        Some("Bring notes & the plan (https://example.com/a)\nThanks")
    );
    assert_eq!(found.reminders, made.reminders);
    assert!(found.is_me_organizer(ADDRESS));
    assert_eq!(found.my_rsvp(ADDRESS), Some(RsvpStatus::Accepted));
    let ann = &found.attendees[1];
    assert!(ann.optional && !ann.is_self);
    assert_eq!(ann.response_status, RsvpStatus::NeedsAction);
}

#[tokio::test]
async fn an_event_whose_answer_was_lost_is_added_once() {
    let mail = Mail::start().await;
    mail.server.fail(ICloudFault {
        command: "PUT",
        times: 1,
        failure: Failure::AnswerLost,
    });
    let change = CalendarChange::Create {
        calendar: HOME.to_owned(),
        event: event("lunch", "Lunch", 8, 12),
    };
    let mut outcomes = mail.send(change).await;
    for _ in 0..3 {
        if outcomes.last() == Some(&CalendarOutcome::Sent) {
            break;
        }
        outcomes = mail.flush(true).await;
    }
    assert_eq!(outcomes, [CalendarOutcome::Sent]);
    assert_eq!(mail.titled("Lunch").await.len(), 1);
}

#[tokio::test]
async fn one_instance_changes_without_the_others() {
    let mail = Mail::start().await;
    mail.standup().await;
    let all = [(7, 9), (8, 9), (9, 9), (10, 9), (11, 9)];
    let found = mail.titled("Standup").await;
    assert_eq!(days(&found), all);

    let third = found[2].id.clone().expect("an id");
    let patch = EventPatch {
        start: Some(at(9, 15)),
        end: Some(at(9, 16)),
        ..EventPatch::default()
    };
    mail.sent(edit(&third, Some("standup"), patch)).await;
    let found = mail.titled("Standup").await;
    assert_eq!(days(&found), [(7, 9), (8, 9), (9, 15), (10, 9), (11, 9)]);
    // It's still the same instance.
    assert_eq!(found[2].id.as_deref(), Some(third.as_str()));
    assert_eq!(found[2].original_start, Some(at(9, 9)));

    let second = found[1].id.clone().expect("an id");
    mail.sent(delete(&second, Some("standup"))).await;
    assert_eq!(
        days(&mail.titled("Standup").await),
        [(7, 9), (9, 15), (10, 9), (11, 9)]
    );
    // Deleting the one that differs doesn't bring back the one it stood for.
    mail.sent(delete(&third, Some("standup"))).await;
    assert_eq!(
        days(&mail.titled("Standup").await),
        [(7, 9), (10, 9), (11, 9)]
    );
}

#[tokio::test]
async fn a_moved_series_takes_its_exceptions_along() {
    let mail = Mail::start().await;
    mail.standup().await;
    let found = mail.titled("Standup").await;
    let id = |at: usize| found[at].id.clone().expect("an id");
    mail.sent(delete(&id(1), Some("standup"))).await;
    let patch = EventPatch {
        location: Some("Lobby".to_owned()),
        ..EventPatch::default()
    };
    mail.sent(edit(&id(2), Some("standup"), patch)).await;

    // Two hours later, and renamed.
    let hours = SignedDuration::from_hours(2);
    mail.sent(CalendarChange::Edit {
        calendar: HOME.to_owned(),
        id: "standup".to_owned(),
        series_id: None,
        patch: EventPatch {
            summary: Some("Check-in".to_owned()),
            start: Some(at(7, 11)),
            end: Some(at(7, 12)),
            ..EventPatch::default()
        },
        notify: true,
        shift: Some((hours, hours)),
        shown: Vec::new(),
    })
    .await;
    assert!(mail.titled("Standup").await.is_empty());
    let found = mail.titled("Check-in").await;
    assert_eq!(days(&found), [(7, 11), (9, 11), (10, 11), (11, 11)]);
    assert_eq!(found[1].location.as_deref(), Some("Lobby"));
    assert_eq!(found[2].location, None);
}

#[tokio::test]
async fn a_series_ends_early_or_goes_on_as_another() {
    let mail = Mail::start().await;
    mail.standup().await;
    let new = "0123456789abcdefghijklmnop";
    mail.sent(CalendarChange::Split {
        calendar: HOME.to_owned(),
        series: "standup".to_owned(),
        from: Cut::At(stamp(9, 9)),
        patch: EventPatch {
            id: Some(new.to_owned()),
            summary: Some("Late standup".to_owned()),
            start: Some(at(9, 10)),
            end: Some(at(9, 11)),
            ..EventPatch::default()
        },
        start: at(9, 9),
        end: at(9, 10),
        notify: true,
        shown: Vec::new(),
    })
    .await;
    assert_eq!(days(&mail.titled("Standup").await), [(7, 9), (8, 9)]);
    let late = mail.titled("Late standup").await;
    assert_eq!(days(&late), [(9, 10), (10, 10), (11, 10)]);

    let truncate = |from| CalendarChange::Truncate {
        calendar: HOME.to_owned(),
        series: new.to_owned(),
        from,
        notify: true,
    };
    mail.sent(truncate(Cut::At(stamp(11, 10)))).await;
    assert_eq!(
        days(&mail.titled("Late standup").await),
        [(9, 10), (10, 10)]
    );
    // From its first on, there's nothing left of it.
    mail.sent(truncate(Cut::At(stamp(9, 10)))).await;
    assert_eq!(mail.file(new), None);
}

#[tokio::test]
async fn deleting_an_event_twice_is_done() {
    let mail = Mail::start().await;
    mail.standup().await;
    mail.events(date(2026, 12, 1)..date(2027, 1, 1)).await;
    mail.server.delete_file("Home", "standup.ics");
    mail.sent(delete("standup", None)).await;
    assert!(mail.titled("Standup").await.is_empty());
}

#[tokio::test]
async fn what_exo_does_not_know_of_and_others_changes_are_kept() {
    let mail = Mail::start().await;
    let theirs = |title: &str| {
        format!(
            "BEGIN:VEVENT\nUID:trip\nDTSTAMP:20261201T000000Z\nSUMMARY:{title}\n\
             DTSTART;VALUE=DATE:20261214\nDTEND;VALUE=DATE:20261217\n\
             X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC\nEND:VEVENT"
        )
    };
    mail.put("trip", &theirs("Trip"));
    let trip = mail.titled("Trip").await;
    assert_eq!(trip[0].start, Some(EventTime::AllDay(date(2026, 12, 14))));
    assert_eq!(trip[0].end, Some(EventTime::AllDay(date(2026, 12, 17))));

    // Another app renames it as Exo writes, so iCloud refuses the write once.
    mail.put("trip", &theirs("Ski trip"));
    mail.server.fail(ICloudFault {
        command: "PUT",
        times: 1,
        failure: Failure::Refused("412 Precondition Failed"),
    });
    let patch = EventPatch {
        location: Some("Vermont".to_owned()),
        ..EventPatch::default()
    };
    mail.sent(edit("trip", None, patch)).await;
    let trip = mail.titled("Ski trip").await;
    assert_eq!(trip[0].location.as_deref(), Some("Vermont"));
    let file = mail.file("trip").expect("there");
    assert!(file.contains("X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC"));
}

#[tokio::test]
async fn events_as_other_apps_write_them_read_right() {
    let mail = Mail::start().await;
    // A zone of the app's own naming, no end, and a call in a line of its own.
    mail.put(
        "outlook",
        "BEGIN:VTIMEZONE\nTZID:Customized Time Zone\nBEGIN:STANDARD\nDTSTART:16010101T000000\n\
         TZOFFSETFROM:+0530\nTZOFFSETTO:+0530\nEND:STANDARD\nEND:VTIMEZONE\n\
         BEGIN:VEVENT\nUID:outlook\nDTSTAMP:20261201T000000Z\nSUMMARY:Call\n\
         DTSTART;TZID=Customized Time Zone:20261208T203000\nDURATION:PT45M\n\
         X-MICROSOFT-SKYPETEAMSMEETINGURL:https://teams.microsoft.com/l/meetup-join/1\n\
         TRANSP:TRANSPARENT\nBEGIN:VALARM\nACTION:NONE\nTRIGGER;VALUE=DATE-TIME:19760401T005545Z\n\
         END:VALARM\nEND:VEVENT",
    );
    let call = &mail.titled("Call").await[0];
    let start: Timestamp = "2026-12-08T15:00:00Z".parse().expect("a time");
    let times = [&call.start, &call.end].map(|time| {
        let time = time.as_ref().expect("a time");
        time.timestamp(&TimeZone::UTC).expect("a time")
    });
    assert_eq!(times, [start, start + 45.minutes()]);
    assert_eq!(call.show_as, ShowAs::Free);
    assert_eq!(call.reminders, EventReminders::None);
    let meeting = call.conference.as_ref().expect("a call");
    assert_eq!(meeting.kind, ConferenceKind::Teams);

    // Invited to one day of someone's series alone.
    mail.put(
        "alone",
        "BEGIN:VEVENT\nUID:alone\nDTSTAMP:20261201T000000Z\nSUMMARY:Guest day\n\
         RECURRENCE-ID:20261210T150000Z\nDTSTART:20261210T160000Z\nDTEND:20261210T170000Z\n\
         ORGANIZER;CN=Ann:mailto:ann@example.com\nATTENDEE:mailto:ann@example.com\n\
         ATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:MAYA@brightmoor.co\nEND:VEVENT",
    );
    let alone = mail.titled("Guest day").await;
    assert_eq!(alone.len(), 1);
    assert_eq!(alone[0].id.as_deref(), Some("alone_20261210T150000Z"));
    mail.sent(CalendarChange::Respond {
        calendar: HOME.to_owned(),
        event: alone[0].clone(),
        status: RsvpStatus::Declined,
        all: false,
    })
    .await;
    let alone = mail.titled("Guest day").await;
    assert_eq!(alone[0].my_rsvp(ADDRESS), Some(RsvpStatus::Declined));
}

/// An invitation of Ann's as the mail has it.
fn invite(uid: &str) -> CalendarEvent {
    let ann = EventPerson {
        email: Some("ann@example.com".to_owned()),
        display_name: Some("Ann".to_owned()),
        is_self: false,
    };
    CalendarEvent {
        ical_uid: Some(uid.to_owned()),
        organizer: Some(ann),
        attendees: vec![guest("ann@example.com"), guest(ADDRESS)],
        ..event("ignored", "Review", 10, 11)
    }
}

fn respond(uid: &str, status: RsvpStatus) -> CalendarChange {
    CalendarChange::RespondToInvite {
        calendar: "primary".to_owned(),
        account: Some(ACCOUNT.to_owned()),
        invite: invite(uid),
        status,
        thread: None,
        links: None,
    }
}

#[tokio::test]
async fn an_invitation_is_answered_where_icloud_put_it() {
    let mail = Mail::start().await;
    // As iCloud files it: under a name of its own, and the account by its place on the server.
    mail.put(
        "5F0A",
        "BEGIN:VTIMEZONE\nTZID:America/New_York\nBEGIN:STANDARD\nDTSTART:20071104T020000\n\
         TZOFFSETFROM:-0400\nTZOFFSETTO:-0500\nEND:STANDARD\nEND:VTIMEZONE\n\
         BEGIN:VEVENT\nUID:review@example.com\nDTSTAMP:20261201T000000Z\nSUMMARY:Review\n\
         DTSTART;TZID=America/New_York:20261210T110000\n\
         DTEND;TZID=America/New_York:20261210T120000\nORGANIZER;CN=Ann:mailto:ann@example.com\n\
         ATTENDEE;PARTSTAT=ACCEPTED:mailto:ann@example.com\n\
         ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE;EMAIL=\"maya@brightmoor.co\":\
         /1234567/principal/\nEND:VEVENT",
    );
    let before = mail.server.files("Home").len();
    mail.sent(respond("review@example.com", RsvpStatus::Tentative))
        .await;
    assert_eq!(mail.server.files("Home").len(), before);
    let review = mail.titled("Review").await;
    assert_eq!(review.len(), 1);
    assert_eq!(review[0].my_rsvp(ADDRESS), Some(RsvpStatus::Tentative));
    let file = mail.file("5F0A").expect("there");
    assert!(file.contains("PARTSTAT=TENTATIVE") && !file.contains("RSVP=TRUE"));

    // One the organizer took back, and one that isn't what the mail says.
    mail.put(
        "gone",
        "BEGIN:VEVENT\nUID:gone@example.com\nDTSTAMP:20261201T000000Z\nSUMMARY:Review\n\
         STATUS:CANCELLED\nDTSTART:20261210T160000Z\nDTEND:20261210T170000Z\n\
         ORGANIZER:mailto:ann@example.com\nATTENDEE:mailto:maya@brightmoor.co\nEND:VEVENT",
    );
    let refused = mail
        .send(respond("gone@example.com", RsvpStatus::Accepted))
        .await;
    assert!(
        matches!(
            refused.as_slice(),
            [CalendarOutcome::Refused {
                refusal: Refusal::Gone,
                ..
            }]
        ),
        "{refused:?}"
    );
}

#[tokio::test]
async fn an_invitation_icloud_does_not_have_joins_the_calendar() {
    let mail = Mail::start().await;
    mail.sent(respond("new/1@example.com", RsvpStatus::Accepted))
        .await;
    let review = mail.titled("Review").await;
    assert_eq!(review.len(), 1);
    assert_eq!(review[0].ical_uid.as_deref(), Some("new/1@example.com"));
    assert_eq!(review[0].my_rsvp(ADDRESS), Some(RsvpStatus::Accepted));
    assert!(!review[0].is_me_organizer(ADDRESS));
    // The answer can change.
    mail.sent(respond("new/1@example.com", RsvpStatus::Declined))
        .await;
    let review = mail.titled("Review").await;
    assert_eq!(review.len(), 1);
    assert_eq!(review[0].my_rsvp(ADDRESS), Some(RsvpStatus::Declined));
}

#[tokio::test]
async fn busy_times_are_the_accounts_own() {
    let mail = Mail::start().await;
    mail.standup().await;
    let ids = [HOME.to_owned(), "ann@example.com".to_owned()];
    let busy = mail
        .store
        .free_busy(&ids, stamp(8, 0), stamp(9, 0))
        .await
        .expect("reads");
    let of = |id: &str| &busy.iter().find(|(of, _)| of == id).expect("asked").1;
    let own = of(HOME).as_ref().expect("its own");
    assert!(own.iter().any(|slot| slot.start == stamp(8, 9)));
    assert!(of("ann@example.com").is_none());
}

#[tokio::test]
async fn changes_wait_out_an_outage() {
    let mut mail = Mail::start().await;
    mail.server.disconnect().await;
    let outcomes = mail
        .send(CalendarChange::Create {
            calendar: HOME.to_owned(),
            event: event("later", "Later", 8, 12),
        })
        .await;
    assert_eq!(outcomes, [CalendarOutcome::Postponed]);
    mail.server.reconnect().await.expect("binds");
    assert_eq!(mail.flush(true).await, [CalendarOutcome::Sent]);
    assert_eq!(mail.titled("Later").await.len(), 1);
}
