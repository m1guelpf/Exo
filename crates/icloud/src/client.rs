//! An account's connections: one for what the user waits on, one for sync and one for files, each
//! opened when it's first needed and again whenever it breaks.

use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, MutexGuard};

use crate::dav::{Dav, Kind};
use crate::endpoints::Endpoints;
use crate::error::Error;
use crate::session::Session;
use crate::smtp;

/// How long a session may have been idle before it's checked on. Servers and routers drop
/// connections nobody uses.
const FRESH: Duration = Duration::from_secs(30);

/// A password, once it's read.
pub type PasswordFuture<'a> = Pin<
    Box<dyn Future<Output = Result<String, Box<dyn std::error::Error + Send + Sync>>> + Send + 'a>,
>;

/// Where the account's app-specific password comes from.
pub trait PasswordProvider: Send + Sync {
    /// The password to sign in with.
    fn password(&self) -> PasswordFuture<'_>;

    /// Apple refused `password`, so it isn't worth trying again.
    fn refused(&self, password: &str);
}

/// A password that never changes.
#[derive(Clone)]
pub struct StaticPassword(pub String);

impl std::fmt::Debug for StaticPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StaticPassword(..)")
    }
}

impl PasswordProvider for StaticPassword {
    fn password(&self) -> PasswordFuture<'_> {
        Box::pin(std::future::ready(Ok(self.0.clone())))
    }

    fn refused(&self, _password: &str) {}
}

/// Which of the account's connections to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// What the user waits on.
    Interactive,
    /// Sync, which can keep a connection busy for a while.
    Background,
    /// Downloading files, which can too.
    Files,
}

/// An iCloud Mail account.
pub struct Client {
    endpoints: Endpoints,
    email: String,
    passwords: Arc<dyn PasswordProvider>,
    interactive: Mutex<Option<Held>>,
    background: Mutex<Option<Held>>,
    files: Mutex<Option<Held>>,
}

/// A session, and when it was last used.
struct Held {
    session: Session,
    used: Instant,
}

/// A session in use, given back when dropped.
pub struct Lease<'a>(MutexGuard<'a, Option<Held>>);

impl Deref for Lease<'_> {
    type Target = Session;

    fn deref(&self) -> &Session {
        &self.0.as_ref().expect("a lease has a session").session
    }
}

impl DerefMut for Lease<'_> {
    fn deref_mut(&mut self) -> &mut Session {
        &mut self.0.as_mut().expect("a lease has a session").session
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(held) = self.0.as_mut() {
            held.used = Instant::now();
        }
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("endpoints", &self.endpoints)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// The account `email`, signed in with what `passwords` gives. Nothing connects until it's
    /// asked for something.
    #[must_use]
    pub fn new(endpoints: Endpoints, email: &str, passwords: Arc<dyn PasswordProvider>) -> Self {
        Self {
            endpoints,
            email: email.to_owned(),
            passwords,
            interactive: Mutex::new(None),
            background: Mutex::new(None),
            files: Mutex::new(None),
        }
    }

    /// The account's address.
    #[must_use]
    pub fn email(&self) -> &str {
        &self.email
    }

    /// The session of `slot`, waiting for whoever has it, and signing in when there's none.
    ///
    /// # Errors
    /// When the server can't be reached, or refuses the password.
    pub async fn session(&self, slot: Slot) -> Result<Lease<'_>, Error> {
        let mut held = match slot {
            Slot::Interactive => self.interactive.lock().await,
            Slot::Background => self.background.lock().await,
            Slot::Files => self.files.lock().await,
        };
        let usable = match held.as_mut() {
            Some(held) if !held.session.is_usable() => false,
            Some(held) if held.used.elapsed() < FRESH => true,
            Some(held) => held.session.noop().await.is_ok(),
            None => false,
        };
        if !usable {
            *held = None;
            *held = Some(Held {
                session: self.connect().await?,
                used: Instant::now(),
            });
        }
        Ok(Lease(held))
    }

    /// Signs in on a new connection.
    ///
    /// # Errors
    /// When the server can't be reached, or refuses the password.
    pub async fn connect(&self) -> Result<Session, Error> {
        let password = self.passwords.password().await.map_err(Error::Password)?;
        let result = self.sign_in(&password).await;
        if matches!(result, Err(Error::Unauthorized(_))) {
            self.passwords.refused(&password);
        }
        result
    }

    /// Apple takes the whole address or only its name, and says to try the other when one is
    /// refused ([support.apple.com/en-us/102525](https://support.apple.com/en-us/102525)).
    async fn sign_in(&self, password: &str) -> Result<Session, Error> {
        let mut session = Session::connect(&self.endpoints.imap).await?;
        let refused = match session.sign_in(&self.email, password).await {
            Ok(()) => return Ok(session),
            Err(error @ Error::Unauthorized(_)) => error,
            Err(error) => return Err(error),
        };
        let Some((name, _)) = self.email.split_once('@') else {
            return Err(refused);
        };
        let mut session = Session::connect(&self.endpoints.imap).await?;
        session.sign_in(name, password).await?;
        Ok(session)
    }

    /// The account's calendars or contacts, signed in with the same password.
    #[must_use]
    pub fn dav(&self, kind: Kind) -> Dav {
        let root = match kind {
            Kind::Calendar => &self.endpoints.calendar,
            Kind::Contacts => &self.endpoints.contacts,
        };
        Dav::new(kind, root.clone(), &self.email, self.passwords.clone())
    }

    /// Which of `addresses` the account may send from, as the outgoing server says.
    ///
    /// # Errors
    /// When the server can't be reached, or refuses the password.
    pub async fn senders(&self, addresses: &[String]) -> Result<Vec<String>, Error> {
        let password = self.passwords.password().await.map_err(Error::Password)?;
        smtp::senders(&self.endpoints.smtp, &self.email, &password, addresses).await
    }

    /// Sends `message` from `from` to `to`.
    ///
    /// # Errors
    /// [`Error::Smtp`] when the server refuses the sender, a recipient or the message, in which
    /// case nobody gets it.
    pub async fn send(&self, from: &str, to: &[String], message: &[u8]) -> Result<(), Error> {
        let password = self.passwords.password().await.map_err(Error::Password)?;
        let server = &self.endpoints.smtp;
        let result = smtp::send(server, &self.email, &password, from, to, message).await;
        if matches!(result, Err(Error::Unauthorized(_))) {
            self.passwords.refused(&password);
        }
        result
    }
}
