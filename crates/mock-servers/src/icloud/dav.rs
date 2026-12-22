//! The calendars and contacts (CalDAV, RFC 4791; CardDAV, RFC 6352): folders of files over HTTP,
//! with what Apple's servers check when one is written.

use std::collections::BTreeMap;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use gmail::calendar::{Event, EventDateTime};
use gmail::people::Person;
use icloud::content::{Component, Property};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use roxmltree::{Document, Node};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::{Failure, Shared, State, lock};
use crate::world::World;

const PRINCIPAL: &str = "/1234567/principal/";
const CALENDARS: &str = "/1234567/calendars/";
const BOOKS: &str = "/1234567/carddavhome/";
const BOOK: &str = "/1234567/carddavhome/card/";

/// A file, with its version.
#[derive(Debug, Clone)]
struct File {
    data: String,
    version: u64,
}

/// A calendar or an address book.
#[derive(Debug, Clone)]
struct Folder {
    name: String,
    color: String,
    writable: bool,
    /// Another account's.
    shared: bool,
    /// What it holds (`VEVENT`, `VTODO`), or `VCARD` for an address book.
    holds: &'static str,
    /// By name (`x.ics`).
    files: BTreeMap<String, File>,
}

/// Every calendar and address book, by path.
#[derive(Debug, Default)]
pub(super) struct Collections {
    folders: BTreeMap<String, Folder>,
    /// Counts changes, which is where versions come from.
    changes: u64,
}

impl Collections {
    /// `world`'s calendars and saved contacts, and a list of reminders, which Exo leaves alone.
    pub fn new(world: &World) -> Self {
        let mut all = Self::default();
        for (at, entry) in world.calendar.entries.iter().enumerate() {
            let primary = entry.primary == Some(true);
            let path = if primary {
                format!("{CALENDARS}home/")
            } else {
                format!("{CALENDARS}calendar-{at}/")
            };
            let role = entry.access_role.as_deref();
            let color = entry.background_color.as_deref().unwrap_or("#1badf8");
            all.folders.insert(
                path.clone(),
                Folder {
                    name: if primary {
                        "Home".to_owned()
                    } else {
                        entry.summary.clone().unwrap_or_default()
                    },
                    color: format!("{}FF", color.to_uppercase()),
                    writable: matches!(role, Some("owner" | "writer")),
                    shared: role != Some("owner"),
                    holds: "VEVENT",
                    files: BTreeMap::new(),
                },
            );
            let id = entry.id.clone().unwrap_or_default();
            for stored in world.calendar.stored(&id) {
                if let Some((name, data)) = event_file(&stored.event, &world.account.email) {
                    all.write(&path, &name, data);
                }
            }
        }
        let folder = |name: &str, holds| Folder {
            name: name.to_owned(),
            color: "#CC73E1FF".to_owned(),
            writable: true,
            shared: false,
            holds,
            files: BTreeMap::new(),
        };
        all.folders
            .insert(format!("{CALENDARS}tasks/"), folder("Reminders", "VTODO"));
        all.folders.insert(BOOK.to_owned(), folder("card", "VCARD"));
        for (at, person) in world.people.contacts.iter().enumerate() {
            all.write(BOOK, &format!("person-{at}.vcf"), card(person));
        }
        all
    }

    /// The folder called `name`, and its path.
    fn named(&self, name: &str) -> Option<&str> {
        self.folders
            .iter()
            .find(|(_, folder)| folder.name == name)
            .map(|(path, _)| path.as_str())
    }

    /// Writes a file, whoever does.
    fn write(&mut self, path: &str, name: &str, data: String) -> u64 {
        self.changes += 1;
        let version = self.changes;
        if let Some(folder) = self.folders.get_mut(path) {
            folder.files.insert(name.to_owned(), File { data, version });
        }
        version
    }

    /// Writes file `name` of the folder called `folder`, as another app does.
    pub fn put(&mut self, folder: &str, name: &str, data: &str) {
        if let Some(path) = self.named(folder).map(str::to_owned) {
            self.write(&path, name, data.to_owned());
        }
    }

    /// Deletes file `name` of the folder called `folder`, as another app does.
    pub fn delete(&mut self, folder: &str, name: &str) {
        if let Some(path) = self.named(folder).map(str::to_owned)
            && let Some(folder) = self.folders.get_mut(&path)
        {
            folder.files.remove(name);
            self.changes += 1;
        }
    }

