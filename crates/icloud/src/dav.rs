//! iCloud's calendars (`CalDAV`, RFC 4791 and 6638) and contacts (`CardDAV`, RFC 6352), which are
//! folders of small files on a web server that says what's in them.
//!
//! An account starts at one address for everyone and is told where its own folders are, on
//! another of Apple's hosts. The password only ever goes to the first address's host or one of
//! Apple's.

use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use reqwest::header::{CONTENT_TYPE, ETAG, HeaderMap, HeaderName, HeaderValue, LOCATION};
use reqwest::{Method, StatusCode};
use roxmltree::{Document, Node};
use tokio::sync::Mutex;
use url::Url;

use crate::client::PasswordProvider;
use crate::error::Error;

const DAV: &str = "DAV:";
const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
const CARDDAV: &str = "urn:ietf:params:xml:ns:carddav";
const SERVER: &str = "http://calendarserver.org/ns/";
const APPLE: &str = "http://apple.com/ns/ical/";

const TIMEOUT: Duration = Duration::from_secs(60);
/// Redirects followed for one request.
const REDIRECTS: usize = 5;
/// Files asked for at once.
const BATCH: usize = 100;
/// The most of a refusal's text that's kept, in characters.
const REASON: usize = 200;

/// Which of the two a [`Dav`] talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Calendars, whose files are events.
    Calendar,
    /// Address books, whose files are people.
    Contacts,
}

/// An account's calendars or contacts.
pub struct Dav {
    kind: Kind,
    root: Url,
    email: String,
    passwords: Arc<dyn PasswordProvider>,
    http: reqwest::Client,
    home: Mutex<Option<Arc<Home>>>,
}

/// Where an account's folders are, and who it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    /// The folders the account's calendars or address books are in.
    pub folders: Vec<Url>,
    /// The account's addresses, lower-cased, the one it prefers first. Only calendars say.
    pub addresses: Vec<String>,
    /// The account itself, which events can name in place of an address.
    pub principal: Url,
}

/// Whose a calendar is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Sharing {
    /// The account's own.
    #[default]
    Own,
    /// Someone else's, shared with the account.
    Guest,
}

/// A calendar or an address book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collection {
    /// Where it is.
    pub url: Url,
    /// Its name.
    pub name: Option<String>,
    /// Its color as `#rrggbb`.
    pub color: Option<String>,
    /// It changes with every change to what's in it, when the server says.
    pub version: Option<String>,
    /// Whether the account may change what's in it.
    pub writable: bool,
    /// Whose it is.
    pub sharing: Sharing,
    /// Whether it's where new events and invitations go.
    pub default: bool,
}

/// A file in a [`Collection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    /// Where it is.
    pub url: Url,
    /// It changes with every change to the file, when the server says.
    pub etag: Option<String>,
    /// What's in it. Nothing when only its version was asked for.
    pub data: String,
}

impl std::fmt::Debug for Dav {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dav")
            .field("kind", &self.kind)
            .field("root", &self.root.as_str())
            .finish_non_exhaustive()
    }
}

/// A request's answer.
struct Answer {
    url: Url,
    headers: HeaderMap,
    body: String,
}

impl Dav {
    /// The `kind` of account `email` at `root`, signed in with what `passwords` gives. Nothing
    /// connects until it's asked for something.
    ///
    /// # Panics
    /// When TLS can't be set up.
    #[must_use]
    pub fn new(kind: Kind, root: Url, email: &str, passwords: Arc<dyn PasswordProvider>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("Exo")
            .timeout(TIMEOUT)
            // Followed here, so that the password goes along to Apple's hosts and no others.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("TLS is built in");
        Self {
            kind,
            root,
            email: email.to_owned(),
            passwords,
            http,
            home: Mutex::new(None),
        }
    }

    /// Where the account's folders are, asked for once.
    ///
    /// # Errors
    /// When the server can't be reached, or refuses the password.
    pub async fn home(&self) -> Result<Arc<Home>, Error> {
        let mut home = self.home.lock().await;
        if let Some(home) = home.as_ref() {
            return Ok(home.clone());
        }
        let found = Arc::new(self.find_home().await?);
        *home = Some(found.clone());
        Ok(found)
    }

