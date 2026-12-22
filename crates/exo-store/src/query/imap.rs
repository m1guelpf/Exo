//! Compiler from parsed query trees to IMAP `SEARCH` criteria (RFC 3501, 6.4.4), and the local
//! check of what they can't ask.
//!
//! IMAP finds parts of words where Exo finds words, dates by the day in the server's zone, and
//! nothing about files or lists. So the criteria find more than the query does, and what a hit
//! says of itself is checked after ([`may_match`]).

use icloud::Command;
use jiff::{Timestamp, ToSpan as _};

use super::eval::Matcher;
use super::parse::parse_date;
use super::{Kind, LabelIndex, Node, Token, kql, label_slug};
use crate::ids::labels::{STARRED, UNREAD};

/// `node` as criteria: `None` for a node IMAP finds everything for, and whether the criteria find
/// what `node` does (its negation can only be asked when they do).
fn compile(node: &Node, labels: &LabelIndex, me: &[String]) -> (Option<Command>, bool) {
    let (children, any) = match node {
        Node::Leaf(token) => return leaf(token, labels, me),
        Node::And(children, _) => (children, false),
        Node::Or(children, _) => (children, true),
    };
    let parts: Vec<(Option<Command>, bool)> = children
        .iter()
        .map(|child| compile(child, labels, me))
        .collect();
    // A side IMAP can't ask makes the whole OR match everything.
    if any && parts.iter().any(|(criteria, _)| criteria.is_none()) {
        return (None, false);
    }
    let exact = parts.iter().all(|(_, exact)| *exact);
    let criteria: Vec<Command> = parts.into_iter().filter_map(|(part, _)| part).collect();
    let criteria = if any {
        any_of(criteria)
    } else {
        all_of(criteria)
    };
    if !node.negated() {
        return (criteria, exact);
    }
    // NOT of more than the node finds would find too little.
    match criteria.filter(|_| exact) {
        Some(criteria) => (Some(Command::new("NOT ").then(criteria)), true),
        None => (None, false),
    }
}

/// Criteria that all have to match, as one.
fn all_of(criteria: Vec<Command>) -> Option<Command> {
    let count = criteria.len();
    let joined = criteria
        .into_iter()
        .reduce(|joined, next| joined.raw(" ").then(next))?;
    Some(if count > 1 {
        Command::new("(").then(joined).raw(")")
    } else {
        joined
    })
}

/// Criteria any of which has to match, as one. `OR` takes two.
fn any_of(criteria: Vec<Command>) -> Option<Command> {
    criteria
        .into_iter()
        .rev()
        .reduce(|joined, next| Command::new("OR ").then(next).raw(" ").then(joined))
}

