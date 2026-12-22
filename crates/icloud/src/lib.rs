//! An async client for iCloud, whose mail Apple serves over IMAP and SMTP to apps that sign in
//! with an app-specific password
//! ([support.apple.com/en-us/102525](https://support.apple.com/en-us/102525)).
//!
//! It asks only for IMAP4rev1 (RFC 3501), and uses `CONDSTORE`, `MOVE`, `UIDPLUS` and
//! `SPECIAL-USE` when the server offers them. Calendars and contacts are on `CalDAV` and `CardDAV`
//! ([`Dav`]), as the text [`content`] reads and writes. Server addresses are configuration
//! ([`Endpoints`]), so pointing Exo at the mock is a matter of swapping them.
//!
//! ```no_run
//! # async fn demo() -> Result<(), icloud::Error> {
//! use std::sync::Arc;
//!
//! use icloud::{Client, Endpoints, Slot, StaticPassword};
//!
//! let client = Client::new(
//!     Endpoints::apple(),
//!     "ada@icloud.com",
//!     Arc::new(StaticPassword("abcd-efgh-ijkl-mnop".into())),
//! );
//! let mut session = client.session(Slot::Interactive).await?;
//! for folder in session.folders().await? {
//!     println!("{}", folder.title);
//! }
//! # Ok(()) }
//! ```

mod client;
pub mod content;
mod dav;
mod endpoints;
mod error;
mod names;
mod net;
mod session;
mod smtp;
mod structure;
mod wire;

pub use client::{Client, Lease, PasswordFuture, PasswordProvider, Slot, StaticPassword};
pub use dav::{Collection, Dav, Home, Kind, Resource, Sharing};
pub use endpoints::{Endpoints, Security, Server};
pub use error::Error;
pub use session::{
    Command, Fetched, Folder, Placed, Progress, SYSTEM_FLAGS, Selected, Session, Status, uid_set,
};
pub use smtp::Reply;
pub use structure::Part;
