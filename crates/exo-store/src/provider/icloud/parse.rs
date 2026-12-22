//! Messages as IMAP has them (headers, structure and parts, each still encoded) as the rows the
//! store keeps.

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use icloud::Part;
use jiff::Timestamp;
use mail_parser::decoders::charsets::map::charset_decoder;
use mail_parser::decoders::quoted_printable::quoted_printable_decode;
use mail_parser::{HeaderValue, MessageParser};
use toasty::Json;

use super::folders::Folders;
use super::index::{Headers, Indexed};
use crate::db::{AttachmentRow, BodyRow, Mailbox, MessageRow};
use crate::model::Header;
use crate::provider::Parsed;
use crate::provider::gmail::parse::{default_name, shown_content_ids};
use crate::provider::outlook::parse::snippet;
use crate::sync::ROW_HEADERS;

/// The `FETCH` items [`identity`] is read from.
pub(super) const IDENTITY: &str = "UID BODY.PEEK[HEADER.FIELDS (MESSAGE-ID REFERENCES IN-REPLY-TO \
FROM SUBJECT LIST-ID LIST-UNSUBSCRIBE PRECEDENCE AUTO-SUBMITTED)]";

/// Characters of a snippet, as many as Gmail's have.
const SNIPPET: usize = 200;

/// The `FETCH` items a message is read from: every header or those its row reads, and its
/// structure.
pub(super) fn items(full: bool) -> String {
    if full {
        "UID BODYSTRUCTURE BODY.PEEK[HEADER]".to_owned()
    } else {
        let fields = ROW_HEADERS.join(" ").to_ascii_uppercase();
        format!("UID BODYSTRUCTURE BODY.PEEK[HEADER.FIELDS ({fields})]")
    }
}

/// Who a message is, from the headers [`IDENTITY`] asks for.
pub(super) fn identity(header: &[u8]) -> Headers {
    let headers = headers(header);
    let get = |name: &str| value(&headers, name);
    let message_id = get("Message-ID").and_then(|id| message_ids(id).into_iter().next());
    let mut references = get("References").map(message_ids).unwrap_or_default();
    // The last is the nearest, and what a message answers is nearer than anything.
    if let Some(answered) = get("In-Reply-To").and_then(|id| message_ids(id).into_iter().next()) {
        references.retain(|id| *id != answered);
        references.push(answered);
    }
    references.retain(|id| message_id.as_ref() != Some(id));
    let says = |name: &str, words: &[&str]| {
        get(name).is_some_and(|value| {
            let value = value.trim().to_ascii_lowercase();
            words.iter().any(|word| value.starts_with(word))
        })
    };
    Headers {
        bulk: get("List-Id").is_some()
            || get("List-Unsubscribe").is_some()
            || says("Precedence", &["bulk", "list", "junk"])
            || says("Auto-Submitted", &["auto-generated"]),
        message_id,
        references,
        sender: get("From").unwrap_or_default().to_owned(),
        subject: get("Subject").unwrap_or_default().to_owned(),
    }
}

/// The ids in a `Message-ID`, `In-Reply-To` or `References`, without their angle brackets. Some
/// senders leave the brackets out, and some put words around them.
pub(super) fn message_ids(value: &str) -> Vec<String> {
    if !value.contains('<') {
        return value.split_whitespace().map(str::to_owned).collect();
    }
    value
        .split('<')
        .skip(1)
        .filter_map(|rest| rest.split_once('>'))
        .map(|(id, _)| id.split_whitespace().collect::<String>())
        .filter(|id| !id.is_empty())
        .collect()
}

/// The headers of a header block, unfolded and with their encoded words decoded.
pub(super) fn headers(block: &[u8]) -> Vec<Header> {
    let mut whole = block.to_vec();
    if !whole.ends_with(b"\r\n\r\n") {
        whole.extend_from_slice(b"\r\n\r\n");
    }
    let Some(message) = MessageParser::default().parse(&whole) else {
        return Vec::new();
    };
    let text = |from: u32, to: u32| {
        whole
            .get(from as usize..to as usize)
            .map(String::from_utf8_lossy)
            .unwrap_or_default()
    };
    message
        .headers()
        .iter()
        .map(|header| {
            let name = text(header.offset_field, header.offset_start);
            let raw = text(header.offset_start, header.offset_end);
            Header {
                name: name.trim_end().trim_end_matches(':').trim().to_owned(),
                value: decoded(&raw, &header.value),
            }
        })
        .collect()
}

