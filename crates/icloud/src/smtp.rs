//! Sending a message through iCloud's outgoing server (RFC 5321).

use base64::Engine;
use base64::prelude::BASE64_STANDARD;

use crate::endpoints::{Security, Server};
use crate::error::Error;
use crate::net::Stream;

/// The outgoing server's answer to a command.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code} {text}")]
pub struct Reply {
    /// The three-digit code: 4xx is worth trying again later, and 5xx isn't.
    pub code: u16,
    /// The explanation, its enhanced code (`5.1.1`) included.
    pub text: String,
}

impl Reply {
    /// The enhanced status code the explanation starts with (`5.2.3`), when there's one.
    #[must_use]
    pub fn enhanced(&self) -> Option<&str> {
        let word = self.text.split(' ').next()?;
        let mut fields = word.split('.');
        let digits =
            |field: &str| !field.is_empty() && field.bytes().all(|byte| byte.is_ascii_digit());
        let valid = fields
            .by_ref()
            .take(3)
            .filter(|field| digits(field))
            .count()
            == 3
            && fields.next().is_none();
        valid.then_some(word)
    }
}

/// Sends `message` from `from` to `to` through `server`, signed in as `user`. The server has the
/// message once this succeeds.
pub(crate) async fn send(
    server: &Server,
    user: &str,
    password: &str,
    from: &str,
    to: &[String],
    message: &[u8],
) -> Result<(), Error> {
    let (mut connection, offers) = Connection::open(server, user, password).await?;
    let offers = |name: &str| offers.iter().any(|offer| offer.eq_ignore_ascii_case(name));
    let mut sender = format!("MAIL FROM:<{}>", path(from)?);
    if !message.is_ascii() && offers("8BITMIME") {
        sender.push_str(" BODY=8BITMIME");
    }
    if offers("SMTPUTF8") && !(from.is_ascii() && to.iter().all(|to| to.is_ascii())) {
        sender.push_str(" SMTPUTF8");
    }
    connection.ask(&sender, 250).await?;
    for to in to {
        connection
            .ask(&format!("RCPT TO:<{}>", path(to)?), 250)
            .await?;
    }
    connection.ask("DATA", 354).await?;
    connection.0.write(&stuffed(message)).await?;
    connection.0.flush().await?;
    connection.expect(250).await?;
    // It's sent, whatever becomes of the goodbye.
    let _ = connection.0.write(b"QUIT\r\n").await;
    let _ = connection.0.flush().await;
    Ok(())
}

/// Which of `addresses` `server` lets `user` send from. It's asked as for a message, which is
/// then given up, so nothing goes out. One the server can't say about now counts as allowed.
pub(crate) async fn senders(
    server: &Server,
    user: &str,
    password: &str,
    addresses: &[String],
) -> Result<Vec<String>, Error> {
    let (mut connection, _) = Connection::open(server, user, password).await?;
    let mut allowed = Vec::new();
    for address in addresses {
        // What isn't an address isn't one to send from.
        let Ok(address) = path(address) else { continue };
        match connection.ask(&format!("MAIL FROM:<{address}>"), 250).await {
            Ok(_) => allowed.push(address.to_owned()),
            Err(Error::Smtp(reply)) if reply.code == 421 => return Err(Error::Smtp(reply)),
            Err(Error::Smtp(reply)) if reply.code < 500 => allowed.push(address.to_owned()),
            Err(Error::Smtp(_)) => {}
            Err(error) => return Err(error),
        }
        connection.ask("RSET", 250).await?;
    }
    let _ = connection.0.write(b"QUIT\r\n").await;
    let _ = connection.0.flush().await;
    Ok(allowed)
}

struct Connection(Stream);