    async fn find_home(&self) -> Result<Home, Error> {
        let root = self
            .propfind(&self.root, 0, "<d:current-user-principal/>")
            .await?;
        let principal = root
            .iter()
            .find_map(|response| response.links(DAV, "current-user-principal").next())
            .ok_or_else(|| Error::Protocol("the server names no account".to_owned()))?;
        let (home, asked) = match self.kind {
            Kind::Calendar => (
                (CALDAV, "calendar-home-set"),
                "<c:calendar-home-set/><c:calendar-user-address-set/>",
            ),
            Kind::Contacts => (
                (CARDDAV, "addressbook-home-set"),
                "<a:addressbook-home-set/>",
            ),
        };
        let account = self.propfind(&principal, 0, asked).await?;
        let folders: Vec<Url> = account
            .iter()
            .flat_map(|response| response.links(home.0, home.1).collect::<Vec<_>>())
            .collect();
        if folders.is_empty() {
            return Err(Error::Protocol("the account has no folders".to_owned()));
        }
        let mut addresses: Vec<(bool, String)> = account
            .iter()
            .flat_map(|response| response.addresses.iter().cloned())
            .collect();
        addresses.sort_by_key(|(preferred, _)| !preferred);
        let mut home = Home {
            folders,
            addresses: Vec::new(),
            principal,
        };
        for (_, address) in addresses {
            if !home.addresses.contains(&address) {
                home.addresses.push(address);
            }
        }
        Ok(home)
    }

    /// The account's calendars that hold events, or its address books, in the server's order.
    ///
    /// # Errors
    /// When the server can't be reached, or refuses.
    pub async fn collections(&self) -> Result<Vec<Collection>, Error> {
        let home = self.home().await?;
        let mut found = Vec::new();
        let mut default = None;
        for folder in &home.folders {
            let responses = self
                .propfind(
                    folder,
                    1,
                    "<d:resourcetype/><d:displayname/><d:current-user-privilege-set/>\
                     <c:supported-calendar-component-set/><c:schedule-default-calendar-URL/>\
                     <i:calendar-color/><s:getctag/>",
                )
                .await?;
            for response in responses {
                if default.is_none() {
                    default = response
                        .links(CALDAV, "schedule-default-calendar-URL")
                        .next();
                }
                let wanted = match self.kind {
                    Kind::Calendar => {
                        response.is(CALDAV, "calendar")
                            && (response.holds.is_empty()
                                || response.holds.iter().any(|holds| holds == "VEVENT"))
                    }
                    Kind::Contacts => response.is(CARDDAV, "addressbook"),
                };
                if !wanted {
                    continue;
                }
                found.push(Collection {
                    writable: response.may_write(),
                    sharing: if response.is(SERVER, "shared") {
                        Sharing::Guest
                    } else {
                        Sharing::Own
                    },
                    name: response.text(DAV, "displayname"),
                    color: response
                        .text(APPLE, "calendar-color")
                        .and_then(|color| rgb(&color)),
                    version: response.text(SERVER, "getctag"),
                    default: false,
                    url: response.url,
                });
            }
        }
        if let Some(default) = default {
            for collection in &mut found {
                collection.default = same_path(&collection.url, &default);
            }
        }
        Ok(found)
    }

    /// The files of `calendar` with an event, or an occurrence of one, between `from` and `to`.
    ///
    /// # Errors
    /// When the server can't be reached, or refuses.
    pub async fn events(
        &self,
        calendar: &Url,
        from: Timestamp,
        to: Timestamp,
    ) -> Result<Vec<Resource>, Error> {
        let stamp = |at: Timestamp| at.strftime("%Y%m%dT%H%M%SZ").to_string();
        let body = format!(
            "{}<d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter>\
             <c:comp-filter name=\"VCALENDAR\"><c:comp-filter name=\"VEVENT\">\
             <c:time-range start=\"{}\" end=\"{}\"/></c:comp-filter></c:comp-filter></c:filter>\
             </c:calendar-query>",
            open("c:calendar-query"),
            stamp(from),
            stamp(to)
        );
        let responses = self.report(calendar, body).await?;
        let (mut files, bare): (Vec<Resource>, Vec<Resource>) = responses
            .into_iter()
            .filter(|response| !response.gone && !same_path(&response.url, calendar))
            .map(Response::into_resource)
            .partition(|file| !file.data.is_empty());
        // A server may name the files alone, which are then asked for.
        if !bare.is_empty() {
            let urls: Vec<Url> = bare.into_iter().map(|file| file.url).collect();
            files.extend(self.files(calendar, &urls).await?);
        }
        Ok(files)
    }