/// Header `name`'s value among `headers`.
pub(super) fn value<'a>(headers: &'a [Header], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case(name))
        .map(|header| header.value.as_str())
}

/// A header's value as it reads: `raw` on one line, or what's in its encoded words as `parsed`
/// has it.
fn decoded(raw: &str, parsed: &HeaderValue<'_>) -> String {
    let line = raw.replace(['\r', '\n'], "");
    let line = line.trim();
    if !line.contains("=?") {
        return line.to_owned();
    }
    match parsed {
        HeaderValue::Text(text) => text.to_string(),
        HeaderValue::TextList(texts) => texts.join(", "),
        HeaderValue::Address(addresses) => addresses
            .iter()
            .map(|address| {
                Mailbox {
                    name: address.name.as_deref().map(str::to_owned),
                    email: address.address.as_deref().unwrap_or_default().to_owned(),
                }
                .to_string()
            })
            .collect::<Vec<_>>()
            .join(", "),
        _ => line.to_owned(),
    }
}

/// Encoded words in `text` (a file's name), decoded.
fn words(text: &str) -> String {
    if !text.contains("=?") {
        return text.to_owned();
    }
    let header = format!("Subject: {}\r\n\r\n", text.replace(['\r', '\n'], " "));
    MessageParser::default()
        .parse(header.as_bytes())
        .and_then(|message| message.subject().map(str::to_owned))
        .unwrap_or_else(|| text.to_owned())
}

/// Whether `part` is the message's text, and not a file.
pub(super) fn is_body(part: &Part) -> bool {
    matches!(part.mime_type.as_str(), "text/html" | "text/plain")
        && part.disposition.as_deref() != Some("attachment")
        && part.filename.as_deref().is_none_or(str::is_empty)
}

/// The part a snippet is read from: the first plain text, or else the first HTML.
pub(super) fn preview(parts: &[Part]) -> Option<&Part> {
    let first = |mime_type: &str| {
        parts
            .iter()
            .find(|part| is_body(part) && part.mime_type == mime_type)
    };
    first("text/plain")
        .filter(|part| part.size > 0)
        .or_else(|| first("text/html"))
}

/// What was read of a message.
pub(super) struct Read<'a> {
    pub indexed: &'a Indexed,
    pub header: &'a [u8],
    pub parts: &'a [Part],
    /// The text parts read, each by section, still encoded: all of them for a message in full,
    /// the start of its [`preview`] for a row.
    pub texts: &'a [(String, Vec<u8>)],
    pub full: bool,
}

