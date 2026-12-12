//! What the sanitizer notes about a message as it walks it: one-click actions (schema.org
//! `ld+json` and microdata, and links it recognizes) and the facts in a Google Calendar
//! notification.

use std::sync::LazyLock;

use regex::Regex;

use crate::dom::{self, NodeRef};

/// A one-click action: what it says and where it goes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Action {
    /// `View order`, `Track Order`, `Open Document`…
    pub text: String,
    pub url: String,
    /// Where it was declared, for schema.org actions (`source`), or `None` for a recognized link.
    pub source: Option<ActionSource>,
}

/// How a message declared an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionSource {
    /// A `<script type="application/ld+json">`.
    LdJson,
    /// `itemtype="http://schema.org/…"` markup.
    Microdata,
}

/// What a Google Calendar notification says about its event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CalendarData {
    /// The body is Google Calendar's (`source: "gcal"`), meaning it carries
    /// `<meta itemprop="name" content="Google Calendar">`.
    pub gcal: bool,
    /// Its `eventStatus` microdata.
    pub event_status: Option<EventStatus>,
    /// A guest's note with their answer (the line after the info bar's `<br>`, unquoted).
    pub response_comment: Option<String>,
    /// What an update changed (the info bar's `Changed: …`, without `Changed:`).
    pub updated_fields: Option<String>,
    /// The link that marks the sender as known to Google Calendar (`marksenderasknown`), which
    /// an invitation from a sender it doesn't know carries.
    pub mark_sender_known: Option<String>,
    /// The invitation's own answer links.
    pub rsvp_links: RsvpLinks,
}

/// An invitation's Yes, No and Maybe links (`a.grey-button-text` with `rst=1`, `2` and `3`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RsvpLinks {
    pub accepted: Option<String>,
    pub declined: Option<String>,
    pub tentative: Option<String>,
}

/// schema.org's `EventStatusType`, the two that are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventStatus {
    Cancelled,
    Rescheduled,
}

/// The schema.org action types shown, and the default verb one without a name gets.
const SUPPORTED: [(&str, &str); 2] = [("ViewAction", "View"), ("TrackAction", "Track")];

/// Links that manage an order.
static MANAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(manage|see)(\s)+((this|my|your|full)\s)?(Shipping|Shipment|Tracking|Package|Parcel|Order|Item){1}(\s)*(details)?").expect("valid regex")
});
/// Links that track one.
static TRACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(track|see|view|where's)(\s)+((this|my|your)\s)?(shipping|shipment|tracking(\s)(number|details)|package|parcel|order|item)").expect("valid regex")
});
static ISSUE_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[a-z]+-[0-9]+").expect("valid regex"));
static DOMINOS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:[a-z]+/){3}tracker/").expect("valid regex"));
static USPS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"((\d{4}\s){5}\d{2})|(\d{34})").expect("valid regex"));
static UPS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)1Z[a-z0-9]{16}").expect("valid regex"));
static DIGITS_12: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{12}").expect("valid regex"));
static DIGITS_20: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{20}").expect("valid regex"));
static QUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?m)^"([\s\S]*)"$"#).expect("valid regex"));

/// What the walk has found so far.
#[derive(Debug, Default)]
pub(crate) struct Found {
    pub actions: Vec<Action>,
    pub calendar: CalendarData,
    /// The walk has passed the root element. The calendar's facts are looked for under the root
    /// alone, because whatever lies under a later element also lies under it.
    looked_for_calendar: bool,
}

impl Found {
    /// Looks at element `node` (`tag`, lowercased), before it's sanitized.
    pub(crate) fn visit(&mut self, node: &NodeRef, tag: &str) {
        if dom::has_attr(node, "parsed") {
            return;
        }
        if let Some(action) = action(node, tag) {
            self.actions.push(action);
        }
        if !self.looked_for_calendar {
            self.looked_for_calendar = true;
            self.calendar = calendar_data(node);
        }
        dom::set_attr(node, "parsed", "true");
    }
}

/// The action `node` declares or is.
fn action(node: &NodeRef, tag: &str) -> Option<Action> {
    if dom::attr(node, "type").as_deref() == Some("application/ld+json") {
        return ld_json(node);
    }
    if dom::attr(node, "itemtype").is_some_and(|kind| kind.starts_with("http://schema.org/")) {
        return microdata(node);
    }
    (tag == "a").then(|| link(node)).flatten()
}

