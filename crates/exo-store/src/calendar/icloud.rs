//! iCloud Calendar (`CalDAV`) implementing [`CalendarProvider`].
//!
//! A calendar is a folder of files, each an iCalendar object with one event: a series is a
//! `VEVENT` with its rule, and another for each instance that differs from it. Exo reads the
//! instances out of that itself ([`super::rules`]), and a change reads the file, changes its
//! lines and writes it back, which leaves what Exo doesn't know of as it was. The write names
//! the version it's of, so another app's change is never written over.
//!
//! An event's id is its file's name without `.ics`, and an instance's is that and when it was to
//! start (`{id}_20260102T080000Z`), as on Google. Apple writes to the guests itself whenever an
//! event with guests changes, so there's no telling it not to.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use icloud::content::{Component, Property};
use icloud::{Collection, Dav, Home, Resource, Sharing};
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Timestamp, ToSpan, Zoned};
use url::Url;

use super::google::{apply_shift, ended, remainder};
use super::model::{
    AccessRole, Calendar, CalendarEvent, CalendarProviderKind, Conference, ConferenceKind,
    EventAttendee, EventPatch, EventPerson, EventReminders, EventStatus, EventTime, FreeBusySlot,
    RsvpStatus, ShowAs, Visibility,
};
use super::outbox::{Cut, InviteLinks, fresh_event_id};
use super::provider::{CalendarProvider, FreeBusyResults, WindowEvents, WindowSync};
use super::recurrence::{Recurrence, retime_until_if_toggled};
use super::rules;
use crate::api::{Calls, Failure};
use crate::connection::Debounce;
use crate::error::{Error, Result};
use crate::provider::icloud::classify;
use crate::quota::Budget;

/// Retries for one call.
const ATTEMPTS: u32 = 3;
/// Times a change is made anew when another app changed the event meanwhile.
const ROUNDS: usize = 4;
/// What stands for the account's own calendar until its id is known.
const PRIMARY: &str = "primary";
/// Who made an object, as iCalendar has every app say.
const PRODUCT: &str = "-//Exo//Exo//EN";
/// The years a time zone is described for, from the one before the event.
const ZONE_YEARS: i16 = 12;
/// Reads no further into a rule's future than this, which is past any calendar shown.
const FAR_YEARS: i32 = 10;

/// An account's calendars.
pub(crate) struct ICloudCalendar {
    email: String,
    dav: Arc<Dav>,
    calls: Calls,
}

impl ICloudCalendar {
    /// The calendars at `dav` of account `email`, for a store in `dir`.
    pub fn new(
        email: String,
        dav: Arc<Dav>,
        backoff: Duration,
        debounce: Debounce,
        dir: &Path,
    ) -> Self {
        let budget = Budget::new("iCloud Calendar", None);
        Self {
            email,
            dav,
            calls: Calls::new("iCloud Calendar", backoff, budget, debounce, dir),
        }
    }

    async fn call<T, F>(&self, make: impl FnMut() -> F) -> Result<T, Failure>
    where
        F: Future<Output = Result<T, icloud::Error>>,
    {
        self.calls
            .retry(None, ATTEMPTS, make, |_| 1, classify)
            .await
    }

    async fn me(&self) -> Result<Me> {
        let home = self.call(|| self.dav.home()).await?;
        Ok(Me::new(&self.email, &home))
    }

    async fn collections(&self) -> Result<Vec<Collection>> {
        Ok(self.call(|| self.dav.collections()).await?)
    }

    /// Where calendar `id` is.
    async fn place(&self, id: &str) -> Result<Url> {
        if id == PRIMARY || id.eq_ignore_ascii_case(&self.email) {
            let collections = self.collections().await?;
            let primary = primary(&collections).ok_or(Error::Unsupported("Calendar"))?;
            return Ok(collections[primary].url.clone());
        }
        let home = self.call(|| self.dav.home()).await?;
        let mut url = home
            .folders
            .first()
            .cloned()
            .ok_or(Error::Unsupported("Calendar"))?;
        url.set_path(id);
        Ok(url)
    }

    /// The instances of `calendar`'s events that overlap `from` to `to`. Times without a zone,
    /// and all-day events, are in `tz`.
    async fn read(
        &self,
        calendar: &str,
        from: Timestamp,
        to: Timestamp,
        tz: &TimeZone,
    ) -> Result<Vec<CalendarEvent>> {
        let url = self.place(calendar).await?;
        let me = self.me().await?;
        // Apple's all-day events are in UTC here, so a day more on either side has them all.
        let day = SignedDuration::from_hours(24);
        let wide_from = from.saturating_sub(day).unwrap_or(from);
        let wide_to = to.saturating_add(day).unwrap_or(to);
        let files = self
            .call(|| self.dav.events(&url, wide_from, wide_to))
            .await?;
        Ok(files
            .iter()
            .filter_map(Object::read)
            .flat_map(|object| object.between(from, to, tz, &me))
            .collect())
    }

    /// The object of event `id` in the calendar at `calendar`, and its version.
    async fn object(&self, calendar: &Url, id: &str) -> Result<(Object, Resource)> {
        let url = file(calendar, id);
        let resource = self.call(|| self.dav.file(&url)).await?;
        let object = Object::read(&resource).ok_or(Error::EventCancelled)?;
        Ok((object, resource))
    }

    /// Changes event `id`, which can be an instance's, with `edit`, and returns what `edit` does.
    /// It's made anew on what another app wrote meanwhile. An object left with no event in it is
    /// deleted.
    async fn change<T>(
        &self,
        calendar: &str,
        id: &str,
        mut edit: impl FnMut(&mut Object, Option<&str>) -> Result<T>,
    ) -> Result<T> {
        let calendar = self.place(calendar).await?;
        let (base, instance) = split_id(id);
        let mut written: Option<(String, T)> = None;
        for _ in 0..ROUNDS {
            let (mut object, resource) = self.object(&calendar, base).await?;
            // The answer to a write can be lost, and then the write is refused as being of an
            // old version.
            if let Some((stamp, done)) = written.take()
                && object.stamp().as_deref() == Some(stamp.as_str())
            {
                return Ok(done);
            }
            let before = object.calendar.clone();
            let done = edit(&mut object, instance)?;
            if object.calendar == before {
                return Ok(done);
            }
            let result = if object.events().next().is_none() {
                self.call(|| self.dav.delete(&resource.url, true)).await
            } else {
                object.describe_zones();
                let data = object.calendar.to_string();
                let version = resource.etag.as_deref().unwrap_or("*");
                self.call(|| self.dav.put(&resource.url, &data, Some(version)))
                    .await
            };
            match result {
                Ok(()) => return Ok(done),
                Err(failure) if has_status(&failure, 412) => {
                    written = object.stamp().map(|stamp| (stamp, done));
                }
                Err(failure) => return Err(failure.into()),
            }
        }
        Err(Failure::Transient(
            icloud::Error::Protocol("another app keeps changing the event".to_owned()).into(),
        )
        .into())
    }

    /// Adds `event` to the calendar at `calendar`, unless it's there from a try whose answer was
    /// lost.
    async fn add(&self, calendar: &Url, event: &CalendarEvent) -> Result<CalendarEvent> {
        let me = self.me().await?;
        let id = event.id.clone().unwrap_or_else(fresh_event_id);
        let object = Object::new(&id, event, &me);
        let data = object.calendar.to_string();
        let url = file(calendar, &id);
        match self.call(|| self.dav.put(&url, &data, None)).await {
            Ok(()) => Ok(object.whole(&me)),
            Err(failure) if has_status(&failure, 412) => {
                Ok(self.object(calendar, &id).await?.0.whole(&me))
            }
            Err(failure) => Err(failure.into()),
        }
    }

