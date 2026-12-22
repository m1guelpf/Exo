//! iCloud: the fixture mailbox served over IMAP and SMTP, and the fixture calendars and contacts
//! over CalDAV and CardDAV, without TLS, on three ports of this machine.
//!
//! A Gmail message has labels where an iCloud message is in one folder, so each message goes to
//! the folder its labels say it's in first: Trash, Junk, Drafts, Sent, the inbox, then the first
//! label of the user's own. What has none is archived.

mod dav;
mod imap;
mod mailbox;
mod smtp;
mod structure;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

use crate::world::Config;
pub use mailbox::{Held, Sent};
use mailbox::{Mailbox, folder_of};

/// The app-specific password the mock's account has.
pub const ICLOUD_PASSWORD: &str = "mock-mock-mock-mock";

/// The largest message the outgoing server takes, as Apple's says it does.
const MAX_MESSAGE: usize = 28_319_744;

/// Which IMAP extensions the server has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Extensions {
    /// Every one Exo uses.
    #[default]
    All,
    /// None, so Exo falls back to plain IMAP4rev1.
    None,
}

/// Fails the next `times` commands named `command`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ICloudFault {
    /// An IMAP command without its `UID` (`FETCH`, `MOVE`), an SMTP one (`DATA`), or the method
    /// of a request for calendars or contacts (`PUT`).
    pub command: &'static str,
    /// How many to fail.
    pub times: u32,
    /// How.
    pub failure: Failure,
}

/// How a command fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// It's refused with this answer: what follows `NO` in IMAP, the whole reply in SMTP, or
    /// the status of a request (`503 Service Unavailable`).
    Refused(&'static str),
    /// The connection closes before the command does anything.
    HungUp,
    /// The command does its work, and the connection closes before the answer.
    AnswerLost,
}

/// Another address of the account's.
struct Address {
    email: String,
    /// Whether the calendars' account lists it.
    listed: bool,
}

/// Everything the servers know.
struct State {
    email: String,
    password: String,
    /// The other addresses it gets mail at and may send from.
    addresses: Vec<Address>,
    extensions: Extensions,
    mailbox: Mailbox,
    dav: dav::Collections,
    sent: Vec<Sent>,
    faults: Vec<ICloudFault>,
    /// Every IMAP command received, without its tag or a password, and every request for calendars
    /// or contacts (`PUT /1234567/calendars/home/x.ics`).
    commands: Vec<String>,
}

impl State {
    /// Whether `user` and `password` sign in.
    fn admits(&self, user: &str, password: &str) -> bool {
        user.eq_ignore_ascii_case(&self.email) && password == self.password
    }

    /// Whether `address` is one of the account's.
    fn owns(&self, address: &str) -> bool {
        std::iter::once(&self.email)
            .chain(self.addresses.iter().map(|address| &address.email))
            .any(|own| own.eq_ignore_ascii_case(address))
    }

    /// How `command` fails, if a fault says it does.
    fn failure(&mut self, command: &str) -> Option<Failure> {
        let index = self
            .faults
            .iter()
            .position(|fault| fault.command.eq_ignore_ascii_case(command))?;
        let fault = &mut self.faults[index];
        let failure = fault.failure.clone();
        fault.times = fault.times.saturating_sub(1);
        if fault.times == 0 {
            self.faults.remove(index);
        }
        Some(failure)
    }
}

type Shared = Arc<Mutex<State>>;

/// Locks the state, which stays usable after a handler panicked.
fn lock(state: &Shared) -> MutexGuard<'_, State> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// iCloud running in the background, for tests. Stops when dropped.
pub struct ICloudServer {
    imap: SocketAddr,
    smtp: SocketAddr,
    dav: SocketAddr,
    state: Shared,
    /// Empty while [disconnected](Self::disconnect).
    serving: Vec<JoinHandle<()>>,
}

impl ICloudServer {
    /// Starts the servers on ephemeral ports of 127.0.0.1, with the mailbox `config` describes.
    ///
    /// # Errors
    /// Fails if a port can't be bound.
    pub async fn start(config: &Config, extensions: Extensions) -> std::io::Result<Self> {
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        Self::start_at(config, extensions, [any; 3]).await
    }

    /// [`start`](Self::start), at the addresses for IMAP, for SMTP, and for calendars and
    /// contacts.
    ///
    /// # Errors
    /// Fails if any can't be bound.
    pub async fn start_at(
        config: &Config,
        extensions: Extensions,
        [imap, smtp, dav]: [SocketAddr; 3],
    ) -> std::io::Result<Self> {
        let world = crate::fixtures::world(config);
        let mut mailbox = Mailbox::new();
        let everything = crate::mail::Selection {
            query: None,
            label_ids: Vec::new(),
            include_spam_trash: true,
        };
        // A folder numbers its messages as they arrive.
        for message in world.mail.select_messages(&everything).into_iter().rev() {
            let (folder, flags) = folder_of(message, world.mail.labels());
            let date = jiff::Timestamp::from_millisecond(message.internal_date).unwrap_or_default();
            mailbox.create(&folder);
            mailbox.add(&folder, message.raw.clone(), flags, date);
        }
        let state = State {
            dav: dav::Collections::new(&world),
            email: world.account.email,
            password: ICLOUD_PASSWORD.to_owned(),
            addresses: Vec::new(),
            extensions,
            mailbox,
            sent: Vec::new(),
            faults: Vec::new(),
            commands: Vec::new(),
        };
        let imap = TcpListener::bind(imap).await?;
        let smtp = TcpListener::bind(smtp).await?;
        let dav = TcpListener::bind(dav).await?;
        let mut server = Self {
            imap: imap.local_addr()?,
            smtp: smtp.local_addr()?,
            dav: dav.local_addr()?,
            state: Arc::new(Mutex::new(state)),
            serving: Vec::new(),
        };
        server.serve(imap, smtp, dav);
        Ok(server)
    }

