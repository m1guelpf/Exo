//! A message's parts by section number, and its `BODYSTRUCTURE` (RFC 3501, 6.4.5 and 7.4.2).

use std::fmt::Write as _;

use mail_parser::{ContentType, Message, MessageParser, MessagePart, MimeHeaders, PartType};

/// The bytes of `section` (`HEADER`, `HEADER.FIELDS (FROM)`, `2.1`, or nothing for the whole
/// message), as they were sent.
pub(super) fn section(raw: &[u8], section: &str) -> Option<Vec<u8>> {
    let upper = section.to_ascii_uppercase();
    let body = header_length(raw);
    if upper.is_empty() {
        return Some(raw.to_vec());
    }
    if upper == "HEADER" {
        return Some(raw[..body].to_vec());
    }
    if upper == "TEXT" {
        return Some(raw[body..].to_vec());
    }
    if let Some(names) = upper.strip_prefix("HEADER.FIELDS (") {
        let names: Vec<&str> = names.trim_end_matches(')').split(' ').collect();
        return Some(fields(&raw[..body], &names));
    }
    let message = MessageParser::default().parse(raw)?;
    let mut part = message.part(0)?;
    for number in upper.split('.') {
        let number: usize = number.parse().ok()?;
        part = match &part.body {
            PartType::Multipart(children) => {
                message.part(*children.get(number.checked_sub(1)?)?)?
            }
            // A message that isn't a multipart is its own part 1.
            _ if number == 1 => part,
            _ => return None,
        };
    }
    raw.get(part.raw_body_offset() as usize..part.raw_end_offset() as usize)
        .map(<[u8]>::to_vec)
}

/// How long the header is, with the empty line after it.
fn header_length(raw: &[u8]) -> usize {
    raw.windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .map_or(raw.len(), |at| at + 4)
}

/// The fields of `header` that `names` asks for, folded as they were, and the empty line.
fn fields(header: &[u8], names: &[&str]) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut keep = false;
    for line in header.split_inclusive(|byte| *byte == b'\n') {
        let continues = matches!(line.first(), Some(b' ' | b'\t'));
        if !continues {
            let name = line.split(|byte| *byte == b':').next().unwrap_or_default();
            keep = names
                .iter()
                .any(|wanted| wanted.as_bytes().eq_ignore_ascii_case(name));
        }
        if keep && line != b"\r\n" {
            kept.extend_from_slice(line);
        }
    }
    kept.extend_from_slice(b"\r\n");
    kept
}

/// The message's `BODYSTRUCTURE`.
pub(super) fn structure(raw: &[u8]) -> String {
    MessageParser::default()
        .parse(raw)
        .and_then(|message| Some(part(&message, message.part(0)?)))
        .unwrap_or_else(|| r#"("text" "plain" NIL NIL NIL "7bit" 0 0 NIL NIL NIL NIL)"#.to_owned())
}

fn part(message: &Message<'_>, this: &MessagePart<'_>) -> String {
    let kind = this.content_type();
    let mut out = String::from("(");
    if let PartType::Multipart(children) = &this.body {
        for child in children.iter().filter_map(|child| message.part(*child)) {
            out.push_str(&part(message, child));
        }
        let subtype = kind.and_then(ContentType::subtype).unwrap_or("mixed");
        let _ = write!(
            out,
            " {} {} NIL NIL NIL)",
            quoted(subtype),
            parameters(kind)
        );
        return out;
    }
    let raw = message.raw_message();
    let body = raw
        .get(this.raw_body_offset() as usize..this.raw_end_offset() as usize)
        .unwrap_or_default();
    let (main, sub) = kind.map_or(("text", "plain"), |kind| {
        (kind.ctype(), kind.subtype().unwrap_or("plain"))
    });
    let id = this.content_id().map_or_else(
        || "NIL".to_owned(),
        |id| quoted(&format!("<{}>", id.trim_matches(['<', '>']))),
    );
    let encoding = this.content_transfer_encoding().unwrap_or("7bit");
    let _ = write!(
        out,
        "{} {} {} {id} NIL {} {}",
        quoted(main),
        quoted(sub),
        parameters(kind),
        quoted(encoding),
        body.len(),
    );
    let lines = body.iter().filter(|byte| **byte == b'\n').count();
    if main.eq_ignore_ascii_case("text") {
        let _ = write!(out, " {lines}");
    } else if main.eq_ignore_ascii_case("message") && sub.eq_ignore_ascii_case("rfc822") {
        let _ = write!(
            out,
            " (NIL NIL NIL NIL NIL NIL NIL NIL NIL NIL) {} {lines}",
            structure(body)
        );
    }
    out.push_str(" NIL ");
    match this.content_disposition() {
        Some(disposition) => {
            let _ = write!(
                out,
                "({} {})",
                quoted(disposition.ctype()),
                parameters(Some(disposition))
            );
        }
        None => out.push_str("NIL"),
    }
    out.push_str(" NIL NIL)");
    out
}

/// The parameters of a header, as a list of names and values, or `NIL`. A value that isn't ASCII
/// is written as it's sent (RFC 2231).
fn parameters(header: Option<&ContentType<'_>>) -> String {
    let attributes = header.and_then(ContentType::attributes).unwrap_or_default();
    if attributes.is_empty() {
        return "NIL".to_owned();
    }
    let pairs: Vec<String> = attributes
        .iter()
        .map(|attribute| {
            if attribute.value.is_ascii() {
                return format!("{} {}", quoted(&attribute.name), quoted(&attribute.value));
            }
            let mut encoded = "utf-8''".to_owned();
            for byte in attribute.value.bytes() {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') {
                    encoded.push(char::from(byte));
                } else {
                    let _ = write!(encoded, "%{byte:02X}");
                }
            }
            format!(
                "{} {}",
                quoted(&format!("{}*", attribute.name)),
                quoted(&encoded)
            )
        })
        .collect();
    format!("({})", pairs.join(" "))
}

/// `text` as a quoted string.
pub(super) fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MESSAGE: &[u8] = b"From: a@icloud.com\r\nSubject: Hi\r\n there\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello\r\n--x\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"a.pdf\"\r\n\r\nAAAA\r\n--x--\r\n";

    #[test]
    fn finds_sections() {
        let get = |name: &str| String::from_utf8(section(MESSAGE, name).unwrap()).unwrap();
        assert_eq!(
            get("HEADER.FIELDS (SUBJECT)"),
            "Subject: Hi\r\n there\r\n\r\n"
        );
        assert_eq!(get("1").trim_end(), "Hello");
        assert_eq!(get("2").trim_end(), "AAAA");
        assert_eq!(get("").as_bytes(), MESSAGE);
        assert!(section(MESSAGE, "3").is_none());
    }

    #[test]
    fn describes_the_parts() {
        let structure = structure(MESSAGE);
        assert!(
            structure.starts_with(r#"(("text" "plain" ("charset" "utf-8") NIL NIL "7bit" "#),
            "{structure}"
        );
        assert!(
            structure.contains(r#"("attachment" ("filename" "a.pdf"))"#),
            "{structure}"
        );
    }
}
