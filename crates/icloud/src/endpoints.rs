//! Where iCloud's servers are. Only the addresses are configurable, which is what lets Exo
//! switch between Apple and the mock by swapping this one value.

use std::net::{IpAddr, SocketAddr};

use url::Url;

/// iCloud's servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// The mailbox.
    pub imap: Server,
    /// Outgoing mail.
    pub smtp: Server,
    /// The calendars.
    pub calendar: Url,
    /// The contacts.
    pub contacts: Url,
}

/// A server's address, and how its connection is secured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    /// The host name, which its certificate has to name.
    pub host: String,
    /// The TCP port.
    pub port: u16,
    /// How the connection is secured.
    pub security: Security,
}

/// How a connection is secured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    /// TLS from the first byte.
    Tls,
    /// In the clear until `STARTTLS`, before anything else is said.
    StartTls,
    /// In the clear, which only the mock on this Mac uses.
    Plain,
}

impl Endpoints {
    /// Apple's servers ([support.apple.com/en-us/102525](https://support.apple.com/en-us/102525)).
    ///
    /// # Panics
    /// Never.
    #[must_use]
    pub fn apple() -> Self {
        Self {
            calendar: Url::parse("https://caldav.icloud.com/").expect("a URL"),
            contacts: Url::parse("https://contacts.icloud.com/").expect("a URL"),
            imap: Server {
                host: "imap.mail.me.com".to_owned(),
                port: 993,
                security: Security::Tls,
            },
            smtp: Server {
                host: "smtp.mail.me.com".to_owned(),
                port: 587,
                security: Security::StartTls,
            },
        }
    }

    /// The mock's servers, on this Mac. `dav` has both the calendars and the contacts.
    ///
    /// # Panics
    /// Never.
    #[must_use]
    pub fn mock(imap: SocketAddr, smtp: SocketAddr, dav: SocketAddr) -> Self {
        let dav = Url::parse(&format!("http://{dav}/")).expect("a URL");
        let server = |address: SocketAddr| Server {
            host: address.ip().to_string(),
            port: address.port(),
            security: Security::Plain,
        };
        Self {
            imap: server(imap),
            smtp: server(smtp),
            calendar: dav.clone(),
            contacts: dav,
        }
    }

    /// Whether mail is served from this Mac (the mock).
    #[must_use]
    pub fn is_local(&self) -> bool {
        self.imap.security == Security::Plain
            && self
                .imap
                .host
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    }
}