/// An `ld+json` script's action (one with a `@context` of `http://schema.org…` and a
/// `potentialAction` or `action`).
fn ld_json(node: &NodeRef) -> Option<Action> {
    let text = dom::html_text(&dom::text_content(node));
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let valid = |item: &serde_json::Value| {
        item["@context"]
            .as_str()
            .is_some_and(|context| context.starts_with("http://schema.org"))
            && (truthy(&item["potentialAction"]) || truthy(&item["action"]))
    };
    let item = match &json {
        serde_json::Value::Array(items) => items.iter().find(|item| valid(item))?,
        item => item,
    };
    if !valid(item) {
        return None;
    }
    let action = if truthy(&item["potentialAction"]) {
        &item["potentialAction"]
    } else {
        &item["action"]
    };
    let url = [&action["target"], &action["url"], &action["handler"]["url"]]
        .into_iter()
        .find(|value| truthy(value))?
        .as_str()?;
    metadata_action(
        url,
        action["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        action["@type"].as_str()?,
        ActionSource::LdJson,
    )
}

/// Parses `url` only when it is an `http` or `https` URL with a host.
fn parse_web_url(url: &str) -> Option<url::Url> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    (matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()).then_some(parsed)
}

/// Whether `url`'s host is `domain` or a subdomain of `domain` (case-insensitive).
fn host_is(url: &url::Url, domain: &str) -> bool {
    url.host_str()
        .is_some_and(|host| crate::net::domain_matches(host, domain))
}

/// Whether `url` uses `https` and has the exact host `exact_host` (case-insensitive).
fn is_https_host(url: &url::Url, exact_host: &str) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host.trim_end_matches('.').eq_ignore_ascii_case(exact_host))
}