/// A token as criteria. Tokens IMAP can't ask are `None`, not exact.
fn leaf(token: &Token, labels: &LabelIndex, me: &[String]) -> (Option<Command>, bool) {
    if token.is_empty_text() {
        return (None, true);
    }
    const ANYTHING: (Option<Command>, bool) = (None, false);
    let value = token.value().trim();
    let criteria = match token.kind {
        Kind::Text if !value.is_empty() => Command::new("TEXT ").string(value),
        Kind::Header if token.field == "subject" && !value.is_empty() => {
            Command::new("SUBJECT ").string(value)
        }
        Kind::Header if token.field == "rfc822msgid" && !value.is_empty() => {
            Command::new("HEADER Message-ID ").string(value.trim_matches(['<', '>']))
        }
        Kind::Header if token.field == "list" && !value.is_empty() => {
            Command::new("HEADER List-Id ").string(value)
        }
        Kind::Contact => {
            // `to:` is any recipient.
            let keys: &[&str] = match token.field.as_str() {
                "from" => &["FROM "],
                "to" => &["TO ", "CC ", "BCC "],
                "cc" => &["CC "],
                "bcc" => &["BCC "],
                "replyto" => &["HEADER Reply-To "],
                _ => return ANYTHING,
            };
            let own = [value.to_owned()];
            let values: &[String] = if value.eq_ignore_ascii_case("me") && !token.quoted {
                me
            } else {
                &own
            };
            let each = values
                .iter()
                .filter(|value| !value.is_empty())
                .flat_map(|value| keys.iter().map(move |key| Command::new(key).string(value)))
                .collect();
            match any_of(each) {
                Some(any) => any,
                None => return ANYTHING,
            }
        }
        Kind::After => {
            // A day more on either side, since the server's day isn't the Mac's. `before:` is a
            // negated `after:`.
            let date = parse_date(value).and_then(|ms| Timestamp::from_millisecond(ms).ok());
            let slack = if token.negated {
                24.hours()
            } else {
                -24.hours()
            };
            let Some(date) = date.and_then(|date| date.checked_add(slack).ok()) else {
                return ANYTHING;
            };
            let key = if token.negated { "BEFORE" } else { "SINCE" };
            let criteria = format!("{key} {}", date.strftime("%-d-%b-%Y"));
            return (Some(Command::new(&criteria)), false);
        }
        // The rest is checked by what the hit says of itself. These two only spare reading the
        // hits they rule out.
        Kind::Label if !token.negated => {
            let slug = label_slug(labels.id(value));
            return if slug == label_slug(UNREAD) {
                (Some(Command::new("UNSEEN")), false)
            } else if slug == label_slug(STARRED) {
                (Some(Command::new("FLAGGED")), false)
            } else {
                ANYTHING
            };
        }
        _ => return ANYTHING,
    };
    let criteria = if token.negated {
        Command::new("NOT ").then(criteria)
    } else {
        criteria
    };
    (Some(criteria), true)
}

/// `node` as `SEARCH` criteria. `ALL` when IMAP can ask nothing of it.
pub(super) fn search(node: &Node, labels: &LabelIndex, me: &[String]) -> Command {
    compile(node, labels, me)
        .0
        .unwrap_or_else(|| Command::new("ALL"))
}

/// Whether the message `matcher` has, which carries `carried` (its label keys and lists), may
/// match `node`: everything but the words of its text is checked.
pub(super) fn may_match(
    node: &Node,
    matcher: &Matcher<'_>,
    carried: &[&str],
    labels: &LabelIndex,
) -> bool {
    kql::check(node, carried, labels, &|token| matcher.holds(token)) != Some(false)
}

#[cfg(test)]
mod tests {
    use crate::query::{LabelIndex, SearchQuery};

    fn compiled(query: &str) -> String {
        SearchQuery::parse(query)
            .to_imap(
                &LabelIndex::default(),
                &["ada@icloud.com".to_owned(), "ada@me.com".to_owned()],
            )
            .shown()
    }

    #[test]
    fn words_and_fields_become_criteria() {
        assert_eq!(compiled("invoice"), r#"TEXT "invoice""#);
        assert_eq!(
            compiled("invoice from:ann"),
            r#"(TEXT "invoice" FROM "ann")"#
        );
        assert_eq!(compiled(r#"subject:"q3 plan""#), r#"SUBJECT "q3 plan""#);
        assert_eq!(compiled("to:ann"), r#"OR TO "ann" OR CC "ann" BCC "ann""#);
        assert_eq!(
            compiled("from:me"),
            r#"OR FROM "ada@icloud.com" FROM "ada@me.com""#
        );
        assert_eq!(compiled("-invoice"), r#"NOT TEXT "invoice""#);
    }

    #[test]
    fn dates_leave_a_day_for_the_servers_zone() {
        assert_eq!(compiled("after:2026-03-10"), "SINCE 9-Mar-2026");
        assert_eq!(compiled("before:2026-03-10"), "BEFORE 11-Mar-2026");
    }

    #[test]
    fn what_imap_cant_ask_finds_everything() {
        assert_eq!(compiled("has:attachment"), "ALL");
        assert_eq!(compiled("invoice has:attachment"), r#"TEXT "invoice""#);
        assert_eq!(compiled("has:attachment OR invoice"), "ALL");
        assert_eq!(compiled("is:unread"), "UNSEEN");
    }

    #[test]
    fn a_word_cant_end_its_string() {
        assert_eq!(compiled("from:a\\b"), r#"FROM "a\\b""#);
        assert!(!compiled("caf\u{e9}").is_empty());
    }
}