    /// The event that `invite` invites to, with the calendar it's in, among those the account
    /// can write to. Asking iCloud for an event by its `UID` doesn't work, so it's looked for by
    /// the name iCloud gives an invitation's file, and at the invitation's time.
    async fn invited(&self, calendar: &Url, uid: &str, invite: &CalendarEvent) -> Result<Found> {
        let mut places = vec![calendar.clone()];
        places.extend(
            self.collections()
                .await?
                .into_iter()
                .filter(|other| other.writable && other.url.path() != calendar.path())
                .map(|other| other.url),
        );
        let tz = TimeZone::system();
        let at = |time: &Option<EventTime>| time.as_ref().and_then(|time| time.timestamp(&tz));
        let day = SignedDuration::from_hours(24);
        let window = at(&invite.start).map(|start| {
            let end = at(&invite.end).unwrap_or(start).max(start);
            let after = end.saturating_add(day).unwrap_or(end);
            (start.saturating_sub(day).unwrap_or(start), after)
        });
        for place in places {
            match self.object(&place, &encoded(uid)).await {
                Ok((object, _)) if object.uid().as_deref() == Some(uid) => {
                    return Ok(Some((place, object)));
                }
                Ok(_) | Err(Error::EventCancelled) => {}
                Err(Error::ICloud(error)) if error.status().is_some() => {}
                Err(error) => return Err(error),
            }
            let Some((from, to)) = window else { continue };
            let files = self.call(|| self.dav.events(&place, from, to)).await?;
            if let Some(object) = files
                .iter()
                .filter_map(Object::read)
                .find(|object| object.uid().as_deref() == Some(uid))
            {
                return Ok(Some((place, object)));
            }
        }
        Ok(None)
    }
}

/// An event found in a calendar.
type Found = Option<(Url, Object)>;

impl CalendarProvider for ICloudCalendar {
    fn kind(&self) -> CalendarProviderKind {
        CalendarProviderKind::ICloud
    }

    fn email(&self) -> &str {
        &self.email
    }

    fn list_calendars(&self) -> BoxFuture<'_, Result<Vec<Calendar>>> {
        Box::pin(async move {
            let collections = self.collections().await?;
            let primary = primary(&collections);
            Ok(collections
                .into_iter()
                .enumerate()
                .map(|(at, collection)| calendar(collection, primary == Some(at)))
                .collect())
        })
    }

    fn sync_window<'a>(
        &'a self,
        calendar_id: &'a str,
        from: Timestamp,
        to: Timestamp,
        tz: &'a TimeZone,
    ) -> BoxFuture<'a, Result<WindowSync>> {
        Box::pin(async move {
            Ok(WindowSync {
                events: WindowEvents::Replace(self.read(calendar_id, from, to, tz).await?),
                on_commit: None,
            })
        })
    }

    fn list_events<'a>(
        &'a self,
        calendar_id: &'a str,
        from: Timestamp,
        to: Timestamp,
        tz: &'a TimeZone,
    ) -> BoxFuture<'a, Result<Vec<CalendarEvent>>> {
        Box::pin(self.read(calendar_id, from, to, tz))
    }

    fn series_recurrence<'a>(
        &'a self,
        calendar_id: &'a str,
        series_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Recurrence>>> {
        Box::pin(async move {
            let calendar = self.place(calendar_id).await?;
            let me = self.me().await?;
            let (object, _) = self.object(&calendar, series_id).await?;
            Ok(object.whole(&me).recurrence)
        })
    }

    fn create_event<'a>(
        &'a self,
        calendar_id: &'a str,
        event: &'a CalendarEvent,
        _notify: bool,
    ) -> BoxFuture<'a, Result<CalendarEvent>> {
        Box::pin(async move {
            let calendar = self.place(calendar_id).await?;
            self.add(&calendar, event).await
        })
    }

    fn patch_event<'a>(
        &'a self,
        calendar_id: &'a str,
        event_id: &'a str,
        patch: &'a EventPatch,
        shift: Option<(SignedDuration, SignedDuration)>,
        _notify: bool,
    ) -> BoxFuture<'a, Result<CalendarEvent>> {
        Box::pin(async move {
            let me = self.me().await?;
            self.change(calendar_id, event_id, |object, instance| {
                if let Some(instance) = instance {
                    let event = object.instance(instance).ok_or(Error::EventCancelled)?;
                    apply(event, patch, &me);
                    bump(event);
                    let event = event.clone();
                    return Ok(object.event(&event, &me));
                }
                let whole = object.whole(&me);
                let mut patch = patch.clone();
                if let Some(shift) = shift {
                    apply_shift(&mut patch, &whole, shift);
                }
                object.patch_all(&patch, &me);
                Ok(object.whole(&me))
            })
            .await
        })
    }

    fn delete_event<'a>(
        &'a self,
        calendar_id: &'a str,
        event_id: &'a str,
        notify: bool,
        _comment: Option<&'a str>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (base, instance) = split_id(event_id);
            let result = if instance.is_some() {
                self.change(calendar_id, event_id, |object, instance| {
                    object.leave_out(instance.unwrap_or_default());
                    Ok(())
                })
                .await
            } else {
                let url = file(&self.place(calendar_id).await?, base);
                self.call(|| self.dav.delete(&url, notify))
                    .await
                    .map_err(Error::from)
            };
            match result {
                // It went with an attempt whose answer was lost, or another app deleted it.
                Err(Error::ICloud(error)) if matches!(error.status(), Some(404 | 410)) => Ok(()),
                other => other,
            }
        })
    }

    fn respond<'a>(
        &'a self,
        calendar_id: &'a str,
        event: &'a CalendarEvent,
        status: RsvpStatus,
        all: bool,
    ) -> BoxFuture<'a, Result<Option<CalendarEvent>>> {
        Box::pin(async move {
            let me = self.me().await?;
            let series = event.recurring_event_id.as_deref().filter(|_| all);
            let id = series.or(event.id.as_deref()).unwrap_or_default();
            self.change(calendar_id, id, |object, instance| {
                let Some(instance) = instance else {
                    object.answer(status, &me);
                    let whole = object.whole(&me);
                    return Ok((!whole.is_series_master()).then_some(whole));
                };
                let event = object.instance(instance).ok_or(Error::EventCancelled)?;
                answer(event, status, &me);
                let event = event.clone();
                Ok(Some(object.event(&event, &me)))
            })
            .await
        })
    }

    fn respond_to_invite<'a>(
        &'a self,
        calendar_id: &'a str,
        invite: &'a CalendarEvent,
        status: RsvpStatus,
        _links: Option<&'a InviteLinks>,
    ) -> BoxFuture<'a, Result<Option<CalendarEvent>>> {
        Box::pin(async move {
            let uid = invite.trimmed_uid().ok_or(Error::EventCancelled)?;
            let me = self.me().await?;
            let calendar = self.place(calendar_id).await?;
            if let Some((place, object)) = self.invited(&calendar, uid, invite).await? {
                let event = object.whole(&me);
                if event.status == EventStatus::Cancelled {
                    return Err(Error::EventCancelled);
                }
                if !invite.invites_to(&event) {
                    return Err(Error::InviteMismatch);
                }
                self.change(place.path(), &object.id, |object, _| {
                    object.answer(status, &me);
                    Ok(())
                })
                .await?;
                return Ok(None);
            }
            // Mail keeps an invitation off the calendar until it's answered.
            let mut event = CalendarEvent {
                id: Some(encoded(uid)),
                ..invite.clone()
            };
            if !event
                .attendees
                .iter()
                .any(|guest| me.is(guest.email.as_deref()))
            {
                event.attendees.push(EventAttendee {
                    email: Some(self.email.clone()),
                    ..EventAttendee::default()
                });
            }
            for guest in &mut event.attendees {
                if me.is(guest.email.as_deref()) {
                    guest.is_self = true;
                    guest.response_status = status;
                }
            }
            self.add(&calendar, &event).await.map(Some)
        })
    }

    fn truncate_series<'a>(
        &'a self,
        calendar_id: &'a str,
        series_id: &'a str,
        from: Cut,
        _notify: bool,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let me = self.me().await?;
            self.change(calendar_id, series_id, |object, _| {
                let whole = object.whole(&me);
                if whole.start.as_ref().is_none_or(|first| !from.keeps(first)) {
                    object.clear();
                    return Ok(true);
                }
                object.end_before(from);
                Ok(false)
            })
            .await
        })
    }

    fn split_series<'a>(
        &'a self,
        calendar_id: &'a str,
        series_id: &'a str,
        from: Cut,
        patch: &'a EventPatch,
        start: &'a EventTime,
        end: &'a EventTime,
        _notify: bool,
    ) -> BoxFuture<'a, Result<CalendarEvent>> {
        Box::pin(async move {
            let me = self.me().await?;
            let calendar = self.place(calendar_id).await?;
            let master = self.object(&calendar, series_id).await?.0.whole(&me);
            let new_start = patch.start.clone().unwrap_or_else(|| start.clone());
            let new_end = patch.end.clone().unwrap_or_else(|| end.clone());
            if master
                .start
                .as_ref()
                .is_none_or(|first| !from.keeps(first) || first == &new_start)
            {
                // From the first instance, the series itself changes.
                let mut patch = EventPatch {
                    id: None,
                    start: Some(new_start.clone()),
                    end: Some(new_end),
                    ..patch.clone()
                };
                retime_until_if_toggled(&master, &new_start, &mut patch);
                return self
                    .change(calendar_id, series_id, |object, _| {
                        object.patch_all(&patch, &me);
                        Ok(object.whole(&me))
                    })
                    .await;
            }
            // The new series goes in first, so that a try after one that got halfway finds it
            // rather than make it from the series it already cut short.
            let created = self
                .add(
                    &calendar,
                    &remainder(&master, patch, new_start, new_end, from),
                )
                .await?;
            self.change(calendar_id, series_id, |object, _| {
                object.end_before(from);
                Ok(())
            })
            .await?;
            Ok(created)
        })
    }

    fn free_busy<'a>(
        &'a self,
        calendar_ids: &'a [String],
        from: Timestamp,
        to: Timestamp,
    ) -> BoxFuture<'a, Result<FreeBusyResults>> {
        Box::pin(async move {
            let me = self.me().await?;
            let mut results = Vec::with_capacity(calendar_ids.len());
            for id in calendar_ids {
                // iCloud says nothing of anyone else's time.
                let own = id == PRIMARY || id.starts_with('/') || me.is(Some(id));
                let busy = if own {
                    let calendar = if id.starts_with('/') { id } else { PRIMARY };
                    let events = self.read(calendar, from, to, &TimeZone::system()).await?;
                    Some(events.iter().filter_map(busy).collect())
                } else {
                    None
                };
                results.push((id.clone(), busy));
            }
            Ok(results)
        })
    }

    fn attendee_events<'a>(
        &'a self,
        guest_email: &'a str,
        from: Timestamp,
        to: Timestamp,
    ) -> BoxFuture<'a, Result<Option<Vec<CalendarEvent>>>> {
        Box::pin(async move {
            if !self.me().await?.is(Some(guest_email)) {
                return Ok(None);
            }
            self.read(PRIMARY, from, to, &TimeZone::system())
                .await
                .map(Some)
        })
    }
}

