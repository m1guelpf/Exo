//! A message's MIME structure, from `BODYSTRUCTURE` (RFC 3501, 7.4.2).

use crate::wire::Value;

/// A part of a message that isn't a multipart: a text, a file, or a message in the message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Part {
    /// Its section number (`1`, `2.1`), which fetches it.
    pub section: String,
    /// Its media type, lower-cased (`text/html`).
    pub mime_type: String,
    /// The subtype of the multipart it's directly in, lower-cased (`alternative`), if any.
    pub within: Option<String>,
    /// Its `charset` parameter.
    pub charset: Option<String>,
    /// Its name, from the `Content-Disposition` or the `Content-Type`, still encoded as sent.
    pub filename: Option<String>,
    /// Its `Content-ID`, with the angle brackets.
    pub content_id: Option<String>,
    /// Its transfer encoding, lower-cased (`base64`).
    pub encoding: String,
    /// Its size as transferred, in bytes.
    pub size: u32,
    /// Its disposition, lower-cased (`attachment`, `inline`).
    pub disposition: Option<String>,
}

/// Every part of the message whose structure is `body`, in order.
pub(crate) fn parts(body: &Value) -> Vec<Part> {
    let mut parts = Vec::new();
    collect(body, "", None, &mut parts);
    parts
}

fn collect(body: &Value, section: &str, within: Option<&str>, parts: &mut Vec<Part>) {
    let Some(values) = body.list() else { return };
    let children = values
        .iter()
        .take_while(|value| value.list().is_some())
        .count();
    if children > 0 {
        let subtype = lower(values.get(children)).unwrap_or_else(|| "mixed".to_owned());
        for (index, child) in values[..children].iter().enumerate() {
            let number = index + 1;
            let section = if section.is_empty() {
                number.to_string()
            } else {
                format!("{section}.{number}")
            };
            collect(child, &section, Some(&subtype), parts);
        }
        return;
    }
    let (Some(kind), Some(subtype)) = (lower(values.first()), lower(values.get(1))) else {
        return;
    };
    let mime_type = format!("{kind}/{subtype}");
    // After the seven fields every part has, a text has its lines, and a message its envelope,
    // structure and lines. Then come the MD5 and the disposition.
    let extension = match (kind.as_str(), mime_type.as_str()) {
        ("text", _) => 8,
        (_, "message/rfc822") if values.get(8).is_some_and(|value| value.list().is_some()) => 10,
        _ => 7,
    };
    let disposition = values.get(extension + 1).and_then(Value::list);
    let filename = disposition
        .and_then(|disposition| parameter(disposition.get(1), "filename"))
        .or_else(|| parameter(values.get(2), "name"));
    parts.push(Part {
        // A message that isn't a multipart is its own part 1.
        section: if section.is_empty() { "1" } else { section }.to_owned(),
        mime_type,
        within: within.map(str::to_owned),
        charset: parameter(values.get(2), "charset"),
        filename,
        content_id: values.get(3).and_then(Value::text),
        encoding: lower(values.get(5)).unwrap_or_else(|| "7bit".to_owned()),
        size: values.get(6).and_then(Value::number).unwrap_or_default(),
        disposition: disposition.and_then(|disposition| lower(disposition.first())),
    });
}

fn lower(value: Option<&Value>) -> Option<String> {
    Some(value?.text()?.to_ascii_lowercase())
}

/// Parameter `name` of a list of names and values. A value too long for one parameter, or in
/// another character set, comes split and encoded (RFC 2231), and is put back together here.
fn parameter(list: Option<&Value>, name: &str) -> Option<String> {
    let pairs: Vec<(String, String)> = list?
        .list()?
        .as_chunks()
        .0
        .iter()
        .filter_map(|[name, value]| Some((name.text()?.to_ascii_lowercase(), value.text()?)))
        .collect();
    let find = |wanted: &str| {
        pairs
            .iter()
            .find(|(name, _)| name == wanted)
            .map(|(_, value)| value.as_str())
    };
    if let Some(value) = find(&format!("{name}*")) {
        return Some(extended(value));
    }
    if let Some(value) = find(name) {
        return Some(value.to_owned());
    }
    let mut joined = String::new();
    let mut encoded = false;
    for index in 0.. {
        if let Some(value) = find(&format!("{name}*{index}*")) {
            encoded = true;
            joined.push_str(value);
        } else if let Some(value) = find(&format!("{name}*{index}")) {
            joined.push_str(value);
        } else {
            break;
        }
    }
    match (joined.is_empty(), encoded) {
        (true, _) => None,
        (false, true) => Some(extended(&joined)),
        (false, false) => Some(joined),
    }
}

