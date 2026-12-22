//! Folder names, which IMAP carries in its own variant of UTF-7 (RFC 3501, 5.1.3).

use base64::Engine;
use base64::alphabet::IMAP_MUTF7;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

const BASE64: GeneralPurpose = GeneralPurpose::new(
    &IMAP_MUTF7,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::RequireNone),
);

/// `name`, as people read it, the way the server takes it.
pub(crate) fn encode(name: &str) -> String {
    fn close(units: &mut Vec<u8>, encoded: &mut String) {
        if !units.is_empty() {
            encoded.push('&');
            encoded.push_str(&BASE64.encode(&units));
            encoded.push('-');
            units.clear();
        }
    }
    let mut encoded = String::with_capacity(name.len());
    let mut units = Vec::new();
    for character in name.chars() {
        if matches!(character, ' '..='~') {
            close(&mut units, &mut encoded);
            encoded.push(character);
            if character == '&' {
                encoded.push('-');
            }
        } else {
            let mut pair = [0; 2];
            for unit in character.encode_utf16(&mut pair) {
                units.extend_from_slice(&unit.to_be_bytes());
            }
        }
    }
    close(&mut units, &mut encoded);
    encoded
}

/// `name` as people read it. A name that isn't valid modified UTF-7 stays as it is, which is
/// also what a server that sends plain UTF-8 needs.
pub(crate) fn decode(name: &str) -> String {
    try_decode(name).unwrap_or_else(|| name.to_owned())
}

fn try_decode(name: &str) -> Option<String> {
    let mut decoded = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(at) = rest.find('&') {
        decoded.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let end = rest.find('-')?;
        if end == 0 {
            decoded.push('&');
        } else {
            let bytes = BASE64.decode(&rest[..end]).ok()?;
            if bytes.len() % 2 != 0 {
                return None;
            }
            let units: Vec<u16> = bytes
                .as_chunks()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes(*pair))
                .collect();
            decoded.push_str(&String::from_utf16(&units).ok()?);
        }
        rest = &rest[end + 1..];
    }
    decoded.push_str(rest);
    Some(decoded)
}

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    #[test]
    fn decodes_accents_ampersands_and_other_scripts() {
        assert_eq!(decode("INBOX"), "INBOX");
        assert_eq!(decode("Re&AOc-us"), "Reçus");
        assert_eq!(decode("R&-D"), "R&D");
        assert_eq!(
            decode("~peter/mail/&U,BTFw-/&ZeVnLIqe-"),
            "~peter/mail/台北/日本語"
        );
    }

    #[test]
    fn a_name_is_read_back_as_it_was_written() {
        assert_eq!(encode("Reçus"), "Re&AOc-us");
        assert_eq!(encode("R&D"), "R&-D");
        assert_eq!(
            encode("~peter/mail/台北/日本語"),
            "~peter/mail/&U,BTFw-/&ZeVnLIqe-"
        );
        for name in ["Travel", "Été 🎉 2026", "&", "日本"] {
            assert_eq!(decode(&encode(name)), name);
        }
    }

    #[test]
    fn keeps_a_name_that_is_not_modified_utf7() {
        assert_eq!(decode("Q&A"), "Q&A");
        assert_eq!(decode("Reçus"), "Reçus");
    }
}