/// `read` as the store's rows.
pub(super) fn parse(read: &Read<'_>, folders: &Folders) -> Parsed {
    let id = read.indexed.id.clone();
    let headers = headers(read.header);
    let header = |name: &str| value(&headers, name).map(str::to_owned);
    let mailboxes = |name: &str| {
        value(&headers, name)
            .map(Mailbox::parse_list)
            .unwrap_or_default()
    };
    let text_of = |part: &Part| {
        read.texts
            .iter()
            .find(|(section, _)| *section == part.section)
            .map(|(_, bytes)| text(part, bytes))
    };
    let bodies = |mime_type: &str| -> Vec<String> {
        read.parts
            .iter()
            .filter(|part| is_body(part) && part.mime_type == mime_type)
            .filter_map(text_of)
            .collect()
    };
    let (html, plain) = if read.full {
        (bodies("text/html"), bodies("text/plain"))
    } else {
        (Vec::new(), Vec::new())
    };
    let shown = shown_content_ids(&html);
    let attachments: Vec<AttachmentRow> = read
        .parts
        .iter()
        .filter(|part| !is_body(part))
        .map(|part| {
            let content_id = part
                .content_id
                .as_deref()
                .and_then(|id| message_ids(id).into_iter().next());
            AttachmentRow {
                message_id: id.clone(),
                part_id: part.section.clone(),
                // How it's encoded, which reading it needs to know.
                attachment_id: Some(part.encoding.clone()),
                filename: part
                    .filename
                    .as_deref()
                    .map(words)
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| default_name(&part.mime_type)),
                mime_type: part.mime_type.clone(),
                size: decoded_size(part),
                // As for Gmail: a file is inline when the HTML shows it, whatever it says.
                inline: content_id
                    .as_deref()
                    .is_some_and(|cid| shown.contains(&cid.to_ascii_lowercase())),
                content_id,
            }
        })
        .collect();
    let calendar = read
        .parts
        .iter()
        .any(|part| part.mime_type == "text/calendar");
    let joined = |parts: Vec<String>| (!parts.is_empty()).then(|| parts.join("\n"));
    let start = preview(read.parts).and_then(|part| Some((part, text_of(part)?)));
    let snippet = start.map_or_else(String::new, |(part, start)| {
        let text = if part.mime_type == "text/html" {
            crate::search::whole_text(Some(&start), None)
        } else {
            start
        };
        shortened(&text)
    });
    Parsed {
        message: MessageRow {
            id: id.clone(),
            thread_id: read.indexed.thread.clone(),
            version: read.indexed.version,
            internal_date: read.indexed.date,
            label_ids: folders.labels(read.indexed),
            subject: header("Subject").unwrap_or_default(),
            snippet,
            sender: Json(mailboxes("From").into_iter().next()),
            sender_raw: header("From").unwrap_or_default(),
            to: Json(mailboxes("To")),
            cc: Json(mailboxes("Cc")),
            bcc: Json(mailboxes("Bcc")),
            reply_to: Json(mailboxes("Reply-To")),
            rfc822_id: read.indexed.message_id.clone(),
            in_reply_to: value(&headers, "In-Reply-To")
                .and_then(|id| message_ids(id).into_iter().next()),
            references: value(&headers, "References")
                .map(message_ids)
                .unwrap_or_default(),
            list_id: header("List-Id"),
            list_unsubscribe: header("List-Unsubscribe"),
            list_unsubscribe_post: header("List-Unsubscribe-Post"),
            headers: Json(headers.clone()),
            size: read.indexed.size,
            has_attachments: calendar || attachments.iter().any(|attachment| !attachment.inline),
        },
        attachments: if read.full { attachments } else { Vec::new() },
        body: read.full.then(|| BodyRow {
            message_id: id,
            html: joined(html),
            text: joined(plain),
            visible: None,
        }),
    }
}

/// The files of a message with `parts`, for a search that asks about them.
pub(super) fn files(message: &str, parts: &[Part]) -> Vec<AttachmentRow> {
    parts
        .iter()
        .filter(|part| !is_body(part))
        .map(|part| AttachmentRow {
            message_id: message.to_owned(),
            part_id: part.section.clone(),
            attachment_id: None,
            filename: part.filename.as_deref().map(words).unwrap_or_default(),
            mime_type: part.mime_type.clone(),
            size: decoded_size(part),
            // The HTML isn't here to say, and what has a Content-ID is there to be shown.
            inline: part.content_id.is_some() && part.disposition.as_deref() != Some("attachment"),
            content_id: None,
        })
        .collect()
}

/// The start of `text` on one line, escaped.
fn shortened(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    snippet(&line.chars().take(SNIPPET).collect::<String>())
}

/// About how big `part` is once decoded.
fn decoded_size(part: &Part) -> u32 {
    if part.encoding == "base64" {
        // Lines of 76 characters and a line break, for 57 bytes each.
        u32::try_from(u64::from(part.size) * 57 / 78).unwrap_or(u32::MAX)
    } else {
        part.size
    }
}

/// `part`'s text, from its `bytes` as sent (or the start of them).
pub(super) fn text(part: &Part, bytes: &[u8]) -> String {
    let bytes = decode(&part.encoding, bytes);
    let charset = part.charset.as_deref().unwrap_or("utf-8").trim();
    let unicode = ["utf-8", "utf8", "us-ascii"]
        .iter()
        .any(|name| charset.eq_ignore_ascii_case(name));
    if unicode {
        return match String::from_utf8(bytes) {
            Ok(text) => text,
            // Cut in the middle of a character, or not what it says it is. The first is far
            // more common, and the second reads as well as it can.
            Err(error) => String::from_utf8_lossy(error.as_bytes())
                .trim_end_matches('\u{fffd}')
                .to_owned(),
        };
    }
    match charset_decoder(charset.as_bytes()) {
        Some(decoder) => decoder(&bytes),
        None => String::from_utf8_lossy(&bytes).into_owned(),
    }
}