/// Which of `collections` is the account's own calendar: where iCloud puts what's new, else the
/// first of its own that it can write to.
fn primary(collections: &[Collection]) -> Option<usize> {
    let own = |collection: &&Collection| collection.writable && collection.sharing == Sharing::Own;
    let find = |wanted: &dyn Fn(&&Collection) -> bool| {
        collections
            .iter()
            .position(|collection| wanted(&collection))
    };
    find(&|collection| collection.default)
        .or_else(|| find(&own))
        .or_else(|| (!collections.is_empty()).then_some(0))
}

fn calendar(collection: Collection, primary: bool) -> Calendar {
    let access_role = match (collection.sharing, collection.writable) {
        (Sharing::Own, true) => AccessRole::Owner,
        (Sharing::Guest, true) => AccessRole::Writer,
        (_, false) => AccessRole::Reader,
    };
    Calendar {
        id: collection.url.path().to_owned(),
        summary: collection.name.unwrap_or_else(|| "Calendar".to_owned()),
        primary,
        access_role,
        can_view_private_items: true,
        background_color: collection.color,
        selected: true,
        provider: CalendarProviderKind::ICloud,
        ..Calendar::default()
    }
}

/// When `event` keeps its calendar's owner busy, if it does.
fn busy(event: &CalendarEvent) -> Option<FreeBusySlot> {
    let declined = event.my_rsvp("") == Some(RsvpStatus::Declined);
    if declined || event.show_as == ShowAs::Free || event.status == EventStatus::Cancelled {
        return None;
    }
    let tz = TimeZone::system();
    Some(FreeBusySlot {
        start: event.start.as_ref()?.timestamp(&tz)?,
        end: event.end.as_ref()?.timestamp(&tz)?,
        status: event.show_as,
    })
}

fn has_status(failure: &Failure, status: u16) -> bool {
    matches!(failure, Failure::Permanent(error) if error.status() == Some(status))
}

/// Where event `id` of the calendar at `calendar` is.
fn file(calendar: &Url, id: &str) -> Url {
    let mut url = calendar.clone();
    url.set_path(&format!(
        "{}/{id}.ics",
        calendar.path().trim_end_matches('/')
    ));
    url
}

/// `uid` as an event's id, which goes in an address.
fn encoded(uid: &str) -> String {
    let mut id = String::with_capacity(uid.len());
    for byte in uid.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~@".contains(&byte) {
            id.push(char::from(byte));
        } else {
            id.push_str(&format!("%{byte:02X}"));
        }
    }
    id
}

/// The id of the event an instance's id is of, and when the instance was to start.
fn split_id(id: &str) -> (&str, Option<&str>) {
    let Some((base, start)) = id.rsplit_once('_') else {
        return (id, None);
    };
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    let is_start = match start.len() {
        8 => digits(start),
        16 => start.split_once('T').is_some_and(|(day, time)| {
            day.len() == 8 && digits(day) && time.strip_suffix('Z').is_some_and(digits)
        }),
        _ => false,
    };
    if is_start && !base.is_empty() {
        (base, Some(start))
    } else {
        (id, None)
    }
}

/// When `time` is, as instances' ids have it.
fn instance_key(time: &EventTime) -> String {
    match time {
        EventTime::AllDay(day) => day.strftime("%Y%m%d").to_string(),
        EventTime::Timed { at, .. } => at.strftime("%Y%m%dT%H%M%SZ").to_string(),
    }
}

/// Who the account is on its events.
struct Me {
    /// Its address there, which new events are organized as.
    email: String,
    addresses: Vec<String>,
    /// What events can name in place of an address.
    principal: String,
}

impl Me {
    fn new(email: &str, home: &Home) -> Self {
        let own = email.to_lowercase();
        let email = if home.addresses.is_empty() || home.addresses.contains(&own) {
            own.clone()
        } else {
            home.addresses[0].clone()
        };
        let mut addresses = home.addresses.clone();
        addresses.push(own);
        Self {
            email,
            addresses,
            principal: home.principal.path().trim_end_matches('/').to_owned(),
        }
    }

    fn is(&self, email: Option<&str>) -> bool {
        email.is_some_and(|email| self.addresses.contains(&email.trim().to_lowercase()))
    }

    /// Whether `property` (`ATTENDEE`, `ORGANIZER`) is the account.
    fn is_named(&self, property: &Property) -> bool {
        self.is(address(property).as_deref())
            || property.value.trim_end_matches('/') == self.principal
    }
}

/// A person's address on an event: a `mailto:`, or beside whatever names them on Apple's
/// servers.
fn address(property: &Property) -> Option<String> {
    let value = property.value.trim();
    let mailto = value
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("mailto:"));
    let address = if mailto {
        value[7..].trim()
    } else {
        property.param("EMAIL")?.trim()
    };
    (!address.is_empty()).then(|| address.to_owned())
}

/// An event's file.
struct Object {
    /// The file's name without `.ics`, which is the event's id.
    id: String,
    calendar: Component,
}

impl Object {
    /// What's in `file`, or `None` when it has no event.
    fn read(file: &Resource) -> Option<Self> {
        let name = file.url.path_segments()?.next_back()?;
        let object = Self {
            id: name.strip_suffix(".ics").unwrap_or(name).to_owned(),
            calendar: Component::parse(&file.data)
                .into_iter()
                .find(|component| component.name == "VCALENDAR")?,
        };
        object.events().next()?;
        Some(object)
    }