/// An extended value (`utf-8'fr'caf%C3%A9`), decoded. Anything but UTF-8 is read as Latin-1,
/// the only other one in use.
fn extended(value: &str) -> String {
    let mut fields = value.splitn(3, '\'');
    let (charset, text) = match (fields.next(), fields.next(), fields.next()) {
        (Some(charset), Some(_), Some(text)) => (charset, text),
        _ => ("utf-8", value),
    };
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        let hex = tail
            .get(..2)
            .filter(|_| *first == b'%')
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        if let Some(byte) = hex {
            bytes.push(byte);
            rest = &tail[2..];
        } else {
            bytes.push(*first);
            rest = tail;
        }
    }
    if charset.eq_ignore_ascii_case("utf-8") || charset.is_empty() {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        bytes.into_iter().map(char::from).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(structure: &str) -> Vec<Part> {
        parts(&crate::wire::parse(structure.as_bytes()).unwrap()[0])
    }

    #[test]
    fn a_plain_message_is_its_own_part_1() {
        let parts = read(r#"("TEXT" "PLAIN" ("CHARSET" "utf-8") NIL NIL "7BIT" 12 1 NIL NIL NIL)"#);
        assert_eq!(
            parts,
            [Part {
                section: "1".into(),
                mime_type: "text/plain".into(),
                charset: Some("utf-8".into()),
                encoding: "7bit".into(),
                size: 12,
                ..Part::default()
            }]
        );
    }

    #[test]
    fn numbers_nested_parts_and_reads_dispositions() {
        let parts = read(
            r#"((("text" "plain" NIL NIL NIL "7bit" 5 1)("text" "html" NIL NIL NIL "quoted-printable" 9 1) "alternative")("application" "pdf" ("name" "a.pdf") "<x@y>" NIL "base64" 900 NIL ("attachment" ("filename" "b.pdf")) NIL) "mixed")"#,
        );
        let seen: Vec<(&str, &str, Option<&str>)> = parts
            .iter()
            .map(|part| {
                (
                    part.section.as_str(),
                    part.mime_type.as_str(),
                    part.within.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("1.1", "text/plain", Some("alternative")),
                ("1.2", "text/html", Some("alternative")),
                ("2", "application/pdf", Some("mixed")),
            ]
        );
        assert_eq!(parts[2].filename.as_deref(), Some("b.pdf"));
        assert_eq!(parts[2].disposition.as_deref(), Some("attachment"));
        assert_eq!(parts[2].content_id.as_deref(), Some("<x@y>"));
    }

    #[test]
    fn a_message_in_a_message_is_one_part() {
        let parts = read(
            r#"(("text" "plain" NIL NIL NIL "7bit" 5 1)("message" "rfc822" NIL NIL NIL "7bit" 300 (NIL "Hi" NIL NIL NIL NIL NIL NIL NIL NIL) ("text" "plain" NIL NIL NIL "7bit" 5 1) 9 NIL ("attachment" ("filename" "hi.eml")) NIL) "mixed")"#,
        );
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1].mime_type, "message/rfc822");
        assert_eq!(parts[1].filename.as_deref(), Some("hi.eml"));
    }

    #[test]
    fn puts_split_and_encoded_names_back_together() {
        let named = |parameters: &str| {
            read(&format!(
                r#"("application" "pdf" ({parameters}) NIL NIL "base64" 1)"#
            ))[0]
                .filename
                .clone()
        };
        assert_eq!(
            named(r#""name*" "utf-8''caf%C3%A9.pdf""#).as_deref(),
            Some("café.pdf")
        );
        assert_eq!(
            named(r#""name*0" "quarterly" "name*1" " report.pdf""#).as_deref(),
            Some("quarterly report.pdf")
        );
        assert_eq!(
            named(r#""name*0*" "iso-8859-1''caf%E9" "name*1" ".pdf""#).as_deref(),
            Some("café.pdf")
        );
        assert_eq!(named(r#""charset" "x""#), None);
    }
}