    fn serve(&mut self, imap: TcpListener, smtp: TcpListener, dav: TcpListener) {
        self.serving = vec![
            tokio::spawn(accept(imap, self.state.clone(), imap::serve)),
            tokio::spawn(accept(smtp, self.state.clone(), smtp::serve)),
            tokio::spawn(accept(dav, self.state.clone(), dav::serve)),
        ];
    }

    /// Client endpoints pointing at this server.
    pub fn endpoints(&self) -> icloud::Endpoints {
        icloud::Endpoints::mock(self.imap, self.smtp, self.dav)
    }

    /// The account's address.
    pub fn email(&self) -> String {
        lock(&self.state).email.clone()
    }

    /// Gives the account another address, `email`, which it gets mail at and may send from.
    /// Whether the calendars' account lists it is up to `listed`.
    pub fn add_address(&self, email: &str, listed: bool) {
        lock(&self.state).addresses.push(Address {
            email: email.to_owned(),
            listed,
        });
    }

    /// The files of the calendar called `name`, or of the address book (`card`), by name.
    pub fn files(&self, name: &str) -> BTreeMap<String, String> {
        lock(&self.state).dav.files(name)
    }

    /// Writes file `file` of the calendar called `name`, or of the address book (`card`), as
    /// another app does.
    pub fn put_file(&self, name: &str, file: &str, data: &str) {
        lock(&self.state).dav.put(name, file, data);
    }

    /// Deletes file `file` of the calendar called `name`, or of the address book (`card`), as
    /// another app does.
    pub fn delete_file(&self, name: &str, file: &str) {
        lock(&self.state).dav.delete(name, file);
    }

    /// Goes away, as Apple does when the network drops: the ports close, and so does every
    /// connection. The mailbox stays as it is.
    pub async fn disconnect(&mut self) {
        for task in self.serving.drain(..) {
            task.abort();
            let _ = task.await;
        }
    }

    /// Comes back after [`disconnect`](Self::disconnect), on the same ports.
    ///
    /// # Errors
    /// Fails if a port can't be bound again.
    pub async fn reconnect(&mut self) -> std::io::Result<()> {
        if self.serving.is_empty() {
            let imap = TcpListener::bind(self.imap).await?;
            let smtp = TcpListener::bind(self.smtp).await?;
            let dav = TcpListener::bind(self.dav).await?;
            self.serve(imap, smtp, dav);
        }
        Ok(())
    }

    /// Revokes the app-specific password for `password`, which closes every connection.
    ///
    /// # Errors
    /// Fails if a port can't be bound again.
    pub async fn change_password(&mut self, password: &str) -> std::io::Result<()> {
        lock(&self.state).password = password.to_owned();
        self.disconnect().await;
        self.reconnect().await
    }

    /// Makes commands fail.
    pub fn fail(&self, fault: ICloudFault) {
        lock(&self.state).faults.push(fault);
    }

    /// The names of the folders.
    pub fn folders(&self) -> Vec<String> {
        lock(&self.state).mailbox.names()
    }

    /// The messages in `folder`, oldest first. None when there's no such folder.
    pub fn messages(&self, folder: &str) -> Vec<Held> {
        lock(&self.state).mailbox.held(folder)
    }

    /// Adds a message to `folder`, as another app or a sender does.
    pub fn deliver(&self, folder: &str, raw: &[u8], flags: &[&str], date: jiff::Timestamp) -> u32 {
        let flags = flags.iter().map(|flag| (*flag).to_owned()).collect();
        let mut state = lock(&self.state);
        state.mailbox.create(folder);
        state.mailbox.add(folder, raw.to_vec(), flags, date)
    }

    /// Adds or removes a flag, as another app does.
    pub fn flag(&self, folder: &str, uid: u32, flag: &str, add: bool) {
        lock(&self.state)
            .mailbox
            .flag(folder, &[uid], &[flag.to_owned()], add);
    }

    /// Moves a message, as another app does.
    pub fn relocate(&self, folder: &str, uid: u32, to: &str) {
        let mut state = lock(&self.state);
        state.mailbox.create(to);
        state.mailbox.copy(folder, &[uid], to);
        state.mailbox.remove(folder, &[uid]);
    }

    /// Deletes a message for good, as another app does.
    pub fn remove(&self, folder: &str, uid: u32) {
        lock(&self.state).mailbox.remove(folder, &[uid]);
    }

    /// What the outgoing server took, oldest first.
    pub fn sent(&self) -> Vec<Sent> {
        lock(&self.state).sent.clone()
    }

    /// Every IMAP command and request for calendars or contacts received since the last call,
    /// without tags or passwords.
    pub fn take_commands(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.state).commands)
    }
}

impl Drop for ICloudServer {
    fn drop(&mut self) {
        for task in &self.serving {
            task.abort();
        }
    }
}

/// Serves every connection to `listener` with `serve`. Stopping it closes them all.
async fn accept<F>(listener: TcpListener, state: Shared, serve: fn(TcpStream, Shared) -> F)
where
    F: Future<Output = std::io::Result<()>> + Send + 'static,
{
    let mut connections = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        connections.spawn(serve(stream, state.clone()));
        while connections.try_join_next().is_some() {}
    }
}

/// The user and password of a `PLAIN` response (RFC 4616).
fn plain(secret: &str) -> Option<(String, String)> {
    use base64::Engine;
    let bytes = base64::prelude::BASE64_STANDARD.decode(secret).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let mut words = text.split('\0').skip(1);
    Some((words.next()?.to_owned(), words.next()?.to_owned()))
}