    /// The object of new event `event`, which the account organizes unless it says who does.
    fn new(id: &str, event: &CalendarEvent, me: &Me) -> Self {
        let mut component = Component::new("VEVENT");
        let uid = event.trimmed_uid().unwrap_or(id);
        component.set(Property::of_text("UID", uid));
        let now = stamp(Timestamp::now());
        for name in ["DTSTAMP", "CREATED", "LAST-MODIFIED"] {
            component.set(Property::new(name, now.clone()));
        }
        component.set(Property::new("SEQUENCE", "0"));
        if let Some(organizer) = &event.organizer
            && let Some(email) = organizer
                .email
                .as_deref()
                .filter(|email| !me.is(Some(email)))
        {
            component.set(person(
                "ORGANIZER",
                email,
                organizer.display_name.as_deref(),
            ));
        }
        match event.status {
            EventStatus::Confirmed => {}
            EventStatus::Tentative => component.set(Property::new("STATUS", "TENTATIVE")),
            EventStatus::Cancelled => component.set(Property::new("STATUS", "CANCELLED")),
        }
        let patch = EventPatch {
            summary: event.summary.clone(),
            start: event.start.clone(),
            end: event.end.clone(),
            location: event.location.clone(),
            description: event.description.clone(),
            attendees: (!event.attendees.is_empty()).then(|| event.attendees.clone()),
            recurrence: event.recurrence.clone().map(Some),
            raw_recurrence: (!event.raw_recurrence.is_empty())
                .then(|| event.raw_recurrence.clone()),
            show_as: (event.show_as != ShowAs::Busy).then_some(event.show_as),
            visibility: (event.visibility != Visibility::Default).then_some(event.visibility),
            reminders: Some(event.reminders.clone()),
            ..EventPatch::default()
        };
        apply(&mut component, &patch, me);
        let mut calendar = Component::new("VCALENDAR");
        calendar.set(Property::new("VERSION", "2.0"));
        calendar.set(Property::new("PRODID", PRODUCT));
        calendar.components.push(component);
        let mut object = Self {
            id: id.to_owned(),
            calendar,
        };
        object.describe_zones();
        object
    }

    fn events(&self) -> impl Iterator<Item = &Component> {
        self.calendar
            .components
            .iter()
            .filter(|component| component.name == "VEVENT")
    }

    fn events_mut(&mut self) -> impl Iterator<Item = &mut Component> {
        self.calendar
            .components
            .iter_mut()
            .filter(|component| component.name == "VEVENT")
    }

    /// The event itself, rather than an instance that differs. An object can have only such
    /// instances, when the account was invited to those alone.
    fn master(&self) -> Option<&Component> {
        self.events()
            .find(|event| event.get("RECURRENCE-ID").is_none())
    }

    fn master_mut(&mut self) -> Option<&mut Component> {
        self.events_mut()
            .find(|event| event.get("RECURRENCE-ID").is_none())
    }

    fn uid(&self) -> Option<String> {
        let uid = self.events().next()?.get("UID")?.text();
        Some(uid.trim().to_owned())
    }

    /// When and how often the object was last changed, as its events have it.
    fn stamp(&self) -> Option<String> {
        self.events()
            .map(|event| {
                let value = |name| event.get(name).map_or("", |line| line.value.as_str());
                format!(
                    "{} {} {}",
                    value("LAST-MODIFIED"),
                    value("SEQUENCE"),
                    value("X-EXO-CHANGE")
                )
            })
            .max()
    }

    /// The time of `property`. One without a zone is in `floating`.
    fn time_in(&self, property: &Property, floating: &TimeZone) -> Option<EventTime> {
        let value = property.value.trim();
        if property.param("VALUE") == Some("DATE") || value.len() == 8 {
            let day = jiff::civil::Date::strptime("%Y%m%d", value.get(..8)?).ok()?;
            return Some(EventTime::AllDay(day));
        }
        if let Some(utc) = value.strip_suffix('Z') {
            let at = DateTime::strptime("%Y%m%dT%H%M%S", utc).ok()?;
            let at = at.to_zoned(TimeZone::UTC).ok()?.timestamp();
            return Some(EventTime::timed(at, None));
        }
        let zone = match property.param("TZID") {
            Some(id) => self.zone(id),
            None => floating.clone(),
        };
        let at = DateTime::strptime("%Y%m%dT%H%M%S", value).ok()?;
        let at = at.to_zoned(zone).ok()?;
        Some(EventTime::from_zoned(&at, false))
    }

    fn time(&self, property: &Property) -> Option<EventTime> {
        self.time_in(property, &TimeZone::system())
    }

    /// Time zone `id`, by its name, by what the object's `VTIMEZONE` calls it, or by the offset
    /// that has for it.
    fn zone(&self, id: &str) -> TimeZone {
        // Some apps put a prefix of theirs before the name.
        let tail = |id: &str| {
            let at = id.rmatch_indices('/').nth(1)?.0;
            gmail::ics::resolve_timezone(&id[at + 1..])
        };
        if let Some(zone) = gmail::ics::resolve_timezone(id).or_else(|| tail(id)) {
            return zone;
        }
        let described = self
            .calendar
            .components
            .iter()
            .filter(|component| component.name == "VTIMEZONE")
            .find(|zone| zone.get("TZID").is_some_and(|name| name.text() == id));
        described
            .and_then(|zone| {
                zone.get("X-LIC-LOCATION")
                    .and_then(|name| gmail::ics::resolve_timezone(&name.text()))
                    .or_else(|| {
                        let standard = zone
                            .components
                            .iter()
                            .find(|part| part.name == "STANDARD")
                            .or(zone.components.first())?;
                        offset(&standard.get("TZOFFSETTO")?.value)
                    })
            })
            .unwrap_or(TimeZone::UTC)
    }

    /// When `event` starts and ends. All-day events end the day after their last.
    fn span(&self, event: &Component, floating: &TimeZone) -> Option<(EventTime, EventTime)> {
        let start = self.time_in(event.get("DTSTART")?, floating)?;
        let end = event
            .get("DTEND")
            .and_then(|end| self.time_in(end, floating))
            .or_else(|| {
                let lasts: Span = event.get("DURATION")?.value.trim().parse().ok()?;
                after(&start, lasts)
            })
            .or_else(|| match &start {
                EventTime::AllDay(day) => Some(EventTime::AllDay(day.tomorrow().ok()?)),
                timed => Some(timed.clone()),
            })?;
        Some((start, end))
    }

    /// The instances of the event that overlap `from` to `to`, where days are `tz`'s.
    fn between(
        &self,
        from: Timestamp,
        to: Timestamp,
        tz: &TimeZone,
        me: &Me,
    ) -> Vec<CalendarEvent> {
        let mut found = Vec::new();
        let overlaps = |event: &CalendarEvent| {
            let at = |time: &Option<EventTime>| time.as_ref().and_then(|time| time.timestamp(tz));
            at(&event.start).is_some_and(|start| {
                let end = at(&event.end).unwrap_or(start);
                start < to && (end > from || start >= from)
            })
        };
        let mut apart = Vec::new();
        for event in self.events() {
            if let Some(original) = self.original(event, tz) {
                apart.push(instance_key(&original));
                found.push(self.event_in(event, tz, me));
            }
        }
        if let Some(master) = self.master()
            && let Some((start, end)) = self.span(master, tz)
        {
            let whole = self.event_in(master, tz, me);
            let lines = recurrence_lines(master);
            if lines.is_empty() {
                found.push(whole);
            } else if let Some(first) = start.own_zoned(tz) {
                let all_day = start.is_all_day();
                for at in rules::starts(&lines, &first, all_day, to) {
                    let original = again(&start, &at);
                    let key = instance_key(&original);
                    if apart.contains(&key) {
                        continue;
                    }
                    found.push(CalendarEvent {
                        id: Some(format!("{}_{key}", self.id)),
                        recurring_event_id: Some(self.id.clone()),
                        end: moved(&start, &end, &original),
                        start: Some(original.clone()),
                        original_start: Some(original),
                        recurrence: None,
                        raw_recurrence: Vec::new(),
                        ..whole.clone()
                    });
                }
            }
        }
        found.retain(overlaps);
        found
    }

    /// When an instance that differs was to start, or `None` for the event itself.
    fn original(&self, event: &Component, floating: &TimeZone) -> Option<EventTime> {
        self.time_in(event.get("RECURRENCE-ID")?, floating)
    }

    /// The event itself. For an object that has only instances, it's the first of them.
    fn whole(&self, me: &Me) -> CalendarEvent {
        self.master()
            .or(self.events().next())
            .map(|event| self.event(event, me))
            .unwrap_or_default()
    }

    fn event(&self, event: &Component, me: &Me) -> CalendarEvent {
        self.event_in(event, &TimeZone::system(), me)
    }

