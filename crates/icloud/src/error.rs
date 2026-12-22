//! What can go wrong talking to iCloud.

use crate::smtp::Reply;

/// Everything that can go wrong in this crate.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The connection couldn't be made, or broke.
    #[error("connection failed: {0}")]
    Io(#[from] std::io::Error),
    /// The server didn't answer in time.
    #[error("the server didn't answer in time")]
    TimedOut,
    /// The server closed the session (`BYE`).
    #[error("the server closed the session: {0}")]
    Closed(String),
    /// The server refused the address and password.
    #[error("sign-in was refused: {0}")]
    Unauthorized(String),
    /// The password provider had no password to give.
    #[error("couldn't get the password: {0}")]
    Password(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The server answered an IMAP command with `NO` or `BAD`.
    #[error("{command} was refused: {text}")]
    Refused {
        /// The command's name.
        command: &'static str,
        /// The response code, e.g. `TRYCREATE` or `OVERQUOTA`, when there's one.
        code: Option<String>,
        /// The server's explanation.
        text: String,
    },
    /// The outgoing server refused a step of a send.
    #[error("the outgoing server refused: {0}")]
    Smtp(Reply),
    /// A request to the calendars or contacts got no answer.
    #[error("request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// The calendars or contacts refused a request.
    #[error("{method} was refused: {status} {text}")]
    Status {
        /// What was asked for (`PUT`).
        method: &'static str,
        /// The HTTP status.
        status: u16,
        /// The server's explanation, or nothing.
        text: String,
    },
    /// The server said something that isn't the protocol.
    #[error("unexpected response: {0}")]
    Protocol(String),
}

impl Error {
    /// The response code of a refused IMAP command, in capitals.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    /// Whether the connection is what failed, so the session is over.
    #[must_use]
    pub fn is_network(&self) -> bool {
        matches!(
            self,
            Self::Io(_) | Self::TimedOut | Self::Closed(_) | Self::Http(_)
        )
    }

    /// The HTTP status the calendars or contacts refused a request with.
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }
}