    /// Every file of `collection`, by its version alone.
    ///
    /// # Errors
    /// When the server can't be reached, or refuses.
    pub async fn versions(&self, collection: &Url) -> Result<Vec<Resource>, Error> {
        Ok(self
            .propfind(collection, 1, "<d:resourcetype/><d:getetag/>")
            .await?
            .into_iter()
            .filter(|response| !response.gone && !response.is(DAV, "collection"))
            .filter(|response| !same_path(&response.url, collection))
            .map(Response::into_resource)
            .collect())
    }

    /// The files `urls` of `collection`, leaving out those that are gone.
    ///
    /// # Errors
    /// When the server can't be reached, or refuses.
    pub async fn files(&self, collection: &Url, urls: &[Url]) -> Result<Vec<Resource>, Error> {
        let (name, data) = match self.kind {
            Kind::Calendar => ("c:calendar-multiget", "<c:calendar-data/>"),
            Kind::Contacts => ("a:addressbook-multiget", "<a:address-data/>"),
        };
        let mut files = Vec::with_capacity(urls.len());
        for urls in urls.chunks(BATCH) {
            let hrefs: String = urls
                .iter()
                .map(|url| format!("<d:href>{}</d:href>", xml(url.path())))
                .collect();
            let body = format!(
                "{}<d:prop><d:getetag/>{data}</d:prop>{hrefs}</{name}>",
                open(name)
            );
            let responses = self.report(collection, body).await?;
            files.extend(
                responses
                    .into_iter()
                    .filter(|response| !response.gone)
                    .map(Response::into_resource)
                    .filter(|file| !file.data.is_empty()),
            );
        }
        Ok(files)
    }

    /// The file at `url`.
    ///
    /// # Errors
    /// When the server can't be reached, or refuses, as with 404 when there's none.
    pub async fn file(&self, url: &Url) -> Result<Resource, Error> {
        let answer = self
            .request("GET", url, HeaderMap::new(), String::new())
            .await?;
        Ok(Resource {
            etag: etag(&answer.headers),
            url: answer.url,
            data: answer.body,
        })
    }

    /// The bytes at `url`, which has to be one of Apple's (a contact's photo).
    ///
    /// # Errors
    /// When the server can't be reached, or refuses.
    pub async fn bytes(&self, url: &Url) -> Result<Vec<u8>, Error> {
        let response = self
            .answer("GET", url, HeaderMap::new(), String::new())
            .await?
            .1;
        Ok(response.bytes().await?.to_vec())
    }

