//! The text events and contacts are kept in: iCalendar (RFC 5545) and vCard (RFC 6350), which
//! are lines of `NAME;PARAM=value:value` between a `BEGIN` and an `END`.
//!
//! A [`Component`] keeps every line it was read from, so writing it back loses nothing Exo
//! doesn't know of.

/// The longest line written, in bytes. Longer ones go on after a line break and a space.
const FOLD: usize = 75;

/// What's between a `BEGIN` and its `END`: a calendar, an event, an alarm, a contact.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Component {
    /// Its name in capitals (`VEVENT`).
    pub name: String,
    /// Its own lines, in order.
    pub properties: Vec<Property>,
    /// The components in it, in order.
    pub components: Vec<Component>,
}

/// A line of a [`Component`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Property {
    /// The group before the name, which ties a contact's lines together (`item1` of
    /// `item1.EMAIL`).
    pub group: Option<String>,
    /// Its name in capitals (`DTSTART`).
    pub name: String,
    /// Its parameters, by name in capitals, each value as it was before quoting.
    pub params: Vec<(String, String)>,
    /// Its value as written. [`text`](Self::text) reads one that's text.
    pub value: String,
}

impl Property {
    /// The line `name` with `value` as it's written.
    #[must_use]
    pub fn new(name: &str, value: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            value: value.into(),
            ..Self::default()
        }
    }

    /// The line `name` holding `text`.
    #[must_use]
    pub fn of_text(name: &str, text: &str) -> Self {
        Self::new(name, escape(text))
    }

    /// This line with parameter `name` set to `value`.
    #[must_use]
    pub fn with(mut self, name: &str, value: &str) -> Self {
        self.set_param(name, value);
        self
    }

    /// The value of parameter `name`, given in capitals.
    #[must_use]
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(param, _)| param == name)
            .map(|(_, value)| value.as_str())
    }

    /// Sets parameter `name` to `value`.
    pub fn set_param(&mut self, name: &str, value: &str) {
        match self.params.iter_mut().find(|(param, _)| param == name) {
            Some((_, old)) => value.clone_into(old),
            None => self.params.push((name.to_owned(), value.to_owned())),
        }
    }

    /// The value read as text.
    #[must_use]
    pub fn text(&self) -> String {
        unescape(&self.value)
    }

    /// The value's parts between the semicolons that aren't escaped, each read as text (a
    /// contact's `N`).
    #[must_use]
    pub fn fields(&self) -> Vec<String> {
        let mut fields = vec![String::new()];
        let mut escaped = false;
        for character in self.value.chars() {
            if character == ';' && !escaped {
                fields.push(String::new());
                continue;
            }
            escaped = character == '\\' && !escaped;
            fields.last_mut().expect("never empty").push(character);
        }
        fields.iter().map(|field| unescape(field)).collect()
    }

    /// The line `line`, which isn't folded, or `None` when it isn't one.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        // The first `;` or `:` ends the name, and a `:` outside quotes ends the parameters.
        let mut quoted = false;
        let mut cuts = Vec::new();
        let mut end = None;
        for (at, character) in line.char_indices() {
            match character {
                '"' => quoted = !quoted,
                ';' if !quoted => cuts.push(at),
                ':' if !quoted => {
                    end = Some(at);
                    break;
                }
                _ => {}
            }
        }
        let end = end?;
        cuts.push(end);
        let full = &line[..cuts[0]];
        let (group, name) = match full.rsplit_once('.') {
            Some((group, name)) => (Some(group.to_owned()), name),
            None => (None, full),
        };
        if name.is_empty() {
            return None;
        }
        let mut params: Vec<(String, String)> = Vec::new();
        for pair in cuts.windows(2) {
            let param = &line[pair[0] + 1..pair[1]];
            // vCard 2.1 leaves out `TYPE=`.
            let (name, value) = param.split_once('=').unwrap_or(("TYPE", param));
            let name = name.to_ascii_uppercase();
            let value = decode_param(value);
            match params.iter_mut().find(|(known, _)| *known == name) {
                Some((_, all)) => {
                    all.push(',');
                    all.push_str(&value);
                }
                None => params.push((name, value)),
            }
        }
        Some(Self {
            group,
            name: name.to_ascii_uppercase(),
            params,
            value: line[end + 1..].to_owned(),
        })
    }

    /// The line as [`parse`](Self::parse) reads it, not folded.
    #[must_use]
    pub fn line(&self) -> String {
        let mut line = String::new();
        if let Some(group) = &self.group {
            line.push_str(group);
            line.push('.');
        }
        line.push_str(&self.name);
        for (name, value) in &self.params {
            line.push(';');
            line.push_str(name);
            line.push('=');
            line.push_str(&encode_param(value));
        }
        line.push(':');
        line.push_str(&self.value);
        line
    }
}