/// `bytes`, decoded from transfer encoding `encoding`.
pub(super) fn decode(encoding: &str, bytes: &[u8]) -> Vec<u8> {
    match encoding.to_ascii_lowercase().as_str() {
        "base64" => base64_decoded(bytes),
        "quoted-printable" => {
            // The start of a part may end in the middle of an escape.
            let whole = match bytes {
                [head @ .., b'='] | [head @ .., b'=', _] => head,
                all => all,
            };
            quoted_printable_decode(whole).unwrap_or_else(|| bytes.to_vec())
        }
        _ => bytes.to_vec(),
    }
}

/// Base64 as mail has it: with line breaks, perhaps cut short, and up to its first padding.
fn base64_decoded(bytes: &[u8]) -> Vec<u8> {
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    let mut clean: Vec<u8> = bytes
        .iter()
        .copied()
        .take_while(|byte| *byte != b'=')
        .filter(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
        .collect();
    // One character alone is less than a byte.
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    LENIENT.decode(&clean).unwrap_or_default()
}

/// `raw`, an RFC 822 message, in its headers and the rest, the blank line with the headers.
pub(super) fn split_header(raw: &[u8]) -> (&[u8], &[u8]) {
    let end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 4)
        .or_else(|| {
            raw.windows(2)
                .position(|window| window == b"\n\n")
                .map(|at| at + 2)
        })
        .unwrap_or(raw.len());
    raw.split_at(end)
}

/// `raw` as it goes to its recipients: without its `Bcc`, which is nobody else's business.
pub(super) fn without_bcc(raw: &[u8]) -> Vec<u8> {
    let (header, body) = split_header(raw);
    let mut out = Vec::with_capacity(raw.len());
    let mut dropping = false;
    for line in header.split_inclusive(|byte| *byte == b'\n') {
        let folded = matches!(line.first(), Some(b' ' | b'\t'));
        if !folded {
            dropping = line
                .get(..4)
                .is_some_and(|name| name.eq_ignore_ascii_case(b"bcc:"));
        }
        if !dropping {
            out.extend_from_slice(line);
        }
    }
    out.extend_from_slice(body);
    out
}

