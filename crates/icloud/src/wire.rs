//! IMAP's response syntax (RFC 3501, section 9): atoms, strings, literals and lists.

use crate::error::Error;

/// How deep lists may nest, which bounds the parser's recursion. A message's structure nests a
/// list for each multipart in a multipart.
const MAX_DEPTH: usize = 100;

/// One value of a response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Value {
    Nil,
    /// A bare word: a keyword, a number, a flag, or a section's name (`BODY[HEADER]<0>`).
    Atom(String),
    /// A quoted string or a literal.
    Text(Vec<u8>),
    List(Vec<Value>),
}

impl Value {
    /// The atom's or string's text. Bytes that aren't UTF-8 are replaced.
    pub fn text(&self) -> Option<String> {
        match self {
            Self::Atom(atom) => Some(atom.clone()),
            Self::Text(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
            Self::Nil | Self::List(_) => None,
        }
    }

    /// The atom's or string's bytes.
    pub fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            Self::Atom(atom) => Some(atom.into_bytes()),
            Self::Text(bytes) => Some(bytes),
            Self::Nil | Self::List(_) => None,
        }
    }

    /// The number the atom or string spells.
    pub fn number<T: std::str::FromStr>(&self) -> Option<T> {
        self.text()?.parse().ok()
    }

    /// The list's values.
    pub fn list(&self) -> Option<&[Value]> {
        match self {
            Self::List(values) => Some(values),
            _ => None,
        }
    }

    /// Whether it's the atom `word`, in any case.
    pub fn is(&self, word: &str) -> bool {
        matches!(self, Self::Atom(atom) if atom.eq_ignore_ascii_case(word))
    }
}

/// How many bytes follow `line`, when it ends by announcing a literal (`{42}`).
pub(crate) fn literal_length(line: &[u8]) -> Option<usize> {
    let line = line.strip_suffix(b"\n")?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let line = line.strip_suffix(b"}")?;
    let open = line.iter().rposition(|byte| *byte == b'{')?;
    std::str::from_utf8(&line[open + 1..]).ok()?.parse().ok()
}

/// Every value of `response`, which holds its literals' bytes in place.
pub(crate) fn parse(response: &[u8]) -> Result<Vec<Value>, Error> {
    let mut parser = Parser {
        bytes: response,
        at: 0,
    };
    parser.values(0)
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    /// The values up to the list's end, or the response's when `depth` is 0.
    fn values(&mut self, depth: usize) -> Result<Vec<Value>, Error> {
        if depth > MAX_DEPTH {
            return Err(self.unexpected("lists nested too deep"));
        }
        let mut values = Vec::new();
        loop {
            match self.bytes.get(self.at) {
                None | Some(b'\r' | b'\n') if depth == 0 => return Ok(values),
                None => return Err(self.unexpected("a list that doesn't end")),
                Some(b')') if depth > 0 => {
                    self.at += 1;
                    return Ok(values);
                }
                Some(b' ' | b'\r' | b'\n') => self.at += 1,
                Some(b'(') => {
                    self.at += 1;
                    values.push(Value::List(self.values(depth + 1)?));
                }
                Some(b'"') => values.push(self.quoted()?),
                Some(b'{') => values.push(self.literal()?),
                Some(_) => values.push(self.atom()),
            }
        }
    }

    fn quoted(&mut self) -> Result<Value, Error> {
        self.at += 1;
        let mut text = Vec::new();
        while let Some(&byte) = self.bytes.get(self.at) {
            self.at += 1;
            match byte {
                b'"' => return Ok(Value::Text(text)),
                b'\\' => {
                    if let Some(&escaped) = self.bytes.get(self.at) {
                        text.push(escaped);
                        self.at += 1;
                    }
                }
                _ => text.push(byte),
            }
        }
        Err(self.unexpected("a string that doesn't end"))
    }

    fn literal(&mut self) -> Result<Value, Error> {
        let rest = &self.bytes[self.at..];
        let line = rest
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|end| &rest[..=end]);
        let Some((line, length)) = line.and_then(|line| Some((line, literal_length(line)?))) else {
            // A stray brace: a word like any other.
            return Ok(self.atom());
        };
        let start = self.at + line.len();
        let end = start.saturating_add(length);
        let Some(bytes) = self.bytes.get(start..end) else {
            return Err(self.unexpected("a literal cut short"));
        };
        self.at = end;
        Ok(Value::Text(bytes.to_vec()))
    }

    /// A word. A section's name goes to its closing bracket, whatever is in between.
    fn atom(&mut self) -> Value {
        let start = self.at;
        let mut brackets = 0_usize;
        while let Some(&byte) = self.bytes.get(self.at) {
            match byte {
                b'\r' | b'\n' => break,
                b'[' => brackets += 1,
                b']' => brackets = brackets.saturating_sub(1),
                b' ' | b'(' | b')' if brackets == 0 && self.at > start => break,
                _ => {}
            }
            self.at += 1;
        }
        let atom = String::from_utf8_lossy(&self.bytes[start..self.at]).into_owned();
        if atom.eq_ignore_ascii_case("NIL") {
            Value::Nil
        } else {
            Value::Atom(atom)
        }
    }

    fn unexpected(&self, what: &str) -> Error {
        let near = &self.bytes[self.at.min(self.bytes.len()).saturating_sub(40)..];
        let near = String::from_utf8_lossy(&near[..near.len().min(80)]).into_owned();
        Error::Protocol(format!("{what} near {near:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(word: &str) -> Value {
        Value::Atom(word.to_owned())
    }

    fn text(text: &str) -> Value {
        Value::Text(text.as_bytes().to_vec())
    }

    #[test]
    fn reads_atoms_strings_lists_and_nil() {
        assert_eq!(
            parse(b"* LIST (\\HasNoChildren \\Sent) \"/\" \"Sent \\\"x\\\" Messages\"\r\n")
                .unwrap(),
            [
                atom("*"),
                atom("LIST"),
                Value::List(vec![atom("\\HasNoChildren"), atom("\\Sent")]),
                text("/"),
                text("Sent \"x\" Messages"),
            ]
        );
        assert_eq!(
            parse(b"((nil 1)(2)())").unwrap(),
            [Value::List(vec![
                Value::List(vec![Value::Nil, atom("1")]),
                Value::List(vec![atom("2")]),
                Value::List(vec![]),
            ])]
        );
    }

    #[test]
    fn keeps_a_sections_name_whole_and_a_literals_bytes_as_they_are() {
        let response = b"* 1 FETCH (BODY[HEADER.FIELDS (FROM TO)] {7}\r\na)b\r\n(\" UID 9)\r\n";
        let values = parse(response).unwrap();
        assert_eq!(
            values[3].list().unwrap(),
            [
                atom("BODY[HEADER.FIELDS (FROM TO)]"),
                text("a)b\r\n(\""),
                atom("UID"),
                atom("9"),
            ]
        );
    }

    #[test]
    fn finds_the_length_of_a_literal() {
        assert_eq!(literal_length(b"* 1 FETCH (BODY[] {42}\r\n"), Some(42));
        assert_eq!(literal_length(b"* OK {no}\r\n"), None);
        assert_eq!(literal_length(b"* OK done\r\n"), None);
    }

    #[test]
    fn refuses_what_is_cut_short_or_nested_without_end() {
        assert!(parse(b"(1 2").is_err());
        assert!(parse(b"\"abc").is_err());
        assert!(parse(b"{10}\r\nabc").is_err());
        assert!(parse(&[b'('; 5000]).is_err());
    }
}