    /// `event` as the store has it.
    fn event_in(&self, event: &Component, tz: &TimeZone, me: &Me) -> CalendarEvent {
        let text = |name: &str| {
            event
                .get(name)
                .map(Property::text)
                .filter(|text| !text.trim().is_empty())
        };
        let word = |name: &str| event.get(name).map(|line| line.value.trim().to_uppercase());
        let original = self.original(event, tz);
        let (start, end) = match self.span(event, tz) {
            Some((start, end)) => (Some(start), Some(end)),
            None => (None, None),
        };
        let organizer = event.get("ORGANIZER").map(|line| EventPerson {
            email: address(line),
            display_name: line.param("CN").map(str::to_owned),
            is_self: me.is_named(line),
        });
        let attendees: Vec<EventAttendee> = event
            .all("ATTENDEE")
            .map(|line| guest(line, organizer.as_ref(), me))
            .collect();
        let raw_recurrence = recurrence_lines(event);
        let recurrence = start
            .as_ref()
            .and_then(|start| start.own_zoned(tz))
            .filter(|_| !raw_recurrence.is_empty())
            .and_then(|first| {
                // Leaving days out doesn't change how it repeats.
                let rules: Vec<String> = raw_recurrence
                    .iter()
                    .filter(|line| !line.starts_with("EXDATE"))
                    .cloned()
                    .collect();
                Recurrence::from_rules(&rules, first.time_zone())
            });
        let (id, series) = match &original {
            Some(original) => (
                format!("{}_{}", self.id, instance_key(original)),
                Some(self.id.clone()),
            ),
            None => (self.id.clone(), None),
        };
        CalendarEvent {
            id: Some(id),
            provider: CalendarProviderKind::ICloud,
            status: match word("STATUS").as_deref() {
                Some("TENTATIVE") => EventStatus::Tentative,
                Some("CANCELLED") => EventStatus::Cancelled,
                _ => EventStatus::Confirmed,
            },
            summary: text("SUMMARY"),
            description: text("DESCRIPTION"),
            location: text("LOCATION"),
            creator: organizer.clone(),
            organizer,
            attendees,
            recurring_event_id: series,
            original_start: original,
            recurrence,
            raw_recurrence,
            ical_uid: text("UID"),
            conference: conference(event),
            visibility: match word("CLASS").as_deref() {
                Some("PRIVATE") => Visibility::Private,
                Some("CONFIDENTIAL") => Visibility::Confidential,
                _ => Visibility::Default,
            },
            show_as: if word("TRANSP").as_deref() == Some("TRANSPARENT") {
                ShowAs::Free
            } else {
                ShowAs::Busy
            },
            reminders: reminders(event, start.as_ref()),
            start,
            end,
            ..CalendarEvent::default()
        }
    }

    /// The instance that was to start at `key`, made to differ from the series if it doesn't
    /// yet, or `None` when the series has no such instance.
    fn instance(&mut self, key: &str) -> Option<&mut Component> {
        let floating = TimeZone::system();
        let known = self.calendar.components.iter().position(|event| {
            event.name == "VEVENT"
                && self
                    .original(event, &floating)
                    .is_some_and(|original| instance_key(&original) == key)
        });
        if let Some(at) = known {
            return self.calendar.components.get_mut(at);
        }
        let master = self.master()?;
        let (start, end) = self.span(master, &floating)?;
        let original = self
            .starts(&floating)
            .into_iter()
            .find(|start| instance_key(start) == key)?;
        let mut event = master.clone();
        for name in ["RRULE", "RDATE", "EXDATE", "EXRULE", "DURATION"] {
            event.remove(name);
        }
        let end = moved(&start, &end, &original)?;
        event.set(time_line("RECURRENCE-ID", &original));
        event.set(time_line("DTSTART", &original));
        event.set(time_line("DTEND", &end));
        self.calendar.components.push(event);
        self.calendar.components.last_mut()
    }

    /// Every start of the series that anyone could be shown.
    fn starts(&self, floating: &TimeZone) -> Vec<EventTime> {
        let Some(master) = self.master() else {
            return Vec::new();
        };
        let Some((start, _)) = self.span(master, floating) else {
            return Vec::new();
        };
        let Some(first) = start.own_zoned(floating) else {
            return Vec::new();
        };
        let now = Zoned::now();
        let end = now
            .max(first.clone())
            .saturating_add(FAR_YEARS.years())
            .timestamp();
        rules::starts(&recurrence_lines(master), &first, start.is_all_day(), end)
            .iter()
            .map(|at| again(&start, at))
            .collect()
    }

    /// Changes the event as `patch` says, and its instances that differ with it: they move along,
    /// and have what they still had in common with it changed too.
    fn patch_all(&mut self, patch: &EventPatch, me: &Me) {
        let floating = TimeZone::system();
        let Some(master) = self.master() else {
            // The account has only instances of it.
            for event in self.events_mut() {
                apply(event, patch, me);
                bump(event);
            }
            return;
        };
        let before = master.clone();
        let first = self.span(master, &floating).map(|(start, _)| start);
        let Some(master) = self.master_mut() else {
            return;
        };
        apply(master, patch, me);
        bump(master);
        let after = master.clone();
        let now_first = self.span(&after, &floating).map(|(start, _)| start);
        if let (Some(first), Some(now_first)) = (&first, &now_first)
            && first != now_first
        {
            self.follow(first, now_first);
        }

        let mut names: Vec<&str> = after
            .properties
            .iter()
            .chain(&before.properties)
            .map(|property| property.name.as_str())
            .filter(|name| {
                !matches!(
                    *name,
                    "UID"
                        | "DTSTART"
                        | "DTEND"
                        | "DURATION"
                        | "RRULE"
                        | "RDATE"
                        | "EXDATE"
                        | "EXRULE"
                        | "SEQUENCE"
                        | "DTSTAMP"
                        | "CREATED"
                        | "LAST-MODIFIED"
                        | "X-EXO-CHANGE"
                )
            })
            .collect();
        names.sort_unstable();
        names.dedup();
        let lines =
            |event: &Component, name: &str| -> Vec<Property> { event.all(name).cloned().collect() };
        for event in self.events_mut() {
            if event.get("RECURRENCE-ID").is_none() {
                continue;
            }
            for name in &names {
                let new = lines(&after, name);
                if lines(&before, name) != new && lines(event, name) == lines(&before, name) {
                    event.remove(name);
                    event.properties.extend(new);
                }
            }
            if event.components == before.components {
                event.components.clone_from(&after.components);
            }
        }
        // Those that no longer are instances of it go.
        let starts: Vec<String> = self.starts(&floating).iter().map(instance_key).collect();
        let kept: Vec<bool> = self
            .calendar
            .components
            .iter()
            .map(|event| {
                self.original(event, &floating)
                    .is_none_or(|original| starts.contains(&instance_key(&original)))
            })
            .collect();
        let mut kept = kept.into_iter();
        self.calendar
            .components
            .retain(|_| kept.next().unwrap_or(true));
    }

    /// Moves the instances that differ, and the days left out, by as much as the series' first
    /// start moved from `first` to `now_first`.
    fn follow(&mut self, first: &EventTime, now_first: &EventTime) {
        let floating = TimeZone::system();
        let (Some(from), Some(to)) = (first.civil(&floating), now_first.civil(&floating)) else {
            return;
        };
        let by = to.duration_since(from);
        let shift = |time: EventTime| {
            time.shift_wall_clock(by, Some(now_first.is_all_day()), now_first.time_zone())
        };
        let mut components = self.calendar.components.clone();
        for event in components.iter_mut().filter(|part| part.name == "VEVENT") {
            if let Some(original) = self.original(event, &floating) {
                // One that was only renamed, say, still starts when it was to.
                let span = self.span(event, &floating);
                if let Some((start, end)) = span
                    && start == original
                    && let (Some(start), Some(end)) = (shift(start), shift(end))
                {
                    event.remove("DURATION");
                    event.set(time_line("DTSTART", &start));
                    event.set(time_line("DTEND", &end));
                }
                if let Some(original) = shift(original) {
                    event.set(time_line("RECURRENCE-ID", &original));
                }
                continue;
            }
            let without: Vec<Property> = event
                .all("EXDATE")
                .flat_map(|line| {
                    line.value.split(',').map(|value| Property {
                        value: value.to_owned(),
                        ..line.clone()
                    })
                })
                .filter_map(|line| Some(time_line("EXDATE", &shift(self.time(&line)?)?)))
                .collect();
            event.remove("EXDATE");
            event.properties.extend(without);
        }
        self.calendar.components = components;
    }