    /// The files of the folder called `folder`, by name.
    pub fn files(&self, folder: &str) -> BTreeMap<String, String> {
        self.named(folder)
            .and_then(|path| self.folders.get(path))
            .into_iter()
            .flat_map(|folder| &folder.files)
            .map(|(name, file)| (name.clone(), file.data.clone()))
            .collect()
    }

    fn file(&self, path: &str) -> Option<&File> {
        let (folder, name) = split(path);
        self.folders.get(folder)?.files.get(name)
    }
}

/// The folder and the name of the file at `path`.
fn split(path: &str) -> (&str, &str) {
    path.split_at(path.rfind('/').map_or(0, |at| at + 1))
}

/// A request.
struct Request {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: String,
}

/// An answer: its status, its headers and its body.
struct Answer {
    status: &'static str,
    headers: Vec<(&'static str, String)>,
    body: String,
}

impl Answer {
    fn new(status: &'static str) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: String::new(),
        }
    }

    fn found(responses: &str) -> Self {
        Self {
            status: "207 Multi-Status",
            headers: vec![("Content-Type", "application/xml; charset=utf-8".to_owned())],
            body: format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <multistatus xmlns=\"DAV:\" xmlns:cal=\"urn:ietf:params:xml:ns:caldav\" \
                 xmlns:card=\"urn:ietf:params:xml:ns:carddav\" \
                 xmlns:cs=\"http://calendarserver.org/ns/\" \
                 xmlns:ical=\"http://apple.com/ns/ical/\">{responses}</multistatus>"
            ),
        }
    }
}

/// Serves one connection, for one request.
pub(super) async fn serve(stream: TcpStream, state: Shared) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let Some(request) = read(&mut reader).await? else {
        return Ok(());
    };
    let answer = {
        let mut state = lock(&state);
        state
            .commands
            .push(format!("{} {}", request.method, request.path));
        let failure = state.failure(&request.method);
        match failure {
            Some(Failure::HungUp) => return Ok(()),
            Some(Failure::Refused(status)) => Answer::new(status),
            Some(Failure::AnswerLost) => {
                answer(&mut state, &request);
                return Ok(());
            }
            None => answer(&mut state, &request),
        }
    };
    let mut head = format!("HTTP/1.1 {}\r\nConnection: close\r\n", answer.status);
    for (name, value) in &answer.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", answer.body.len()));
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(answer.body.as_bytes()).await?;
    writer.shutdown().await
}

async fn read(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let mut words = line.split_whitespace();
    let method = words.next().unwrap_or_default().to_owned();
    let path = words.next().unwrap_or_default().to_owned();
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_lowercase(), value.trim().to_owned());
        }
    }
    let length = headers
        .get("content-length")
        .and_then(|length| length.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    Ok(Some(Request {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }))
}

fn answer(state: &mut State, request: &Request) -> Answer {
    let admitted = request
        .headers
        .get("authorization")
        .and_then(|value| BASE64_STANDARD.decode(value.strip_prefix("Basic ")?).ok())
        .and_then(|value| String::from_utf8(value).ok())
        .is_some_and(|value| {
            value
                .split_once(':')
                .is_some_and(|(user, password)| state.admits(user, password))
        });
    if !admitted {
        return Answer::new("401 Unauthorized");
    }
    match request.method.as_str() {
        "PROPFIND" => propfind(state, request),
        "REPORT" => report(state, request),
        "GET" => match state.dav.file(&request.path) {
            Some(file) => Answer {
                status: "200 OK",
                headers: vec![("ETag", etag(file))],
                body: file.data.clone(),
            },
            None => Answer::new("404 Not Found"),
        },
        "PUT" => put(state, request),
        "DELETE" => {
            let (folder, name) = split(&request.path);
            let Some(folder) = state.dav.folders.get_mut(folder) else {
                return Answer::new("404 Not Found");
            };
            if !folder.writable {
                return Answer::new("403 Forbidden");
            }
            match folder.files.remove(name) {
                Some(_) => Answer::new("204 No Content"),
                None => Answer::new("404 Not Found"),
            }
        }
        _ => Answer::new("405 Method Not Allowed"),
    }
}