/// A date for the log and the source viewer.
pub(super) fn shown_date(ms: i64) -> String {
    Timestamp::from_millisecond(ms).map_or_else(|_| ms.to_string(), |date| date.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::labels::{CATEGORY_PERSONAL, INBOX, UNREAD};

    fn part(section: &str, mime_type: &str) -> Part {
        Part {
            section: section.into(),
            mime_type: mime_type.into(),
            encoding: "7bit".into(),
            size: 10,
            ..Part::default()
        }
    }

    fn indexed() -> Indexed {
        Indexed {
            row: 1,
            folder: "INBOX".into(),
            uid: 3,
            date: 1_700_000_000_000,
            size: 900,
            flags: Vec::new(),
            id: "m1".into(),
            thread: "t1".into(),
            message_id: Some("a@x".into()),
            sender: String::new(),
            subject: String::new(),
            bulk: false,
            version: 7,
        }
    }

    fn folders() -> Folders {
        Folders::new(&[icloud::Folder {
            name: "INBOX".into(),
            title: "INBOX".into(),
            delimiter: Some('/'),
            attributes: Vec::new(),
        }])
    }

    #[test]
    fn identity_is_read_from_whatever_headers_there_are() {
        let read = identity(
            b"Message-ID: <c@x>\r\nReferences: <a@x>\r\n <b@x><b2@x>\r\nIn-Reply-To: \
Your message <b@x>\r\nFrom: Ann <ann@x.com>\r\n\r\n",
        );
        assert_eq!(read.message_id.as_deref(), Some("c@x"));
        assert_eq!(read.references, ["a@x", "b2@x", "b@x"]);
        assert!(!read.bulk);
        assert!(identity(b"List-Unsubscribe: <mailto:u@x>\r\n\r\n").bulk);
        assert!(identity(b"Precedence: Bulk\r\n\r\n").bulk);
        assert!(!identity(b"Auto-Submitted: no\r\n\r\n").bulk);
        assert_eq!(identity(b"\r\n"), Headers::default());
    }

    #[test]
    fn a_row_has_its_headers_decoded_and_its_snippet() {
        let mut text = part("1", "text/plain");
        text.encoding = "quoted-printable".into();
        let read = Read {
            indexed: &indexed(),
            header:
                b"From: =?utf-8?Q?Jos=C3=A9?= <jose@x.com>\r\nSubject: =?utf-8?B?Q2Fmw6k=?=\r\n\
To: ann@x.com,\r\n \"Bo, Jr\" <bo@x.com>\r\n\r\n",
            parts: &[text],
            texts: &[("1".into(), b"It=E2=80=99s <here>=\r\n & ready=C3".to_vec())],
            full: false,
        };
        let row = parse(&read, &folders());
        assert!(row.body.is_none() && row.attachments.is_empty());
        let row = row.message;
        assert_eq!(row.subject, "Café");
        assert_eq!(
            row.sender.0.as_ref().map(|from| from.email.as_str()),
            Some("jose@x.com")
        );
        assert_eq!(
            row.sender.0.as_ref().and_then(|from| from.name.as_deref()),
            Some("José")
        );
        assert_eq!(row.to.len(), 2);
        assert_eq!(row.snippet, "It’s &lt;here&gt; &amp; ready");
        assert_eq!(row.label_ids, [INBOX, UNREAD, CATEGORY_PERSONAL]);
        assert_eq!((row.version, row.size), (7, 900));
    }

    #[test]
    fn a_whole_message_has_its_bodies_and_files() {
        let html = part("1.2", "text/html");
        let mut shown = part("2", "image/png");
        shown.content_id = Some("<Pic@x>".into());
        shown.disposition = Some("attachment".into());
        let mut file = part("3", "application/pdf");
        file.filename = Some("=?utf-8?Q?r=C3=A9sum=C3=A9.pdf?=".into());
        file.encoding = "base64".into();
        file.size = 780;
        let read = Read {
            indexed: &indexed(),
            header: b"Subject: x\r\n\r\n",
            parts: &[part("1.1", "text/plain"), html, shown, file],
            texts: &[
                ("1.1".into(), b"hello".to_vec()),
                (
                    "1.2".into(),
                    b"<p>hello <img src=\"cid:pic@x\"></p>".to_vec(),
                ),
            ],
            full: true,
        };
        let parsed = parse(&read, &folders());
        let body = parsed.body.expect("in full");
        assert_eq!(body.text.as_deref(), Some("hello"));
        assert!(body.html.is_some_and(|html| html.starts_with("<p>")));
        let [shown, file] = &parsed.attachments[..] else {
            panic!("two files");
        };
        assert!(shown.inline && !file.inline);
        assert_eq!(file.filename, "résumé.pdf");
        assert_eq!((file.part_id.as_str(), file.size), ("3", 570));
        assert!(parsed.message.has_attachments);
        assert_eq!(parsed.message.snippet, "hello");
    }

    #[test]
    fn parts_are_decoded_even_when_cut_short() {
        assert_eq!(decode("base64", b"aGVs\r\nbG8="), b"hello");
        assert_eq!(decode("BASE64", b"aGVsbG8gd"), b"hello ");
        assert_eq!(decode("quoted-printable", b"a=3D=\r\nb=4"), b"a=b");
        assert_eq!(decode("8bit", b"as is"), b"as is");
        let mut latin = part("1", "text/plain");
        latin.charset = Some("ISO-8859-1".into());
        assert_eq!(text(&latin, b"caf\xe9"), "café");
    }

    #[test]
    fn bcc_stays_with_the_sender() {
        let raw = b"To: a@x\r\nBcc: b@x,\r\n c@x\r\nSubject: s\r\n\r\nBcc: in the text\r\n";
        assert_eq!(
            without_bcc(raw),
            b"To: a@x\r\nSubject: s\r\n\r\nBcc: in the text\r\n"
        );
    }
}