    /// Takes the instance that was to start at `key` out of the series.
    fn leave_out(&mut self, key: &str) {
        let floating = TimeZone::system();
        let original = self
            .starts(&floating)
            .into_iter()
            .find(|start| instance_key(start) == key);
        let kept: Vec<bool> = self
            .calendar
            .components
            .iter()
            .map(|event| {
                self.original(event, &floating)
                    .is_none_or(|original| instance_key(&original) != key)
            })
            .collect();
        let mut kept = kept.into_iter();
        self.calendar
            .components
            .retain(|_| kept.next().unwrap_or(true));
        if let Some(original) = original
            && let Some(master) = self.master_mut()
        {
            master.properties.push(time_line("EXDATE", &original));
            bump(master);
        }
        // A series with every instance left out is none.
        if self.master().is_some() && self.starts(&floating).is_empty() {
            self.clear();
        }
    }

    /// Ends the series before `from`.
    fn end_before(&mut self, from: Cut) {
        let floating = TimeZone::system();
        let gone = |object: &Self, line: &Property| {
            object
                .time_in(line, &floating)
                .is_some_and(|time| !from.keeps(&time))
        };
        let kept: Vec<bool> = self
            .calendar
            .components
            .iter()
            .map(|event| {
                event
                    .get("RECURRENCE-ID")
                    .is_none_or(|line| !gone(self, line))
            })
            .collect();
        let mut kept = kept.into_iter();
        self.calendar
            .components
            .retain(|_| kept.next().unwrap_or(true));
        if let Some(master) = self.master_mut() {
            let lines = ended(&recurrence_lines(master), from);
            set_recurrence(master, &lines);
            bump(master);
        }
    }

    /// Answers `status` for the account to the whole event.
    fn answer(&mut self, status: RsvpStatus, me: &Me) {
        for event in self.events_mut() {
            answer(event, status, me);
        }
    }

    /// Takes every event out.
    fn clear(&mut self) {
        self.calendar
            .components
            .retain(|component| component.name != "VEVENT");
    }

    /// Adds what the object's times name of time zones and it doesn't describe, as iCalendar
    /// asks.
    fn describe_zones(&mut self) {
        let mut missing: Vec<(String, i16)> = Vec::new();
        for event in self.events() {
            for line in &event.properties {
                let Some(id) = line.param("TZID") else {
                    continue;
                };
                let described = self.calendar.components.iter().any(|zone| {
                    zone.name == "VTIMEZONE"
                        && zone.get("TZID").is_some_and(|name| name.text() == id)
                });
                let year = line.value.get(..4).and_then(|year| year.parse().ok());
                let year = year.unwrap_or_else(|| Zoned::now().year());
                match missing.iter_mut().find(|(known, _)| known == id) {
                    Some((_, first)) => *first = year.min(*first),
                    None if !described => missing.push((id.to_owned(), year)),
                    None => {}
                }
            }
        }
        for (id, year) in missing {
            if let Some(zone) = gmail::ics::resolve_timezone(&id) {
                self.calendar
                    .components
                    .insert(0, describe(&id, &zone, year));
            }
        }
    }
}

/// `name;…` of time `time`: a date, a local time with its zone, or one in UTC.
fn time_line(name: &str, time: &EventTime) -> Property {
    match time {
        EventTime::AllDay(day) => {
            Property::new(name, day.strftime("%Y%m%d").to_string()).with("VALUE", "DATE")
        }
        EventTime::Timed { at, time_zone } => {
            let zone = time_zone
                .as_deref()
                .and_then(gmail::ics::resolve_timezone)
                .filter(|zone| *zone != TimeZone::UTC);
            match zone
                .as_ref()
                .and_then(|zone| Some((zone, zone.iana_name()?)))
            {
                Some((zone, id)) => {
                    let local = at.to_zoned(zone.clone());
                    Property::new(name, local.strftime("%Y%m%dT%H%M%S").to_string())
                        .with("TZID", id)
                }
                None => Property::new(name, stamp(*at)),
            }
        }
    }
}