/// Collapses whitespace onto one line and strips control and Unicode bidirectional formatting
/// characters so a sender-chosen name cannot break layout or visually reorder surrounding chrome.
fn sanitize_action_text(text: &str) -> String {
    let is_unsafe = |c: char| {
        c.is_control()
            || matches!(
                c,
                '\u{061C}'
                    | '\u{200E}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
    };
    text.split_whitespace()
        .map(|word| word.chars().filter(|&c| !is_unsafe(c)).collect::<String>())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a JSON value counts as set. Null, false, zero and the empty string don't.
fn truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(value) => *value,
        serde_json::Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        serde_json::Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

/// The first supported microdata action at or under `node`, marked so it isn't read again.
fn microdata(node: &NodeRef) -> Option<Action> {
    let (found, kind) = SUPPORTED.iter().find_map(|(kind, _)| {
        let wanted = format!("http://schema.org/{kind}");
        let matches = |n: &NodeRef| {
            dom::attr(n, "itemtype").as_deref() == Some(wanted.as_str())
                && dom::attr(n, "parsed").as_deref() != Some("true")
        };
        let found = if matches(node) {
            Some(node.clone())
        } else {
            dom::select_first(node, matches)
        };
        Some((found?, *kind))
    })?;
    let link = dom::select_first(&found, |n| {
        dom::is(n, "meta") && dom::attr(n, "itemprop").as_deref() == Some("url")
    })
    .or_else(|| dom::select_first(&found, |n| dom::is(n, "link")))
    .or_else(|| dom::select_first(&found, |n| dom::is(n, "a")));
    let url =
        link.and_then(|link| dom::attr(&link, "href").or_else(|| dom::attr(&link, "content")));
    let name = dom::select_first(&found, |n| {
        (dom::is(n, "meta") || dom::is(n, "span"))
            && dom::attr(n, "itemprop").as_deref() == Some("name")
    });
    let text = name.map(|name| {
        let text = dom::attr(&name, "content")
            .filter(|content| !content.is_empty())
            .unwrap_or_else(|| dom::text_content(&name));
        // Each word lower-cased with its first letter upper-cased.
        text.split(' ')
            .map(|word| upper_first(&word.to_lowercase()))
            .collect::<Vec<_>>()
            .join(" ")
    });
    dom::set_attr(&found, "parsed", "true");
    metadata_action(
        &url?,
        text.filter(|text| !text.is_empty()),
        kind,
        ActionSource::Microdata,
    )
}

/// A supported action with an `http`/`https` URL. Unnamed actions default to their verb
/// (`View` / `Track`, or `View on Google Docs` for `docs.google.com`) since UI surfaces always
/// render the destination site beside `Action::text`.
fn metadata_action(
    url: &str,
    text: Option<String>,
    kind: &str,
    source: ActionSource,
) -> Option<Action> {
    let (_, verb) = SUPPORTED.iter().find(|(supported, _)| *supported == kind)?;
    let parsed = parse_web_url(url)?;
    let text = text
        .map(|text| sanitize_action_text(&text))
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| {
            if parsed
                .host_str()
                .is_some_and(|host| host.eq_ignore_ascii_case("docs.google.com"))
            {
                format!("{verb} on Google Docs")
            } else {
                (*verb).to_owned()
            }
        });
    Some(Action {
        text,
        url: url.trim().to_owned(),
        source: Some(source),
    })
}

/// A link recognized as an action: an issue, an order, a shipment, a Google file.
fn link(node: &NodeRef) -> Option<Action> {
    let href = dom::attr(node, "href")?;
    let mut text = dom::text_content(node).trim().to_owned();
    if text.is_empty() {
        text = dom::select(node, |n| dom::has_attr(n, "alt"))
            .iter()
            .filter_map(|n| dom::attr(n, "alt"))
            .collect::<String>()
            .trim()
            .to_owned();
    }
    let text = sanitize_action_text(&text);
    if href.is_empty()
        || text.is_empty()
        || ["pixel", ".gif", ".png", ".jpg", ".jpeg", ".svg"]
            .iter()
            .any(|token| href.contains(token))
    {
        return None;
    }
    let parsed = parse_web_url(&href)?;
    let href_lower = href.to_lowercase();
    let action = |text: &str| {
        Some(Action {
            text: text.to_owned(),
            url: href.clone(),
            source: None,
        })
    };
    let google_content = [
        "Open",
        "Respond",
        "Open sharing settings",
        "Open in Keep",
        "call back",
        "play message",
    ]
    .contains(&text.as_str());
    let docs =
        is_https_host(&parsed, "docs.google.com") || is_https_host(&parsed, "drive.google.com");
    let account = is_https_host(&parsed, "accounts.google.com")
        && (text == "Check activity" || text == "Take action");
    if is_issue(&parsed, &text) {
        action("View Issue")
    } else if MANAGE.is_match(&text)
        || (host_is(&parsed, "amazon.com") && text.contains("View or manage order"))
    {
        action("Manage Order")
    } else if (host_is(&parsed, "dominos.com") && DOMINOS.is_match(&text))
        || is_tracking(&parsed, &href_lower, &text)
    {
        action("Track Order")
    } else if docs
        && google_content
        && (href.contains("ownershiptransfer") || href.contains("userstoinvite="))
    {
        action("Open Sharing Settings")
    } else if is_https_host(&parsed, "keep.google.com")
        && parsed.path().contains("note")
        && google_content
    {
        action("Open Note")
    } else if (is_https_host(&parsed, "voice.google.com") && google_content) || account {
        // Each word capitalized.
        action(
            &text
                .split_whitespace()
                .map(upper_first)
                .collect::<Vec<_>>()
                .join(" "),
        )
    } else if docs && google_content {
        if href.contains("comment_email_discussion") || href.contains("todo_email_discussion") {
            return action("Open Discussion");
        }
        let first_segment = parsed
            .path_segments()
            .and_then(|mut segments| segments.next())
            .unwrap_or_default();
        let kind = match first_segment {
            "presentation" | "slides" => "Presentation",
            "spreadsheets" => "Spreadsheet",
            "forms" => "Form",
            "drive" => "Folder",
            "keep" => "Note",
            _ => "Document",
        };
        action(&format!("Open {kind}"))
    } else {
        None
    }
}

fn is_issue(url: &url::Url, text: &str) -> bool {
    ((host_is(url, "linear.app") && url.path().contains("/issue/"))
        || (host_is(url, "atlassian.net") && url.path().contains("/browse/")))
        && ISSUE_KEY.is_match(text)
}

/// Whether `url`'s host is a DHL domain (`dhl.*` or `*.dhl.*`).
fn is_dhl_host(url: &url::Url) -> bool {
    url.host_str().is_some_and(|host| {
        let lower = host.to_ascii_lowercase();
        lower.starts_with("dhl.") || lower.contains(".dhl.")
    })
}

/// Whether a link tracks a shipment. `href` is lowercased.
fn is_tracking(url: &url::Url, href: &str, text: &str) -> bool {
    if host_is(url, "linear.app") {
        return false;
    }
    TRACK.is_match(text)
        || (href.contains("tracking") && text.contains("track"))
        || (href.contains("track") && text.contains("order"))
        || (host_is(url, "usps.com") && USPS.is_match(text))
        || (host_is(url, "ups.com") && UPS.is_match(text))
        || (host_is(url, "fedex.com") && href.contains("fedextrack") && DIGITS_12.is_match(text))
        || (is_dhl_host(url) && (DIGITS_20.is_match(text) || text.starts_with(" >> Click")))
        || ((url.path().to_ascii_lowercase().contains("/track/")
            || host_is(url, "shipstation.com"))
            && (DIGITS_12.is_match(text) || DIGITS_20.is_match(text)))
        || (host_is(url, "apple.com") && href.contains("vieworder"))
        || is_https_host(url, "parcel-api.delivery-status.com")
}

fn upper_first(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Whether `href` is an HTTPS Google Calendar URL (`calendar.google.com`, or legacy
/// `www.google.com/calendar/…`) whose path contains `path_segment`.
fn google_calendar_url(href: &str, path_segment: &str) -> Option<url::Url> {
    let url = url::Url::parse(href.trim()).ok()?;
    let calendar_host = is_https_host(&url, "calendar.google.com")
        || (is_https_host(&url, "www.google.com") && url.path().starts_with("/calendar/"));
    (calendar_host && url.path().contains(path_segment)).then_some(url)
}

/// A Google Calendar notification's facts, and any invitation's links, from the root element of
/// the message.
fn calendar_data(root: &NodeRef) -> CalendarData {
    let hrefs = |matches: &dyn Fn(&NodeRef) -> bool| -> Vec<String> {
        dom::select(root, |n| dom::is(n, "a") && matches(n))
            .iter()
            .filter_map(|a| dom::attr(a, "href"))
            .collect()
    };
    let mark_sender_known = hrefs(&|_| true)
        .into_iter()
        .find(|href| google_calendar_url(href, "marksenderasknown").is_some());
    let buttons = hrefs(&|n| dom::has_class(n, "grey-button-text"));
    let answer = |rst: &str| {
        buttons
            .iter()
            .find(|href| {
                google_calendar_url(href, "/event").is_some_and(|url| {
                    url.query_pairs()
                        .any(|(key, value)| key == "rst" && value == rst)
                })
            })
            .cloned()
    };
    let rsvp_links = RsvpLinks {
        accepted: answer("1"),
        declined: answer("2"),
        tentative: answer("3"),
    };
    let itemprop = |n: &NodeRef, name: &str| {
        dom::is(n, "meta") && dom::attr(n, "itemprop").as_deref() == Some(name)
    };
    if dom::select_first(root, |n| {
        itemprop(n, "name") && dom::attr(n, "content").as_deref() == Some("Google Calendar")
    })
    .is_none()
    {
        return CalendarData {
            mark_sender_known,
            rsvp_links,
            ..CalendarData::default()
        };
    }
    let event_status = dom::select_first(root, |n| itemprop(n, "eventStatus")).and_then(|meta| {
        match dom::attr(&meta, "content")?.as_str() {
            "http://schema.org/EventCancelled" => Some(EventStatus::Cancelled),
            "http://schema.org/EventRescheduled" => Some(EventStatus::Rescheduled),
            _ => None,
        }
    });
    let in_info_bar = |n: &NodeRef| {
        dom::parent(n).is_some_and(|parent| dom::has_class(&parent, "info-bar-inner"))
    };
    // `.info-bar-inner > br`, else `h4 > strong + br`.
    let br = dom::select_first(root, |n| dom::is(n, "br") && in_info_bar(n)).or_else(|| {
        dom::select_first(root, |n| {
            dom::is(n, "br")
                && dom::parent(n).is_some_and(|parent| dom::is(&parent, "h4"))
                && dom::previous_element_sibling(n)
                    .is_some_and(|previous| dom::is(&previous, "strong"))
        })
    });
    let response_comment = br.and_then(|br| {
        let siblings = dom::following_siblings(&br);
        // The whole text: the text node and the ones adjoining it.
        let text: String = siblings.iter().map_while(dom::text).collect();
        (!siblings.is_empty() && dom::is_text(&siblings[0]))
            .then(|| QUOTED.replace(&text, "$1").trim().to_owned())
    });
    let updated_fields =
        dom::select_first(root, |n| dom::is(n, "div") && in_info_bar(n)).map(|div| {
            dom::text_content(&div)
                .replacen("Changed:", "", 1)
                .trim()
                .to_owned()
        });
    // Empty text counts as none.
    let (response_comment, updated_fields) = (
        response_comment.filter(|text| !text.is_empty()),
        updated_fields.filter(|text| !text.is_empty()),
    );
    CalendarData {
        gcal: true,
        event_status,
        response_comment,
        updated_fields,
        mark_sender_known,
        rsvp_links,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(html: &str) -> Found {
        let document = dom::parse(html);
        let mut found = Found::default();
        for node in dom::descendants(&document).filter(dom::is_element) {
            let tag = dom::tag(&node)
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            found.visit(&node, &tag);
        }
        found
    }

    fn texts(html: &str) -> Vec<(String, String)> {
        found(html)
            .actions
            .into_iter()
            .map(|action| (action.text, action.url))
            .collect()
    }

    #[test]
    fn reads_ld_json_actions() {
        let html = r#"<script type="application/ld+json">{"@context":"http://schema.org","@type":"EmailMessage","potentialAction":{"@type":"ViewAction","target":"https://shop.example/orders/42","name":"View order"}}</script>"#;
        let actions = found(html).actions;
        assert_eq!(
            actions,
            [Action {
                text: "View order".into(),
                url: "https://shop.example/orders/42".into(),
                source: Some(ActionSource::LdJson)
            }]
        );
        // An unnamed action defaults to its verb (with Google Docs named), and `https://schema.org` isn't recognized.
        let unnamed = r#"<script type="application/ld+json">[{"@context":"http://schema.org","action":{"@type":"TrackAction","url":"https://docs.google.com/x"}}]</script>"#;
        assert_eq!(
            texts(unnamed),
            [(
                "Track on Google Docs".to_owned(),
                "https://docs.google.com/x".to_owned()
            )]
        );
        assert!(texts(&unnamed.replace("http://schema", "https://schema")).is_empty());
        // Non-web schemes are rejected at extraction time.
        let non_web = r#"<script type="application/ld+json">{"@context":"http://schema.org","potentialAction":{"@type":"ViewAction","target":"ftp://evil.example/file","name":"Open"}}</script>"#;
        assert!(found(non_web).actions.is_empty());
    }

    #[test]
    fn sanitizes_sender_action_names_for_newlines_controls_and_bidi() {
        let html = "<script type=\"application/ld+json\">{\"@context\":\"http://schema.org\",\"potentialAction\":{\"@type\":\"ViewAction\",\"target\":\"https://www.evil.example/x\",\"name\":\"View order\\n\\tVerify \\u202eaccount\\u2066\\u0007 now\"}}</script>";
        let actions = found(html).actions;
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].text, "View order Verify account now");

        // A name made solely of whitespace/bidi characters falls back to the action verb.
        let blank = "<script type=\"application/ld+json\">{\"@context\":\"http://schema.org\",\"potentialAction\":{\"@type\":\"ViewAction\",\"target\":\"https://evil.example/x\",\"name\":\" \\n\\u202e \"}}</script>";
        assert_eq!(
            texts(blank),
            [("View".to_owned(), "https://evil.example/x".to_owned())]
        );
    }

    #[test]
    fn reads_microdata_actions_once() {
        let html = r#"<div itemscope itemtype="http://schema.org/EmailMessage"><div itemprop="potentialAction" itemscope itemtype="http://schema.org/ViewAction"><link itemprop="target" href="https://github.com/x/pull/1"><meta itemprop="name" content="VIEW pull request"></div></div>"#;
        assert_eq!(
            texts(html),
            [(
                "View Pull Request".to_owned(),
                "https://github.com/x/pull/1".to_owned()
            )]
        );
    }

    #[test]
    fn recognizes_links() {
        let link = |href: &str, text: &str| {
            texts(&format!(r#"<a href="{href}">{text}</a>"#))
                .into_iter()
                .map(|(text, _)| text)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            link("https://linear.app/exo/issue/EXO-12/fix", "EXO-12 Fix it"),
            ["View Issue"]
        );
        assert_eq!(
            link("https://shop.example/o", "Manage your order"),
            ["Manage Order"]
        );
        assert_eq!(
            link("https://shop.example/tracking?id=1", "track package"),
            ["Track Order"]
        );
        assert_eq!(
            link("https://docs.google.com/spreadsheets/d/1", "Open"),
            ["Open Spreadsheet"]
        );
        assert_eq!(
            link(
                "https://docs.google.com/document/d/1?comment_email_discussion",
                "Open"
            ),
            ["Open Discussion"]
        );
        assert_eq!(
            link("https://accounts.google.com/x", "Check activity"),
            ["Check Activity"]
        );
        assert!(link("https://shop.example/track.png", "track order").is_empty());
        assert!(link("https://example.com", "Read more").is_empty());
        // Substring lookalikes on attacker domains must not match trusted-host link heuristics.
        assert!(
            link(
                "https://evil.example/https://linear.app/x/issue/y",
                "EXO-12"
            )
            .is_empty()
        );
        assert!(link("https://evil.example/?atlassian.net/browse/X", "EXO-12").is_empty());
        assert!(link("https://evil.example/?https://voice.google.com/", "Respond").is_empty());
        assert!(link("https://evil.example/?amazon.com", "View or manage order").is_empty());
        assert!(
            link(
                "https://parcel-api.delivery-status.com.evil.example/1",
                "Details"
            )
            .is_empty()
        );
        assert!(link("javascript:alert(1)", "Manage your order").is_empty());
    }

    #[test]
    fn reads_a_google_calendar_notification() {
        let html = r#"<html><head><meta itemprop="name" content="Google Calendar"><meta itemprop="eventStatus" content="http://schema.org/EventRescheduled"></head><body><div class="info-bar-inner"><div>Changed: time, location</div></div><h4><strong>Note</strong><br>"Running late"</h4></body></html>"#;
        let calendar = found(html).calendar;
        assert_eq!(
            calendar,
            CalendarData {
                gcal: true,
                event_status: Some(EventStatus::Rescheduled),
                response_comment: Some("Running late".into()),
                updated_fields: Some("time, location".into()),
                ..CalendarData::default()
            }
        );
        assert_eq!(found("<p>Hi</p>").calendar, CalendarData::default());
    }

    #[test]
    fn reads_an_invitations_links() {
        let html = r#"<html><body><a class="grey-button-text" href="https://calendar.google.com/calendar/event?action=RESPOND&amp;rst=1&amp;tok=a">Yes</a><a class="grey-button-text" href="https://calendar.google.com/calendar/event?action=RESPOND&amp;rst=2&amp;tok=a">No</a><a href="https://calendar.google.com/calendar/event?action=RESPOND&amp;rst=3">Maybe</a><a href="https://calendar.google.com/calendar/marksenderasknown?eid=e&amp;tok=a">Know this sender?</a></body></html>"#;
        let calendar = found(html).calendar;
        assert_eq!(
            calendar.mark_sender_known.as_deref(),
            Some("https://calendar.google.com/calendar/marksenderasknown?eid=e&tok=a")
        );
        assert_eq!(
            calendar.rsvp_links,
            RsvpLinks {
                accepted: Some(
                    "https://calendar.google.com/calendar/event?action=RESPOND&rst=1&tok=a".into()
                ),
                declined: Some(
                    "https://calendar.google.com/calendar/event?action=RESPOND&rst=2&tok=a".into()
                ),
                // Only the buttons count.
                tentative: None,
            }
        );

        // Non-Google or plain-HTTP links with matching substrings are never accepted.
        let spoofed = r#"<html><body><a class="grey-button-text" href="https://evil.example/calendar/event?action=RESPOND&amp;rst=1">Yes</a><a class="grey-button-text" href="http://calendar.google.com/calendar/event?rst=2">No</a><a href="https://evil.example/calendar/marksenderasknown?eid=e">Know?</a><a href="https://calendar.google.com.evil.example/calendar/marksenderasknown?eid=e">Know 2?</a></body></html>"#;
        let spoofed_calendar = found(spoofed).calendar;
        assert_eq!(spoofed_calendar.mark_sender_known, None);
        assert_eq!(spoofed_calendar.rsvp_links, RsvpLinks::default());
    }
}