impl Component {
    /// An empty component `name`.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            ..Self::default()
        }
    }

    /// The components `text` holds, one after the other. What isn't a line of one is left out.
    #[must_use]
    pub fn parse(text: &str) -> Vec<Self> {
        let mut found = Vec::new();
        let mut open: Vec<Self> = Vec::new();
        for line in unfold(text) {
            let Some(property) = Property::parse(&line) else {
                continue;
            };
            match property.name.as_str() {
                "BEGIN" => open.push(Self::new(&property.value.trim().to_ascii_uppercase())),
                "END" => {
                    let Some(done) = open.pop() else { continue };
                    match open.last_mut() {
                        Some(parent) => parent.components.push(done),
                        None => found.push(done),
                    }
                }
                _ => {
                    if let Some(component) = open.last_mut() {
                        component.properties.push(property);
                    }
                }
            }
        }
        found
    }

    /// The first line `name`, given in capitals.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Property> {
        self.properties
            .iter()
            .find(|property| property.name == name)
    }

    /// The lines `name`, given in capitals.
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Property> {
        self.properties
            .iter()
            .filter(move |property| property.name == name)
    }

    /// Puts `property` where the first line of its name is, or last, and drops the others of its
    /// name.
    pub fn set(&mut self, property: Property) {
        match self
            .properties
            .iter()
            .position(|known| known.name == property.name)
        {
            Some(at) => {
                let name = property.name.clone();
                self.properties[at] = property;
                let mut index = 0;
                self.properties.retain(|known| {
                    index += 1;
                    index <= at + 1 || known.name != name
                });
            }
            None => self.properties.push(property),
        }
    }

    /// Drops the lines `name`.
    pub fn remove(&mut self, name: &str) {
        self.properties.retain(|property| property.name != name);
    }

    fn write(&self, out: &mut String) {
        fold(&format!("BEGIN:{}", self.name), out);
        for property in &self.properties {
            fold(&property.line(), out);
        }
        for component in &self.components {
            component.write(out);
        }
        fold(&format!("END:{}", self.name), out);
    }
}

impl std::fmt::Display for Component {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = String::new();
        self.write(&mut out);
        f.write_str(&out)
    }
}

/// `text` as the value of a line that holds text.
#[must_use]
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.replace("\r\n", "\n").chars() {
        match character {
            '\\' | ';' | ',' => {
                escaped.push('\\');
                escaped.push(character);
            }
            '\n' => escaped.push_str("\\n"),
            character if character.is_control() && character != '\t' => {}
            character => escaped.push(character),
        }
    }
    escaped
}

/// The text that `value` holds.
#[must_use]
pub fn unescape(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            text.push(character);
            continue;
        }
        match characters.next() {
            Some('n' | 'N') => text.push('\n'),
            Some(other) => text.push(other),
            None => text.push('\\'),
        }
    }
    text
}

/// `text`'s lines, with those that go on after a line break and a space put back together.
fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        match (line.strip_prefix([' ', '\t']), lines.last_mut()) {
            (Some(rest), Some(last)) => last.push_str(rest),
            _ => lines.push(line.to_owned()),
        }
    }
    lines
}

fn fold(line: &str, out: &mut String) {
    let mut width = 0;
    for character in line.chars() {
        let size = character.len_utf8();
        if width + size > FOLD {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push(character);
        width += size;
    }
    out.push_str("\r\n");
}

/// A parameter's value without its quotes, with RFC 6868's carets read.
fn decode_param(value: &str) -> String {
    let mut decoded = String::with_capacity(value.len());
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        match (character, characters.peek()) {
            ('"', _) => {}
            ('^', Some('n')) => {
                characters.next();
                decoded.push('\n');
            }
            ('^', Some('^')) => {
                characters.next();
                decoded.push('^');
            }
            ('^', Some('\'')) => {
                characters.next();
                decoded.push('"');
            }
            _ => decoded.push(character),
        }
    }
    decoded
}