fn stamp(at: Timestamp) -> String {
    at.strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// The start of an instance at `at` of a series whose first start is `start`.
fn again(start: &EventTime, at: &Zoned) -> EventTime {
    match start {
        EventTime::AllDay(_) => EventTime::AllDay(at.date()),
        EventTime::Timed { time_zone, .. } => EventTime::timed(at.timestamp(), time_zone.clone()),
    }
}

/// The end of an instance starting at `original` of a series that starts and ends first at
/// `start` and `end`.
fn moved(start: &EventTime, end: &EventTime, original: &EventTime) -> Option<EventTime> {
    match (start, end, original) {
        (EventTime::AllDay(start), EventTime::AllDay(end), EventTime::AllDay(original)) => {
            Some(EventTime::AllDay(original.checked_add(*end - *start).ok()?))
        }
        (
            EventTime::Timed { at: start, .. },
            EventTime::Timed { at: end, time_zone },
            EventTime::Timed { at, .. },
        ) => {
            let lasts = end.duration_since(*start);
            Some(EventTime::timed(
                at.checked_add(lasts).ok()?,
                time_zone.clone(),
            ))
        }
        _ => None,
    }
}

/// `start` and `lasts` later.
fn after(start: &EventTime, lasts: Span) -> Option<EventTime> {
    match start {
        EventTime::AllDay(day) => {
            let end = day.checked_add(lasts).ok()?;
            Some(EventTime::AllDay(end.max(day.tomorrow().ok()?)))
        }
        EventTime::Timed { time_zone, .. } => {
            let end = start.own_zoned(&TimeZone::UTC)?.checked_add(lasts).ok()?;
            Some(EventTime::timed(end.timestamp(), time_zone.clone()))
        }
    }
}

/// The fixed zone at `offset` (`-0530`).
fn offset(offset: &str) -> Option<TimeZone> {
    let offset = offset.trim();
    let (sign, digits) = match offset.split_at_checked(1)? {
        ("-", digits) => (-1, digits),
        ("+", digits) => (1, digits),
        _ => (1, offset),
    };
    let number = |at: usize| digits.get(at..at + 2)?.parse::<i32>().ok();
    let seconds = number(0)? * 3600 + number(2)? * 60 + number(4).unwrap_or(0);
    jiff::tz::Offset::from_seconds(sign * seconds)
        .ok()
        .map(TimeZone::fixed)
}

/// What describes `zone`, called `id`, from the year before `year`: when its clocks change, and
/// to what.
fn describe(id: &str, zone: &TimeZone, year: i16) -> Component {
    let from = jiff::civil::date(year.saturating_sub(1).clamp(1900, 9000), 1, 1);
    let start = from
        .to_zoned(TimeZone::UTC)
        .map_or(Timestamp::UNIX_EPOCH, |at| at.timestamp());
    let end = from.saturating_add(i32::from(ZONE_YEARS).years());
    let written = |offset: jiff::tz::Offset| {
        let seconds = offset.seconds();
        let sign = if seconds < 0 { '-' } else { '+' };
        let (hours, minutes) = (seconds.abs() / 3600, seconds.abs() / 60 % 60);
        format!("{sign}{hours:02}{minutes:02}")
    };
    let part = |dst: bool, from: &str, to: &str, name: &str, at: DateTime| {
        let mut part = Component::new(if dst { "DAYLIGHT" } else { "STANDARD" });
        part.set(Property::new("TZOFFSETFROM", from));
        part.set(Property::new("TZOFFSETTO", to));
        part.set(Property::of_text("TZNAME", name));
        part.set(Property::new(
            "DTSTART",
            at.strftime("%Y%m%dT%H%M%S").to_string(),
        ));
        part
    };
    let mut described = Component::new("VTIMEZONE");
    described.set(Property::of_text("TZID", id));
    let mut current = zone.to_offset_info(start);
    let mut now = written(current.offset());
    described.components.push(part(
        current.dst().is_dst(),
        &now,
        &now,
        current.abbreviation(),
        from.at(0, 0, 0, 0),
    ));
    for change in zone.following(start) {
        let local = change.timestamp().to_zoned(TimeZone::UTC).datetime();
        if local.date() >= end {
            break;
        }
        // A change is written at the time the clocks said until then.
        let before = current.offset().to_datetime(change.timestamp());
        let to = written(change.offset());
        let dst = change.dst().is_dst();
        let same = described.components.iter_mut().skip(1).find(|part| {
            let is = |name, value: &str| part.get(name).is_some_and(|line| line.value == value);
            part.name == if dst { "DAYLIGHT" } else { "STANDARD" }
                && is("TZOFFSETFROM", &now)
                && is("TZOFFSETTO", &to)
        });
        match same {
            Some(part) => part.properties.push(Property::new(
                "RDATE",
                before.strftime("%Y%m%dT%H%M%S").to_string(),
            )),
            None => {
                let part = part(dst, &now, &to, change.abbreviation(), before);
                described.components.push(part);
            }
        }
        now = to;
        current = zone.to_offset_info(change.timestamp());
    }
    described
}

/// `event`'s lines about how it repeats.
fn recurrence_lines(event: &Component) -> Vec<String> {
    event
        .properties
        .iter()
        .filter(|line| matches!(line.name.as_str(), "RRULE" | "RDATE" | "EXDATE"))
        .map(Property::line)
        .collect()
}

fn set_recurrence(event: &mut Component, lines: &[String]) {
    for name in ["RRULE", "RDATE", "EXDATE", "EXRULE"] {
        event.remove(name);
    }
    event.properties.extend(
        lines
            .iter()
            .filter_map(|line| Property::parse(line))
            .filter(|line| matches!(line.name.as_str(), "RRULE" | "RDATE" | "EXDATE")),
    );
}

/// Notes that `event` changed.
fn bump(event: &mut Component) {
    let sequence = event
        .get("SEQUENCE")
        .and_then(|line| line.value.trim().parse::<u32>().ok())
        .unwrap_or(0);
    event.set(Property::new("SEQUENCE", (sequence + 1).to_string()));
    let now = stamp(Timestamp::now());
    event.set(Property::new("DTSTAMP", now.clone()));
    event.set(Property::new("LAST-MODIFIED", now));
    event.set(Property::new("X-EXO-CHANGE", fresh_event_id()));
}

/// Sets the account's answer on `event`.
fn answer(event: &mut Component, status: RsvpStatus, me: &Me) {
    for line in &mut event.properties {
        if line.name == "ATTENDEE" && me.is_named(line) {
            line.set_param("PARTSTAT", part_stat(status));
            line.params.retain(|(name, _)| name != "RSVP");
        }
    }
    event.set(Property::new("X-EXO-CHANGE", fresh_event_id()));
}

/// Changes `event` as `patch` says, but for its version.
fn apply(event: &mut Component, patch: &EventPatch, me: &Me) {
    let mut set_text = |name: &str, text: &str| {
        if text.trim().is_empty() {
            event.remove(name);
        } else {
            event.set(Property::of_text(name, text));
        }
    };
    if let Some(summary) = &patch.summary {
        set_text("SUMMARY", summary);
    }
    if let Some(location) = &patch.location {
        set_text("LOCATION", location);
        // Where Apple has the old place on a map.
        event.remove("X-APPLE-STRUCTURED-LOCATION");
        event.remove("GEO");
    }
    if let Some(description) = &patch.description {
        let text = plain(description);
        if text.trim().is_empty() {
            event.remove("DESCRIPTION");
        } else {
            event.set(Property::of_text("DESCRIPTION", &text));
        }
    }
    if let Some(start) = &patch.start {
        event.set(time_line("DTSTART", start));
    }
    if let Some(end) = &patch.end {
        event.remove("DURATION");
        event.set(time_line("DTEND", end));
    }
    if let Some(lines) = &patch.raw_recurrence {
        set_recurrence(event, lines);
    } else if let Some(recurrence) = &patch.recurrence {
        let start = event.get("DTSTART").and_then(|line| {
            let object = Object {
                id: String::new(),
                calendar: Component::new("VCALENDAR"),
            };
            let time = object.time(line)?;
            Some((time.own_zoned(&TimeZone::system())?, time.is_all_day()))
        });
        let lines: Vec<String> = recurrence
            .iter()
            .zip(start)
            .map(|(rule, (start, all_day))| rule.rule(&start, all_day))
            .collect();
        set_recurrence(event, &lines);
    }
    if let Some(attendees) = &patch.attendees {
        set_guests(event, attendees, me);
    }
    match patch.show_as {
        Some(ShowAs::Free | ShowAs::WorkingElsewhere) => {
            event.set(Property::new("TRANSP", "TRANSPARENT"));
        }
        Some(_) => event.set(Property::new("TRANSP", "OPAQUE")),
        None => {}
    }
    match patch.visibility {
        Some(Visibility::Private) => event.set(Property::new("CLASS", "PRIVATE")),
        Some(Visibility::Confidential) => event.set(Property::new("CLASS", "CONFIDENTIAL")),
        Some(Visibility::Default | Visibility::Public) => event.remove("CLASS"),
        None => {}
    }
    match &patch.reminders {
        Some(EventReminders::Custom(minutes)) => {
            event.components.retain(|part| part.name != "VALARM");
            event.components.extend(minutes.iter().map(|minutes| {
                let mut alarm = Component::new("VALARM");
                alarm.set(Property::new("ACTION", "DISPLAY"));
                alarm.set(Property::new("DESCRIPTION", "Reminder"));
                alarm.set(Property::new("TRIGGER", format!("-PT{minutes}M")));
                alarm
            }));
        }
        Some(EventReminders::None) => {
            event.components.retain(|part| part.name != "VALARM");
            // How Apple's apps write that there's to be none, not even the usual one.
            let mut alarm = Component::new("VALARM");
            alarm.set(Property::new("ACTION", "NONE"));
            alarm.set(Property::new("TRIGGER", "19760401T005545Z").with("VALUE", "DATE-TIME"));
            event.components.push(alarm);
        }
        Some(EventReminders::Default) | None => {}
    }
}

/// A person's line, `name` being `ATTENDEE` or `ORGANIZER`.
fn person(name: &str, email: &str, called: Option<&str>) -> Property {
    let line = Property::new(name, format!("mailto:{}", email.trim()));
    match called.map(str::trim).filter(|called| !called.is_empty()) {
        Some(called) => line.with("CN", called),
        None => line,
    }
}

/// Makes `guests` who's invited to `event`. Those who already were keep their lines, and with
/// nobody but the account left it's no longer a meeting.
fn set_guests(event: &mut Component, guests: &[EventAttendee], me: &Me) {
    let known: Vec<Property> = event.all("ATTENDEE").cloned().collect();
    event.remove("ATTENDEE");
    let organizes = event.get("ORGANIZER").is_none_or(|line| me.is_named(line));
    if organizes && guests.iter().all(|guest| me.is(guest.email.as_deref())) {
        event.remove("ORGANIZER");
        return;
    }
    if event.get("ORGANIZER").is_none() {
        let name = guests
            .iter()
            .find(|guest| me.is(guest.email.as_deref()))
            .and_then(|guest| guest.display_name.as_deref());
        event.set(person("ORGANIZER", &me.email, name));
    }
    for guest in guests {
        let Some(email) = guest.email.as_deref() else {
            continue;
        };
        let own = me.is(Some(email));
        let line = known.iter().find(|line| {
            address(line).is_some_and(|known| known.eq_ignore_ascii_case(email))
                || own && me.is_named(line)
        });
        let mut line = line.cloned().unwrap_or_else(|| {
            let email = if own && organizes { &me.email } else { email };
            let kind = if guest.resource {
                "RESOURCE"
            } else {
                "INDIVIDUAL"
            };
            let line = person("ATTENDEE", email, guest.display_name.as_deref())
                .with("CUTYPE", kind)
                .with("PARTSTAT", part_stat(guest.response_status));
            if guest.response_status == RsvpStatus::NeedsAction {
                line.with("RSVP", "TRUE")
            } else {
                line
            }
        });
        let role = match (guest.optional, line.param("ROLE")) {
            (true, _) => Some("OPT-PARTICIPANT"),
            (false, None | Some("OPT-PARTICIPANT")) => Some("REQ-PARTICIPANT"),
            (false, Some(_)) => None,
        };
        if let Some(role) = role {
            line.set_param("ROLE", role);
        }
        event.properties.push(line);
    }
}

fn guest(line: &Property, organizer: Option<&EventPerson>, me: &Me) -> EventAttendee {
    let email = address(line);
    let organizes = organizer
        .and_then(|organizer| organizer.email.as_deref())
        .zip(email.as_deref())
        .is_some_and(|(one, other)| one.eq_ignore_ascii_case(other));
    let param = |name: &str| line.param(name).map(str::to_ascii_uppercase);
    EventAttendee {
        display_name: line.param("CN").map(str::to_owned),
        organizer: organizes || param("ROLE").as_deref() == Some("CHAIR"),
        is_self: me.is_named(line),
        resource: matches!(param("CUTYPE").as_deref(), Some("RESOURCE" | "ROOM")),
        optional: param("ROLE").as_deref() == Some("OPT-PARTICIPANT"),
        response_status: match param("PARTSTAT").as_deref() {
            Some("ACCEPTED") => RsvpStatus::Accepted,
            Some("DECLINED") => RsvpStatus::Declined,
            Some("TENTATIVE") => RsvpStatus::Tentative,
            _ => RsvpStatus::NeedsAction,
        },
        email,
        ..EventAttendee::default()
    }
}

fn part_stat(status: RsvpStatus) -> &'static str {
    match status {
        RsvpStatus::NeedsAction => "NEEDS-ACTION",
        RsvpStatus::Accepted => "ACCEPTED",
        RsvpStatus::Tentative => "TENTATIVE",
        RsvpStatus::Declined => "DECLINED",
    }
}