    /// Writes `data` to the file at `url`: in place of version `etag` of it, or as a new file.
    /// Either way nobody else's change is written over, and the server refuses with 412 instead.
    ///
    /// # Errors
    /// When the server can't be reached, or refuses.
    pub async fn put(&self, url: &Url, data: &str, etag: Option<&str>) -> Result<(), Error> {
        let mut headers = HeaderMap::new();
        let kind = match self.kind {
            Kind::Calendar => "text/calendar; charset=utf-8",
            Kind::Contacts => "text/vcard; charset=utf-8",
        };
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(kind));
        match etag {
            Some(etag) => headers.insert("if-match", header(etag)?),
            None => headers.insert("if-none-match", HeaderValue::from_static("*")),
        };
        self.request("PUT", url, headers, data.to_owned())
            .await
            .map(drop)
    }

    /// Deletes the file at `url`. The organizer hears that a guest won't come only when `reply`.
    ///
    /// # Errors
    /// When the server can't be reached, or refuses, as with 404 when there's none.
    pub async fn delete(&self, url: &Url, reply: bool) -> Result<(), Error> {
        let mut headers = HeaderMap::new();
        if !reply {
            headers.insert("schedule-reply", HeaderValue::from_static("F"));
        }
        self.request("DELETE", url, headers, String::new())
            .await
            .map(drop)
    }

    async fn propfind(&self, url: &Url, depth: u8, props: &str) -> Result<Vec<Response>, Error> {
        let body = format!(
            "{}<d:prop>{props}</d:prop></d:propfind>",
            open("d:propfind")
        );
        self.multistatus("PROPFIND", url, depth, body).await
    }

    async fn report(&self, url: &Url, body: String) -> Result<Vec<Response>, Error> {
        self.multistatus("REPORT", url, 1, body).await
    }

    async fn multistatus(
        &self,
        method: &'static str,
        url: &Url,
        depth: u8,
        body: String,
    ) -> Result<Vec<Response>, Error> {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        );
        headers.insert("depth", header(&depth.to_string())?);
        let answer = self.request(method, url, headers, body).await?;
        responses(&answer.url, &answer.body)
    }

    async fn request(
        &self,
        method: &'static str,
        url: &Url,
        headers: HeaderMap,
        body: String,
    ) -> Result<Answer, Error> {
        let (url, response) = self.answer(method, url, headers, body).await?;
        Ok(Answer {
            url,
            headers: response.headers().clone(),
            body: response.text().await?,
        })
    }

    /// Asks, following redirects, and turns a refusal into its error.
    async fn answer(
        &self,
        method: &'static str,
        url: &Url,
        headers: HeaderMap,
        body: String,
    ) -> Result<(Url, reqwest::Response), Error> {
        let password = self.passwords.password().await.map_err(Error::Password)?;
        let verb = Method::from_bytes(method.as_bytes()).expect("a method");
        let mut url = url.clone();
        for _ in 0..=REDIRECTS {
            if !self.trusts(&url) {
                return Err(Error::Protocol(format!(
                    "the server sent Exo to {}",
                    url.host_str().unwrap_or("nowhere")
                )));
            }
            let response = self
                .http
                .request(verb.clone(), url.clone())
                .basic_auth(&self.email, Some(&password))
                .headers(headers.clone())
                .body(body.clone())
                .send()
                .await?;
            let status = response.status();
            if status.is_redirection()
                && let Some(next) = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|location| location.to_str().ok())
                    .and_then(|location| url.join(location).ok())
            {
                url = next;
                continue;
            }
            if status.is_success() {
                return Ok((url, response));
            }
            let text: String = response
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(REASON)
                .collect();
            return Err(if status == StatusCode::UNAUTHORIZED {
                Error::Unauthorized(text)
            } else {
                Error::Status {
                    method,
                    status: status.as_u16(),
                    text,
                }
            });
        }
        Err(Error::Protocol("too many redirects".to_owned()))
    }

    /// Whether the password may go to `url`: to where the account starts, or to Apple over TLS.
    fn trusts(&self, url: &Url) -> bool {
        if url.origin() == self.root.origin() {
            return true;
        }
        url.scheme() == "https"
            && url.host_str().is_some_and(|host| {
                ["icloud.com", "icloud.com.cn"].iter().any(|apple| {
                    host.strip_suffix(apple)
                        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
                })
            })
    }
}

/// One `response` of a multistatus: what the server says of one address.
struct Response {
    url: Url,
    /// There's nothing there.
    gone: bool,
    /// Its properties' text, by namespace and name.
    texts: Vec<(String, String, String)>,
    /// Its properties that are addresses on the server.
    urls: Vec<(String, String, Url)>,
    /// What it is, by namespace and name.
    types: Vec<(String, String)>,
    /// What the account may do with it, or `None` when the server doesn't say.
    privileges: Option<Vec<String>>,
    /// What a calendar holds (`VEVENT`).
    holds: Vec<String>,
    /// The account's mail addresses, each with whether it's the preferred one.
    addresses: Vec<(bool, String)>,
}

impl Response {
    fn text(&self, space: &str, name: &str) -> Option<String> {
        self.texts
            .iter()
            .find(|(in_space, named, _)| in_space == space && named == name)
            .map(|(_, _, text)| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    }

    fn links<'a>(&'a self, space: &'a str, name: &'a str) -> impl Iterator<Item = Url> + 'a {
        self.urls
            .iter()
            .filter(move |(in_space, named, _)| in_space == space && named == name)
            .map(|(_, _, url)| url.clone())
    }

    fn is(&self, space: &str, name: &str) -> bool {
        self.types
            .iter()
            .any(|(in_space, named)| in_space == space && named == name)
    }

    fn may_write(&self) -> bool {
        self.privileges.as_ref().is_none_or(|privileges| {
            privileges
                .iter()
                .any(|may| matches!(may.as_str(), "all" | "write" | "write-content" | "bind"))
        })
    }

    fn into_resource(self) -> Resource {
        let raw = |space: &str, name: &str| {
            self.texts
                .iter()
                .find(|(in_space, named, _)| in_space == space && named == name)
                .map(|(_, _, text)| text.clone())
        };
        Resource {
            etag: self.text(DAV, "getetag"),
            data: raw(CALDAV, "calendar-data")
                .or_else(|| raw(CARDDAV, "address-data"))
                .unwrap_or_default(),
            url: self.url,
        }
    }
}

