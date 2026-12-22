//! IMAP and SMTP for the account, through the store's retry policy ([`Calls`]). What the user
//! waits on, sync, and downloads each have a connection, so none waits for another.

use std::path::Path;
use std::time::Duration;

use icloud::{Client, Error, Lease, Selected, Session, Slot};
use tokio::sync::watch;

use crate::api::{Calls, Failure, Kind};
use crate::connection::{Connection, Debounce, Outage};
use crate::error::ProviderError;
use crate::quota::{Budget, Lane};

/// The code of a refusal for a message or folder that isn't there.
pub(crate) const GONE: &str = "NONEXISTENT";

/// The account's client, and the policy its calls go through.
pub(super) struct Mail {
    client: Client,
    calls: Calls,
}

impl Mail {
    /// Calls through `client`, for a store in `dir` whose outages end as `debounce` says.
    pub fn new(client: Client, base: Duration, debounce: Debounce, dir: &Path) -> Self {
        let budget = Budget::new("iCloud", None);
        Self {
            client,
            calls: Calls::new("iCloud", base, budget, debounce, dir),
        }
    }

    /// The account's address.
    pub fn email(&self) -> &str {
        self.client.email()
    }

    /// The connection to iCloud, as calls have found it.
    pub fn connection(&self) -> watch::Receiver<Connection> {
        self.calls.connection()
    }

    /// Something other than a call to iCloud found `outage`.
    pub fn down(&self, outage: Outage) {
        self.calls.down(outage);
    }

    /// Something else on the account answered.
    pub fn reached(&self, mail: bool) {
        self.calls.reached(mail);
    }

    /// Runs `work` on `lane`'s connection, trying up to `attempts` times.
    pub async fn call<'a, T, F>(
        &'a self,
        lane: Lane,
        attempts: u32,
        work: impl Fn(Lease<'a>) -> F,
    ) -> Result<T, Failure>
    where
        F: Future<Output = Result<T, Error>>,
    {
        let slot = match lane {
            Lane::Act | Lane::Show => Slot::Interactive,
            Lane::Sync => Slot::Background,
        };
        self.on(slot, lane, attempts, work).await
    }

    /// [`call`](Self::call), on the connection for downloads.
    pub async fn download<'a, T, F>(
        &'a self,
        lane: Lane,
        attempts: u32,
        work: impl Fn(Lease<'a>) -> F,
    ) -> Result<T, Failure>
    where
        F: Future<Output = Result<T, Error>>,
    {
        self.on(Slot::Files, lane, attempts, work).await
    }

    async fn on<'a, T, F>(
        &'a self,
        slot: Slot,
        lane: Lane,
        attempts: u32,
        work: impl Fn(Lease<'a>) -> F,
    ) -> Result<T, Failure>
    where
        F: Future<Output = Result<T, Error>>,
    {
        let work = &work;
        let result = self
            .calls
            .retry(
                Some(lane),
                attempts,
                || async move { work(self.client.session(slot).await?).await },
                |_| 1,
                classify,
            )
            .await;
        self.report(&result);
        result
    }

    /// Sends `message` from `from` to `to`, once. An answer lost on the way back leaves no way to
    /// tell whether it went, and trying again at once would likely send it twice.
    pub async fn send(&self, from: &str, to: &[String], message: &[u8]) -> Result<(), Failure> {
        let result = self
            .calls
            .retry(
                Some(Lane::Act),
                1,
                || self.client.send(from, to, message),
                |_| 1,
                classify,
            )
            .await;
        self.report(&result);
        result
    }

    /// Which of `addresses` the account may send from. It's asked once, and whether it's answered
    /// says nothing of the connection.
    pub async fn senders(&self, addresses: &[String]) -> Result<Vec<String>, Error> {
        self.client.senders(addresses).await
    }

    /// Tells the connection how a call ended.
    fn report<T>(&self, result: &Result<T, Failure>) {
        match result {
            // An answer, even a refusal, is one.
            Ok(_) | Err(Failure::Permanent(_)) => self.calls.reached(true),
            Err(Failure::Offline(_)) => self.calls.down(Outage::Gmail),
            Err(Failure::Throttled(_)) => self.calls.down(Outage::Throttled),
            Err(_) => {}
        }
    }
}

/// Has `folder` selected in `session`, as the folder whose UIDs are from `uid_validity`.
pub(super) async fn enter(
    session: &mut Session,
    folder: &str,
    uid_validity: Option<u32>,
) -> Result<Selected, Error> {
    let selected = session.open(folder).await?;
    match uid_validity {
        Some(known) if known != selected.uid_validity => Err(Error::Protocol(format!(
            "{folder} numbers its messages anew"
        ))),
        _ => Ok(selected),
    }
}

/// What iCloud's error says about retrying.
pub(crate) fn classify(error: &Error) -> Kind {
    match error {
        Error::Io(_) | Error::TimedOut | Error::Closed(_) | Error::Http(_) => Kind::Network,
        Error::Unauthorized(_) | Error::Password(_) => Kind::Unauthorized,
        Error::Refused { code, .. } => match code.as_deref() {
            Some("UNAVAILABLE" | "INUSE" | "SERVERBUG" | "CONTACTADMIN") => Kind::Transient,
            Some("LIMIT" | "THROTTLED") => Kind::RateLimited {
                after: None,
                sending: false,
            },
            _ => Kind::Permanent,
        },
        Error::Smtp(reply) if reply.code < 500 => Kind::Transient,
        Error::Smtp(_) => Kind::Permanent,
        Error::Status { status: 429, .. } => Kind::RateLimited {
            after: None,
            sending: false,
        },
        Error::Status { status, .. } if *status >= 500 => Kind::Transient,
        Error::Status { .. } => Kind::Permanent,
        // The next connection starts clean.
        Error::Protocol(_) => Kind::Transient,
    }
}

/// `what` isn't in the mailbox.
pub(super) fn gone(what: &str) -> Failure {
    Failure::Permanent(ProviderError::ICloud(Error::Refused {
        command: "FETCH",
        code: Some(GONE.to_owned()),
        text: format!("{what} isn't in the mailbox"),
    }))
}

/// The index failed, which the next try or the next launch may not.
impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        Self::Transient(ProviderError::ICloud(Error::Protocol(format!(
            "the mailbox index: {error}"
        ))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(code: Option<&str>) -> Error {
        Error::Refused {
            command: "SELECT",
            code: code.map(str::to_owned),
            text: "no".into(),
        }
    }

    #[test]
    fn errors_say_whether_to_try_again() {
        assert!(matches!(classify(&Error::TimedOut), Kind::Network));
        assert!(matches!(
            classify(&refused(Some("UNAVAILABLE"))),
            Kind::Transient
        ));
        assert!(matches!(classify(&refused(None)), Kind::Permanent));
        assert!(matches!(
            classify(&Error::Unauthorized("no".into())),
            Kind::Unauthorized
        ));
        let smtp = |code| {
            Error::Smtp(icloud::Reply {
                code,
                text: String::new(),
            })
        };
        assert!(matches!(classify(&smtp(451)), Kind::Transient));
        assert!(matches!(classify(&smtp(550)), Kind::Permanent));
    }

    #[test]
    fn what_isnt_there_is_not_found() {
        assert!(gone("a message").is_not_found());
    }
}