/// How long before `start` `event`'s alarms go off. One with none goes by Exo's own setting.
fn reminders(event: &Component, start: Option<&EventTime>) -> EventReminders {
    let alarms: Vec<&Component> = event
        .components
        .iter()
        .filter(|part| part.name == "VALARM")
        .collect();
    if alarms.is_empty() {
        return EventReminders::Default;
    }
    let mut minutes: Vec<u32> = alarms
        .into_iter()
        .filter(|alarm| {
            let action = alarm.get("ACTION").map(|line| line.value.trim());
            !action.is_some_and(|action| action.eq_ignore_ascii_case("NONE"))
        })
        .filter_map(|alarm| {
            let trigger = alarm.get("TRIGGER")?;
            let value = trigger.value.trim();
            if trigger.param("RELATED") == Some("END") {
                return None;
            }
            let before = if value.ends_with('Z') {
                let at = DateTime::strptime("%Y%m%dT%H%M%SZ", value).ok()?;
                let at = at.to_zoned(TimeZone::UTC).ok()?.timestamp();
                start?.timestamp(&TimeZone::system())?.duration_since(at)
            } else {
                let lasts: Span = value.parse().ok()?;
                -lasts
                    .to_duration(jiff::SpanRelativeTo::days_are_24_hours())
                    .ok()?
            };
            // One after the start is no reminder of it.
            u32::try_from(before.as_mins()).ok()
        })
        .collect();
    minutes.sort_unstable();
    minutes.dedup();
    if minutes.is_empty() {
        EventReminders::None
    } else {
        EventReminders::Custom(minutes)
    }
}

/// The call `event` has a link to, outside its notes.
fn conference(event: &Component) -> Option<Conference> {
    const LINES: [&str; 6] = [
        "CONFERENCE",
        "X-GOOGLE-CONFERENCE",
        "X-MICROSOFT-SKYPETEAMSMEETINGURL",
        "X-APPLE-TELEPHONY-CONFERENCE",
        "URL",
        "LOCATION",
    ];
    LINES.iter().find_map(|name| {
        let text = event.get(name)?.text();
        let link = text
            .split(|character: char| character.is_whitespace() || matches!(character, ',' | ';'))
            .find(|word| word.starts_with("https://"))?;
        let url = Url::parse(link).ok()?;
        let host = url.host_str()?;
        let on = |domain: &str| {
            host.strip_suffix(domain)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        };
        let kind = if on("meet.google.com") {
            ConferenceKind::GoogleMeet
        } else if on("teams.microsoft.com") || on("teams.live.com") {
            ConferenceKind::Teams
        } else if on("zoom.us") {
            ConferenceKind::Zoom
        } else if on("facetime.apple.com") {
            ConferenceKind::Other("FaceTime".to_owned())
        } else if on("webex.com") {
            ConferenceKind::Other("Webex".to_owned())
        } else {
            return None;
        };
        let label = link.trim_start_matches("https://");
        Some(Conference {
            kind,
            join_url: Some(link.to_owned()),
            label: Some(label.split(['?', '#']).next().unwrap_or(label).to_owned()),
            pending: false,
            dial_in: None,
        })
    })
}

/// `notes`, which Exo's form writes as HTML, as the plain text Apple's calendars have.
fn plain(notes: &str) -> String {
    if !has_markup(notes) {
        return notes.to_owned();
    }
    let mut text = String::with_capacity(notes.len());
    let mut link: Option<(String, usize)> = None;
    let mut rest = notes;
    while let Some(at) = rest.find('<') {
        text.push_str(&entities(&rest[..at]));
        let Some(end) = rest[at..].find('>') else {
            rest = &rest[at..];
            break;
        };
        let tag = &rest[at + 1..at + end];
        rest = &rest[at + end + 1..];
        let closes = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_lowercase();
        let new_line = |text: &mut String| {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
        };
        match (name.as_str(), closes) {
            ("br", _) => text.push('\n'),
            ("li", false) => {
                new_line(&mut text);
                text.push_str("- ");
            }
            ("p" | "div" | "ul" | "ol" | "blockquote" | "h1" | "h2" | "h3" | "tr", _)
            | ("li", true) => new_line(&mut text),
            ("a", false) => link = attribute(tag, "href").map(|to| (to, text.len())),
            ("a", true) => {
                if let Some((to, from)) = link.take() {
                    let shown = text[from..].trim().to_owned();
                    let to = to.trim_start_matches("mailto:");
                    if shown.is_empty() {
                        text.push_str(to);
                    } else if shown != to && !to.ends_with(&shown) {
                        text.push_str(&format!(" ({to})"));
                    }
                }
            }
            _ => {}
        }
    }
    text.push_str(&entities(rest));
    text.trim_end().to_owned()
}

/// Whether `text` has a tag, rather than a `<` of its own (`a < b`, `<ada@example.com>`).
fn has_markup(text: &str) -> bool {
    const TAGS: [&str; 24] = [
        "a",
        "b",
        "blockquote",
        "br",
        "code",
        "del",
        "div",
        "em",
        "font",
        "h1",
        "h2",
        "h3",
        "hr",
        "i",
        "li",
        "ol",
        "p",
        "pre",
        "s",
        "span",
        "strong",
        "table",
        "u",
        "ul",
    ];
    text.split('<').skip(1).any(|rest| {
        let rest = rest.strip_prefix('/').unwrap_or(rest);
        let end = rest
            .find(|character: char| !character.is_ascii_alphanumeric())
            .unwrap_or(rest.len());
        TAGS.iter()
            .any(|tag| tag.eq_ignore_ascii_case(&rest[..end]))
            && rest[end..].starts_with(['>', '/', ' ', '\n'])
            && rest.contains('>')
    })
}

/// Attribute `name` of `tag` (`a href="…"`).
fn attribute(tag: &str, name: &str) -> Option<String> {
    let (_, rest) = tag.split_once(&format!("{name}="))?;
    let quote = rest
        .chars()
        .next()
        .filter(|first| matches!(first, '"' | '\''))?;
    let value = rest[1..].split(quote).next()?;
    Some(entities(value))
}

/// `text` with its HTML entities read.
fn entities(text: &str) -> String {
    let mut read = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        read.push_str(&rest[..at]);
        rest = &rest[at..];
        let named = rest[1..].find(';').filter(|end| *end <= 8).and_then(|end| {
            let name = &rest[1..=end];
            let character = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                _ => {
                    let number = name.strip_prefix('#')?;
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => number.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((character, end + 2))
        });
        match named {
            Some((character, length)) => {
                read.push(character);
                rest = &rest[length..];
            }
            None => {
                read.push('&');
                rest = &rest[1..];
            }
        }
    }
    read.push_str(rest);
    read
}