impl Connection {
    /// A connection to `server` signed in as `user`, and what the server offers.
    async fn open(
        server: &Server,
        user: &str,
        password: &str,
    ) -> Result<(Self, Vec<String>), Error> {
        let mut connection = Connection(Stream::connect(server).await?);
        connection.expect(220).await?;
        let mut offers = connection.hello().await?;
        if server.security == Security::StartTls {
            connection.ask("STARTTLS", 220).await?;
            connection = Connection(connection.0.secure(&server.host).await?);
            offers = connection.hello().await?;
        }
        let secret = BASE64_STANDARD.encode(format!("\0{user}\0{password}"));
        match connection.ask(&format!("AUTH PLAIN {secret}"), 235).await {
            // 454 is an outage. The rest is about the password.
            Err(Error::Smtp(reply)) if reply.code != 454 && reply.code != 421 => {
                return Err(Error::Unauthorized(reply.to_string()));
            }
            other => other?,
        };
        Ok((connection, offers))
    }

    /// Introduces Exo, and returns the server's extensions by name.
    async fn hello(&mut self) -> Result<Vec<String>, Error> {
        let reply = self.ask("EHLO [127.0.0.1]", 250).await?;
        Ok(reply
            .text
            .lines()
            .skip(1)
            .filter_map(|line| line.split(' ').next())
            .map(str::to_owned)
            .collect())
    }

    async fn ask(&mut self, command: &str, code: u16) -> Result<Reply, Error> {
        self.0.write(format!("{command}\r\n").as_bytes()).await?;
        self.0.flush().await?;
        self.expect(code).await
    }

    /// Reads a reply, which has to be `code`. Any 25x is as good as 250.
    async fn expect(&mut self, code: u16) -> Result<Reply, Error> {
        let mut lines = Vec::new();
        loop {
            let mut line = Vec::new();
            self.0.read_line(&mut line).await?;
            let line = String::from_utf8_lossy(&line).trim_end().to_owned();
            let answered = line
                .get(..3)
                .and_then(|digits| digits.parse::<u16>().ok())
                .ok_or_else(|| Error::Protocol(line.clone()))?;
            lines.push(line.get(4..).unwrap_or_default().to_owned());
            if line.as_bytes().get(3) == Some(&b'-') {
                continue;
            }
            let reply = Reply {
                code: answered,
                text: lines.join("\n"),
            };
            return if answered == code || (code == 250 && answered / 10 == 25) {
                Ok(reply)
            } else {
                Err(Error::Smtp(reply))
            };
        }
    }
}

/// `address` as it goes between angle brackets. One that would end them, or the command, is
/// refused as the server would refuse it.
fn path(address: &str) -> Result<&str, Error> {
    let broken = |character: char| {
        character.is_control() || character.is_whitespace() || matches!(character, '<' | '>')
    };
    if address.is_empty() || address.contains(broken) {
        return Err(Error::Smtp(Reply {
            code: 553,
            text: format!("5.1.3 {address:?} isn't an address"),
        }));
    }
    Ok(address)
}

/// `message` as `DATA` takes it: every line ended with CR LF, a dot doubled at the start of one,
/// and the lone dot at the end.
fn stuffed(message: &[u8]) -> Vec<u8> {
    let mut stuffed = Vec::with_capacity(message.len() + message.len() / 40 + 5);
    let body = message.strip_suffix(b"\n").unwrap_or(message);
    for line in body.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.first() == Some(&b'.') {
            stuffed.push(b'.');
        }
        stuffed.extend_from_slice(line);
        stuffed.extend_from_slice(b"\r\n");
    }
    stuffed.extend_from_slice(b".\r\n");
    stuffed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_lines_and_doubles_leading_dots() {
        assert_eq!(
            stuffed(b"A: b\r\n\r\n.hidden\n..\r\nend"),
            b"A: b\r\n\r\n..hidden\r\n...\r\nend\r\n.\r\n"
        );
        assert_eq!(stuffed(b"x\r\n"), b"x\r\n.\r\n");
    }

    #[test]
    fn refuses_an_address_that_would_say_something_else() {
        assert!(path("ada@icloud.com").is_ok());
        assert!(path("ada@icloud.com>\r\nRCPT TO:<eve@example.com").is_err());
        assert!(path("").is_err());
    }

    #[test]
    fn reads_enhanced_codes() {
        let reply = |text: &str| Reply {
            code: 550,
            text: text.to_owned(),
        };
        assert_eq!(reply("5.1.1 No such user").enhanced(), Some("5.1.1"));
        assert_eq!(reply("No such user").enhanced(), None);
    }
}