fn etag(file: &File) -> String {
    format!("\"{}\"", file.version)
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// One `response`, about `path`.
fn response(path: &str, props: &str) -> String {
    format!(
        "<response><href>{path}</href><propstat><prop>{props}</prop>\
         <status>HTTP/1.1 200 OK</status></propstat></response>"
    )
}

fn propfind(state: &State, request: &Request) -> Answer {
    let deep = request
        .headers
        .get("depth")
        .is_some_and(|depth| depth == "1");
    let path = request.path.as_str();
    if path == "/" {
        return Answer::found(&response(
            path,
            &format!("<current-user-principal><href>{PRINCIPAL}</href></current-user-principal>"),
        ));
    }
    if path == PRINCIPAL {
        let addresses: String = state
            .addresses
            .iter()
            .filter(|address| address.listed)
            .map(|address| format!("<href>mailto:{}</href>", address.email))
            .collect();
        return Answer::found(&response(
            path,
            &format!(
                "<cal:calendar-home-set><href>{CALENDARS}</href></cal:calendar-home-set>\
                 <card:addressbook-home-set><href>{BOOKS}</href></card:addressbook-home-set>\
                 <cal:calendar-user-address-set><href>{PRINCIPAL}</href>\
                 <href preferred=\"1\">mailto:{}</href>{addresses}\
                 </cal:calendar-user-address-set>",
                state.email
            ),
        ));
    }
    if path == CALENDARS || path == BOOKS {
        let mut found = response(
            path,
            &format!(
                "<resourcetype><collection/></resourcetype>\
                 <cal:schedule-default-calendar-URL><href>{CALENDARS}home/</href>\
                 </cal:schedule-default-calendar-URL>"
            ),
        );
        let folders = state.dav.folders.iter();
        for (at, folder) in folders.filter(|(at, _)| deep && at.starts_with(path)) {
            found.push_str(&response(at, &about(folder)));
        }
        return Answer::found(&found);
    }
    let Some(folder) = state.dav.folders.get(path) else {
        return Answer::new("404 Not Found");
    };
    let mut found = response(path, &about(folder));
    for (name, file) in folder.files.iter().filter(|_| deep) {
        found.push_str(&response(
            &format!("{path}{name}"),
            &format!("<resourcetype/><getetag>{}</getetag>", xml(&etag(file))),
        ));
    }
    Answer::found(&found)
}

fn about(folder: &Folder) -> String {
    let version = folder.files.values().map(|file| file.version).max();
    let write = if folder.writable {
        "<privilege><write/></privilege>"
    } else {
        ""
    };
    let kind = if folder.holds == "VCARD" {
        "<card:addressbook/>".to_owned()
    } else if folder.shared {
        "<cal:calendar/><cs:shared/>".to_owned()
    } else {
        "<cal:calendar/>".to_owned()
    };
    format!(
        "<resourcetype><collection/>{kind}</resourcetype><displayname>{}</displayname>\
         <current-user-privilege-set><privilege><read/></privilege>{write}\
         </current-user-privilege-set><cal:supported-calendar-component-set>\
         <cal:comp name=\"{}\"/></cal:supported-calendar-component-set>\
         <ical:calendar-color>{}</ical:calendar-color><cs:getctag>{}-{}</cs:getctag>",
        xml(&folder.name),
        folder.holds,
        folder.color,
        version.unwrap_or_default(),
        folder.files.len()
    )
}

fn report(state: &State, request: &Request) -> Answer {
    let Some(folder) = state.dav.folders.get(&request.path) else {
        return Answer::new("404 Not Found");
    };
    let Ok(document) = Document::parse(&request.body) else {
        return Answer::new("400 Bad Request");
    };
    let root = document.root_element();
    let named = |name: &'static str| {
        root.descendants()
            .filter(move |node: &Node<'_, '_>| node.tag_name().name() == name)
    };
    let element = if folder.holds == "VCARD" {
        "card:address-data"
    } else {
        "cal:calendar-data"
    };
    let with_data = |path: &str, file: &File| {
        response(
            path,
            &format!(
                "<getetag>{}</getetag><{element}>{}</{element}>",
                xml(&etag(file)),
                xml(&file.data)
            ),
        )
    };
    let mut found = String::new();
    match root.tag_name().name() {
        "calendar-query" => {
            let range = named("time-range").next();
            let limit = |name| {
                let value = range?.attribute(name)?;
                let at = DateTime::strptime("%Y%m%dT%H%M%SZ", value).ok()?;
                Some(at.to_zoned(TimeZone::UTC).ok()?.timestamp())
            };
            let from = limit("start").unwrap_or(Timestamp::MIN);
            let to = limit("end").unwrap_or(Timestamp::MAX);
            for (name, file) in &folder.files {
                if overlaps(&file.data, from, to) {
                    found.push_str(&with_data(&format!("{}{name}", request.path), file));
                }
            }
        }
        "calendar-multiget" | "addressbook-multiget" => {
            for href in named("href").filter_map(|href| href.text()) {
                match state.dav.file(href) {
                    Some(file) => found.push_str(&with_data(href, file)),
                    None => found.push_str(&format!(
                        "<response><href>{href}</href><status>HTTP/1.1 404 Not Found</status>\
                         </response>"
                    )),
                }
            }
        }
        _ => return Answer::new("403 Forbidden"),
    }
    Answer::found(&found)
}