/// Reads the multistatus `body`, whose addresses are relative to `base`.
fn responses(base: &Url, body: &str) -> Result<Vec<Response>, Error> {
    let document = Document::parse(body)
        .map_err(|error| Error::Protocol(format!("the answer isn't XML: {error}")))?;
    let mut found = Vec::new();
    for node in children(document.root_element(), "response") {
        let Some(url) = child_text(node, "href").and_then(|href| base.join(href.trim()).ok())
        else {
            continue;
        };
        let mut response = Response {
            url,
            gone: child_text(node, "status").is_some_and(|status| !succeeded(&status)),
            texts: Vec::new(),
            urls: Vec::new(),
            types: Vec::new(),
            privileges: None,
            holds: Vec::new(),
            addresses: Vec::new(),
        };
        for stat in children(node, "propstat") {
            // What the server doesn't have, or won't say, comes with its own status.
            if child_text(stat, "status").is_some_and(|status| !succeeded(&status)) {
                continue;
            }
            for prop in children(stat, "prop").flat_map(|prop| prop.children()) {
                if prop.is_element() {
                    response.read(base, prop);
                }
            }
        }
        found.push(response);
    }
    Ok(found)
}

impl Response {
    fn read(&mut self, base: &Url, prop: Node<'_, '_>) {
        let space = prop.tag_name().namespace().unwrap_or_default().to_owned();
        let name = prop.tag_name().name().to_owned();
        let elements = || prop.children().filter(Node::is_element);
        match name.as_str() {
            "resourcetype" => self.types.extend(elements().map(|kind| {
                let named = kind.tag_name();
                (
                    named.namespace().unwrap_or_default().to_owned(),
                    named.name().to_owned(),
                )
            })),
            "current-user-privilege-set" => {
                self.privileges = Some(
                    elements()
                        .flat_map(|privilege| {
                            privilege
                                .children()
                                .filter(Node::is_element)
                                .map(|may| may.tag_name().name().to_owned())
                                .collect::<Vec<_>>()
                        })
                        .collect(),
                );
            }
            "supported-calendar-component-set" => self.holds.extend(
                elements()
                    .filter_map(|holds| holds.attribute("name"))
                    .map(str::to_ascii_uppercase),
            ),
            "calendar-user-address-set" => {
                for href in children(prop, "href") {
                    let address = text(href);
                    let address = address.trim();
                    if let Some(scheme) = address.get(..7)
                        && scheme.eq_ignore_ascii_case("mailto:")
                    {
                        self.addresses.push((
                            href.attribute("preferred") == Some("1"),
                            address[7..].to_lowercase(),
                        ));
                    }
                }
            }
            _ => {
                let links: Vec<Url> = children(prop, "href")
                    .filter_map(|href| base.join(text(href).trim()).ok())
                    .collect();
                if links.is_empty() {
                    self.texts.push((space, name, text(prop)));
                } else {
                    self.urls.extend(
                        links
                            .into_iter()
                            .map(|link| (space.clone(), name.clone(), link)),
                    );
                }
            }
        }
    }
}

fn children<'a, 'input>(
    node: Node<'a, 'input>,
    name: &'static str,
) -> impl Iterator<Item = Node<'a, 'input>> {
    node.children()
        .filter(move |child| child.is_element() && child.tag_name().name() == name)
}

/// All of `node`'s text, which may come in pieces.
fn text(node: Node<'_, '_>) -> String {
    node.children().filter_map(|child| child.text()).collect()
}

fn child_text(node: Node<'_, '_>, name: &'static str) -> Option<String> {
    children(node, name).next().map(text)
}

/// Whether `status` (`HTTP/1.1 200 OK`) is a success.
fn succeeded(status: &str) -> bool {
    status
        .split_whitespace()
        .nth(1)
        .is_some_and(|code| code.starts_with('2'))
}

/// The start of a request's body, whose element is `name`, with every prefix requests use.
fn open(name: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><{name} xmlns:d=\"{DAV}\" xmlns:c=\"{CALDAV}\" \
         xmlns:a=\"{CARDDAV}\" xmlns:s=\"{SERVER}\" xmlns:i=\"{APPLE}\">"
    )
}

/// `text` as it goes in an element.
fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn header(value: &str) -> Result<HeaderValue, Error> {
    HeaderValue::from_str(value)
        .map_err(|_| Error::Protocol(format!("{value:?} can't be sent in a header")))
}

fn etag(headers: &HeaderMap) -> Option<String> {
    let name: &HeaderName = &ETAG;
    Some(headers.get(name)?.to_str().ok()?.to_owned())
}

