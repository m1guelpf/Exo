//! The outgoing server (RFC 5321), which delivers to the mailbox itself and nowhere else.

use std::collections::BTreeSet;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::{Failure, MAX_MESSAGE, Sent, Shared, lock, plain};

/// Serves one connection.
pub(super) async fn serve(stream: TcpStream, state: Shared) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut admitted = false;
    let mut from = String::new();
    let mut to: Vec<String> = Vec::new();
    writer.write_all(b"220 mock ESMTP\r\n").await?;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let line = line.trim_end();
        let word = line.split(' ').next().unwrap_or_default().to_uppercase();
        let failure = lock(&state).failure(&word);
        let reply = match (word.as_str(), &failure) {
            (_, Some(Failure::HungUp)) => return Ok(()),
            (_, Some(Failure::Refused(reply))) => (*reply).to_owned(),
            ("EHLO", _) => format!(
                "250-mock\r\n250-SIZE {MAX_MESSAGE}\r\n250-8BITMIME\r\n250-ENHANCEDSTATUSCODES\r\n250 AUTH PLAIN"
            ),
            ("AUTH", _) => {
                admitted = line
                    .rsplit(' ')
                    .next()
                    .and_then(plain)
                    .is_some_and(|(user, password)| lock(&state).admits(&user, &password));
                if admitted {
                    "235 2.7.0 Authentication successful".to_owned()
                } else {
                    "535 5.7.8 Error: authentication failed".to_owned()
                }
            }
            ("MAIL" | "RCPT" | "DATA", _) if !admitted => {
                "530 5.7.0 Authentication required".to_owned()
            }
            ("MAIL", _) if !lock(&state).owns(&address(line)) => {
                "550 5.7.0 From address is not one of your addresses".to_owned()
            }
            ("MAIL", _) => {
                from = address(line);
                to.clear();
                "250 2.1.0 Ok".to_owned()
            }
            ("RCPT", _) => {
                let address = address(line);
                if address.contains('@') {
                    to.push(address);
                    "250 2.1.5 Ok".to_owned()
                } else {
                    "501 5.1.3 Bad recipient address syntax".to_owned()
                }
            }
            ("DATA", _) if to.is_empty() => "554 5.5.1 Error: no valid recipients".to_owned(),
            ("DATA", _) => {
                writer
                    .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                    .await?;
                let mut raw = Vec::new();
                loop {
                    let mut line = Vec::new();
                    if reader.read_until(b'\n', &mut line).await? == 0 {
                        return Ok(());
                    }
                    if line == b".\r\n" {
                        break;
                    }
                    raw.extend_from_slice(line.strip_prefix(b".").unwrap_or(&line));
                }
                if raw.len() > MAX_MESSAGE {
                    "552 5.3.4 Message size exceeds fixed limit".to_owned()
                } else {
                    deliver(&state, &from, &to, raw);
                    if failure == Some(Failure::AnswerLost) {
                        return Ok(());
                    }
                    "250 2.0.0 Ok: queued".to_owned()
                }
            }
            ("QUIT", _) => {
                writer.write_all(b"221 2.0.0 Bye\r\n").await?;
                return Ok(());
            }
            _ => "250 2.0.0 Ok".to_owned(),
        };
        writer.write_all(format!("{reply}\r\n").as_bytes()).await?;
    }
}

/// The address in `MAIL FROM:<ada@icloud.com> SIZE=5`.
fn address(line: &str) -> String {
    line.split_once('<')
        .and_then(|(_, rest)| rest.split_once('>'))
        .map(|(address, _)| address.to_owned())
        .unwrap_or_default()
}

/// Notes a message as sent, and puts it in the inbox when it's to one of the account's own
/// addresses, saying which. Apple keeps no copy in Sent, which is the app's to do.
fn deliver(state: &Shared, from: &str, to: &[String], raw: Vec<u8>) {
    let mut state = lock(state);
    if let Some(own) = to.iter().find(|to| state.owns(to)) {
        let date = jiff::Timestamp::now();
        let mut delivered = format!("Original-recipient: rfc822;{own}\r\n").into_bytes();
        delivered.extend_from_slice(&raw);
        state.mailbox.add("INBOX", delivered, BTreeSet::new(), date);
    }
    state.sent.push(Sent {
        from: from.to_owned(),
        to: to.to_vec(),
        raw,
    });
}