/// Whether the event in `data` has anything between `from` and `to`, or could: a series counts
/// from its start on, and times are taken as UTC's.
fn overlaps(data: &str, from: Timestamp, to: Timestamp) -> bool {
    let calendars = Component::parse(data);
    let events = calendars
        .iter()
        .flat_map(|calendar| &calendar.components)
        .filter(|component| component.name == "VEVENT");
    let at = |line: &Property| {
        let text = line.value.trim_end_matches('Z');
        let at = DateTime::strptime("%Y%m%dT%H%M%S", text)
            .or_else(|_| DateTime::strptime("%Y%m%d", text))
            .ok()?;
        Some(at.to_zoned(TimeZone::UTC).ok()?.timestamp())
    };
    let day = jiff::SignedDuration::from_hours(24);
    events.into_iter().any(|event| {
        let Some(start) = event.get("DTSTART").and_then(at) else {
            return false;
        };
        let end = event.get("DTEND").and_then(at).unwrap_or(start);
        let repeats = event.get("RRULE").is_some() || event.get("RDATE").is_some();
        start - day < to && (repeats || end + day > from)
    })
}

fn put(state: &mut State, request: &Request) -> Answer {
    let (path, name) = split(&request.path);
    let Some(folder) = state.dav.folders.get(path) else {
        return Answer::new("409 Conflict");
    };
    if !folder.writable {
        return Answer::new("403 Forbidden");
    }
    let old = folder.files.get(name);
    let current = old.map(etag);
    let refused = match (
        request.headers.get("if-match").map(String::as_str),
        request.headers.get("if-none-match"),
    ) {
        (Some("*"), _) => current.is_none(),
        (Some(wanted), _) => current.as_deref() != Some(wanted),
        (None, Some(_)) => current.is_some(),
        (None, None) => false,
    };
    if refused {
        return Answer::new("412 Precondition Failed");
    }
    if let Err(problem) = check(&request.body, folder, name) {
        return Answer {
            body: problem,
            ..Answer::new("403 Forbidden")
        };
    }
    let created = old.is_none();
    let (path, name) = (path.to_owned(), name.to_owned());
    let version = state.dav.write(&path, &name, request.body.clone());
    Answer {
        headers: vec![("ETag", format!("\"{version}\""))],
        ..Answer::new(if created {
            "201 Created"
        } else {
            "204 No Content"
        })
    }
}

/// What's wrong with `data` as file `name` of `folder` (RFC 4791, section 5.3.2.1).
fn check(data: &str, folder: &Folder, name: &str) -> Result<(), String> {
    if folder.holds == "VCARD" {
        return Ok(());
    }
    let parsed = Component::parse(data);
    let [calendar] = parsed.as_slice() else {
        return Err("not one calendar".to_owned());
    };
    let uid_of = |calendar: &Component| -> Vec<String> {
        calendar
            .components
            .iter()
            .filter(|component| component.name == "VEVENT")
            .map(|event| event.get("UID").map(Property::text).unwrap_or_default())
            .collect()
    };
    let uids = uid_of(calendar);
    let Some(uid) = uids.first().filter(|uid| !uid.is_empty()) else {
        return Err("no event, or one without a UID".to_owned());
    };
    if uids.iter().any(|other| other != uid) {
        return Err("events with different UIDs".to_owned());
    }
    let taken = folder.files.iter().any(|(other, file)| {
        other != name
            && Component::parse(&file.data)
                .iter()
                .any(|calendar| uid_of(calendar).contains(uid))
    });
    if taken {
        return Err("no-uid-conflict".to_owned());
    }
    for event in calendar
        .components
        .iter()
        .filter(|component| component.name == "VEVENT")
    {
        if event.get("DTSTART").is_none() || event.get("DTSTAMP").is_none() {
            return Err("an event without DTSTART or DTSTAMP".to_owned());
        }
        if event.get("DTEND").is_some() && event.get("DURATION").is_some() {
            return Err("both DTEND and DURATION".to_owned());
        }
        if event.get("ATTENDEE").is_some() && event.get("ORGANIZER").is_none() {
            return Err("guests without an organizer".to_owned());
        }
        for line in &event.properties {
            let Some(zone) = line.param("TZID") else {
                continue;
            };
            let described = calendar.components.iter().any(|component| {
                component.name == "VTIMEZONE"
                    && component.get("TZID").is_some_and(|id| id.text() == zone)
            });
            if !described {
                return Err(format!("no VTIMEZONE for {zone}"));
            }
        }
    }
    Ok(())
}