/// `#rrggbb` of a color that may say how opaque it is (`#FF2968FF`).
fn rgb(color: &str) -> Option<String> {
    let digits = color.trim().strip_prefix('#')?;
    (matches!(digits.len(), 6 | 8) && digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| format!("#{}", digits[..6].to_ascii_lowercase()))
}

/// Whether two addresses are the same place, whichever of Apple's hosts they name.
fn same_path(one: &Url, other: &Url) -> bool {
    one.path().trim_end_matches('/') == other.path().trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::StaticPassword;

    fn dav(root: &str) -> Dav {
        Dav::new(
            Kind::Calendar,
            root.parse().unwrap(),
            "ada@icloud.com",
            Arc::new(StaticPassword("p".into())),
        )
    }

    #[test]
    fn the_password_goes_to_apple_alone() {
        let dav = dav("https://caldav.icloud.com/");
        for (url, trusted) in [
            ("https://caldav.icloud.com/1/", true),
            ("https://p42-caldav.icloud.com:443/1/calendars/", true),
            ("https://gateway.icloud.com.cn/x", true),
            ("http://p42-caldav.icloud.com/1/", false),
            ("https://evilicloud.com/", false),
            ("https://icloud.com.evil.com/", false),
            ("https://example.com/", false),
        ] {
            assert_eq!(dav.trusts(&url.parse().unwrap()), trusted, "{url}");
        }
    }

    #[test]
    fn a_multistatus_reads_whatever_its_prefixes() {
        let body = r#"<?xml version="1.0"?><multistatus xmlns="DAV:">
            <response><href>/1/calendars/work/</href><propstat><prop>
              <resourcetype><collection/><calendar xmlns="urn:ietf:params:xml:ns:caldav"/>
                <shared xmlns="http://calendarserver.org/ns/"/></resourcetype>
              <displayname>Work &amp; play</displayname>
              <calendar-color xmlns="http://apple.com/ns/ical/">#FF2968FF</calendar-color>
              <current-user-privilege-set><privilege><read/></privilege>
              </current-user-privilege-set>
              <X:supported-calendar-component-set xmlns:X="urn:ietf:params:xml:ns:caldav">
                <X:comp name="VEVENT"/></X:supported-calendar-component-set>
            </prop><status>HTTP/1.1 200 OK</status></propstat>
            <propstat><prop><getetag>nope</getetag></prop>
              <status>HTTP/1.1 404 Not Found</status></propstat></response>
            <response><href>/1/calendars/gone.ics</href>
              <status>HTTP/1.1 404 Not Found</status></response></multistatus>"#;
        let base = "https://p1-caldav.icloud.com/1/".parse().unwrap();
        let read = responses(&base, body).unwrap();
        let work = &read[0];
        assert_eq!(work.url.path(), "/1/calendars/work/");
        assert!(work.is(CALDAV, "calendar") && work.is(SERVER, "shared"));
        assert_eq!(
            work.text(DAV, "displayname").as_deref(),
            Some("Work & play")
        );
        assert_eq!(work.text(DAV, "getetag"), None);
        assert_eq!(work.holds, ["VEVENT"]);
        assert!(!work.may_write());
        assert!(read[1].gone);
    }

    #[test]
    fn an_accounts_addresses_leave_out_what_is_not_mail() {
        let body = r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
            <d:response><d:href>/1/principal/</d:href><d:propstat><d:prop>
              <c:calendar-user-address-set><d:href>/1/principal/</d:href>
                <d:href preferred="1">mailto:Ada@Example.com</d:href>
                <d:href>MAILTO:ada@icloud.com</d:href><d:href>urn:uuid:1</d:href>
              </c:calendar-user-address-set></d:prop><d:status>HTTP/1.1 200 OK</d:status>
            </d:propstat></d:response></d:multistatus>"#;
        let base = "https://caldav.icloud.com/".parse().unwrap();
        assert_eq!(
            responses(&base, body).unwrap()[0].addresses,
            [
                (true, "ada@example.com".to_owned()),
                (false, "ada@icloud.com".to_owned())
            ]
        );
    }

    #[test]
    fn colors_lose_their_opacity() {
        assert_eq!(rgb("#FF2968FF").as_deref(), Some("#ff2968"));
        assert_eq!(rgb("#1badf8").as_deref(), Some("#1badf8"));
        assert_eq!(rgb("red"), None);
        assert_eq!(rgb("#ééé"), None);
    }
}