fn encode_param(value: &str) -> String {
    let encoded: String = value
        .chars()
        .filter(|character| !character.is_control() || *character == '\n')
        .map(|character| match character {
            '^' => "^^".to_owned(),
            '\n' => "^n".to_owned(),
            '"' => "^'".to_owned(),
            other => other.to_string(),
        })
        .collect();
    if encoded.contains([':', ';', ',']) {
        format!("\"{encoded}\"")
    } else {
        encoded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVENT: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:1\r\n\
        SUMMARY:Lunch\\, then a\r\n  walk\r\n\
        ATTENDEE;CN=\"Bo, Jr.\";PARTSTAT=ACCEPTED:mailto:bo@example.com\r\n\
        X-APPLE-THING;VALUE=URI:geo:1,2\r\n\
        BEGIN:VALARM\r\nTRIGGER:-PT10M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn an_event_is_written_back_as_it_was_read() {
        let calendar = &Component::parse(EVENT)[0];
        let event = &calendar.components[0];
        assert_eq!(event.get("SUMMARY").unwrap().text(), "Lunch, then a walk");
        let guest = event.get("ATTENDEE").unwrap();
        assert_eq!(guest.param("CN"), Some("Bo, Jr."));
        assert_eq!(guest.value, "mailto:bo@example.com");
        assert_eq!(event.components[0].name, "VALARM");
        assert_eq!(calendar.to_string(), EVENT.replace("a\r\n  walk", "a walk"));
    }

    #[test]
    fn long_lines_fold_between_characters() {
        let mut event = Component::new("VEVENT");
        let text = "é".repeat(200);
        event.set(Property::of_text("SUMMARY", &text));
        let written = event.to_string();
        assert!(written.split("\r\n").all(|line| line.len() <= FOLD));
        assert_eq!(
            Component::parse(&written)[0].get("SUMMARY").unwrap().text(),
            text
        );
    }

    #[test]
    fn text_and_parameters_survive_their_escapes() {
        let text = "a\\b; c, d\ne";
        assert_eq!(unescape(&escape(text)), text);
        assert_eq!(escape("a\r\nb"), "a\\nb");
        for value in ["plain", "a \"b\" c", "x:y;z,w", "up^n", "two\nlines"] {
            assert_eq!(decode_param(&encode_param(value)), value, "{value:?}");
        }
    }

    #[test]
    fn a_name_that_holds_a_line_break_cannot_add_a_line() {
        let mut event = Component::new("VEVENT");
        event.set(Property::of_text("SUMMARY", "x\r\nATTENDEE:mailto:a@b.c"));
        event.set(Property::new("ORGANIZER", "mailto:me@x.com").with("CN", "a\r\nB:c"));
        let read = &Component::parse(&event.to_string())[0];
        assert_eq!(read.properties.len(), 2);
    }

    #[test]
    fn a_contact_keeps_its_groups_and_types() {
        let card = "BEGIN:VCARD\nVERSION:3.0\nN:Lovelace;Ada;;;\nitem1.EMAIL;type=INTERNET;\
            type=pref:ada@example.com\nitem1.X-ABLabel:x\nEND:VCARD\n";
        let card = &Component::parse(card)[0];
        assert_eq!(card.get("N").unwrap().fields()[..2], ["Lovelace", "Ada"]);
        let email = card.get("EMAIL").unwrap();
        assert_eq!(email.group.as_deref(), Some("item1"));
        assert_eq!(email.param("TYPE"), Some("INTERNET,pref"));
    }

    #[test]
    fn setting_a_line_leaves_one_of_it() {
        let mut event = Component::new("VEVENT");
        for value in ["1", "2", "3"] {
            event.properties.push(Property::new("EXDATE", value));
        }
        event.set(Property::new("UID", "x"));
        event.set(Property::new("EXDATE", "9"));
        assert_eq!(event.to_string().matches("EXDATE:").count(), 1);
        assert_eq!(event.get("EXDATE").unwrap().value, "9");
        event.remove("EXDATE");
        assert_eq!(event.properties.len(), 1);
    }
}