/// The file of fixture event `event`, and its name. Instances that differ from their series
/// aren't in the fixtures.
fn event_file(event: &Event, own: &str) -> Option<(String, String)> {
    let id = event.id.clone()?;
    if event.recurring_event_id.is_some() || event.status.as_deref() == Some("cancelled") {
        return None;
    }
    let mut component = Component::new("VEVENT");
    component.set(Property::of_text(
        "UID",
        event.ical_uid.as_deref().unwrap_or(&id),
    ));
    component.set(Property::new("DTSTAMP", "20260101T000000Z"));
    component.set(time("DTSTART", event.start.as_ref()?)?);
    component.set(time("DTEND", event.end.as_ref()?)?);
    for (name, text) in [
        ("SUMMARY", &event.summary),
        ("LOCATION", &event.location),
        ("DESCRIPTION", &event.description),
    ] {
        if let Some(text) = text.as_deref().filter(|text| !text.is_empty()) {
            component.set(Property::of_text(name, text));
        }
    }
    let rules = event.recurrence.iter();
    component
        .properties
        .extend(rules.filter_map(|line| Property::parse(line)));
    if !event.attendees.is_empty() {
        let organizer = event
            .organizer
            .as_ref()
            .and_then(|person| person.email.as_deref());
        let organizer = organizer.unwrap_or(own);
        component.set(Property::new("ORGANIZER", format!("mailto:{organizer}")));
        for guest in &event.attendees {
            let Some(email) = &guest.email else { continue };
            let status = match guest.response_status.as_deref() {
                Some("accepted") => "ACCEPTED",
                Some("declined") => "DECLINED",
                Some("tentative") => "TENTATIVE",
                _ => "NEEDS-ACTION",
            };
            // As Apple writes the account itself.
            let mut line = if email.eq_ignore_ascii_case(own) {
                Property::new("ATTENDEE", PRINCIPAL).with("EMAIL", email)
            } else {
                Property::new("ATTENDEE", format!("mailto:{email}"))
            };
            if let Some(name) = &guest.display_name {
                line.set_param("CN", name);
            }
            component.properties.push(line.with("PARTSTAT", status));
        }
    }
    let mut calendar = Component::new("VCALENDAR");
    calendar.set(Property::new("VERSION", "2.0"));
    calendar.set(Property::new("PRODID", "-//Apple Inc.//mock//EN"));
    calendar.components.push(component);
    Some((format!("{id}.ics"), calendar.to_string()))
}

fn time(name: &str, time: &EventDateTime) -> Option<Property> {
    if let Some(date) = &time.date {
        return Some(Property::new(name, date.replace('-', "")).with("VALUE", "DATE"));
    }
    let at: Timestamp = time.date_time.as_deref()?.parse().ok()?;
    let zone = time.time_zone.as_deref();
    Some(match zone.and_then(|zone| at.in_tz(zone).ok()) {
        Some(local) => Property::new(name, local.strftime("%Y%m%dT%H%M%S").to_string())
            .with("TZID", zone.unwrap_or_default()),
        None => Property::new(name, at.strftime("%Y%m%dT%H%M%SZ").to_string()),
    })
}

/// The card of fixture contact `person`.
fn card(person: &Person) -> String {
    let mut card = Component::new("VCARD");
    card.set(Property::new("VERSION", "3.0"));
    if let Some(name) = person.names.first() {
        let text = |part: &Option<String>| part.clone().unwrap_or_default();
        card.set(Property::new(
            "N",
            format!("{};{};;;", text(&name.family_name), text(&name.given_name)),
        ));
        card.set(Property::of_text("FN", &text(&name.display_name)));
    }
    for address in &person.email_addresses {
        let value = address.value.clone().unwrap_or_default();
        card.properties
            .push(Property::new("EMAIL", value).with("TYPE", "INTERNET"));
    }
    if let Some(job) = person.organizations.first() {
        if let Some(company) = &job.name {
            card.set(Property::of_text("ORG", company));
        }
        if let Some(title) = &job.title {
            card.set(Property::of_text("TITLE", title));
        }
    }
    card.to_string()
}
