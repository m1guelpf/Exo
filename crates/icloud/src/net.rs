//! Connections: TCP, TLS on top of it, and reading with a time limit.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto};

use crate::endpoints::{Security, Server};
use crate::error::Error;

/// How long connecting, TLS included, may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the server may stay silent in the middle of an answer. A search of a big folder is
/// the slowest thing asked of it.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest line accepted from a server. Everything big comes in literals.
const MAX_LINE: usize = 16 << 20;
/// How much of a big read or write moves between two reports of progress.
pub(crate) const CHUNK: usize = 64 << 10;

trait Duplex: AsyncRead + AsyncWrite + Send + Sync + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Sync + Unpin> Duplex for T {}

/// A connection to one of the servers.
pub(crate) struct Stream(BufReader<Box<dyn Duplex>>);

impl Stream {
    /// Connects to `server`, with TLS already on when that's how it starts.
    pub async fn connect(server: &Server) -> Result<Self, Error> {
        let tcp = within(
            CONNECT_TIMEOUT,
            TcpStream::connect((server.host.as_str(), server.port)),
        )
        .await?;
        tcp.set_nodelay(true)?;
        let stream = Self(BufReader::new(Box::new(tcp)));
        match server.security {
            Security::Tls => stream.secure(&server.host).await,
            Security::StartTls | Security::Plain => Ok(stream),
        }
    }

    /// Starts TLS on the connection. Bytes the server sent before it are dropped with the
    /// buffer, so nothing said in the clear is ever read as if it were secured.
    pub async fn secure(self, host: &str) -> Result<Self, Error> {
        let name = ServerName::try_from(host.to_owned())
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
        let connector = TlsConnector::from(config()?);
        let tls = within(
            CONNECT_TIMEOUT,
            connector.connect(name, self.0.into_inner()),
        )
        .await?;
        Ok(Self(BufReader::new(Box::new(tls))))
    }

    /// Reads up to and including the next line feed onto the end of `line`.
    pub async fn read_line(&mut self, line: &mut Vec<u8>) -> Result<(), Error> {
        loop {
            let buffered = within(READ_TIMEOUT, self.0.fill_buf()).await?;
            if buffered.is_empty() {
                return Err(ended());
            }
            let (taken, done) = match buffered.iter().position(|byte| *byte == b'\n') {
                Some(at) => (at + 1, true),
                None => (buffered.len(), false),
            };
            line.extend_from_slice(&buffered[..taken]);
            self.0.consume(taken);
            if done {
                return Ok(());
            }
            if line.len() > MAX_LINE {
                return Err(Error::Protocol("a line that never ends".to_owned()));
            }
        }
    }

    /// Reads exactly `length` bytes onto the end of `into`, telling `progress` how many have
    /// come as they do.
    pub async fn read_exact(
        &mut self,
        length: usize,
        into: &mut Vec<u8>,
        mut progress: impl FnMut(usize),
    ) -> Result<(), Error> {
        let mut left = length;
        // The length is the server's word, so memory is only taken as bytes come.
        while left > 0 {
            let start = into.len();
            into.resize(start + left.min(CHUNK), 0);
            let read = within(READ_TIMEOUT, self.0.read(&mut into[start..])).await?;
            into.truncate(start + read);
            if read == 0 {
                return Err(ended());
            }
            left -= read;
            progress(length - left);
        }
        Ok(())
    }

    /// Writes all of `bytes`.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        within(READ_TIMEOUT, self.0.get_mut().write_all(bytes)).await
    }

    /// Sends what was written.
    pub async fn flush(&mut self) -> Result<(), Error> {
        within(READ_TIMEOUT, self.0.get_mut().flush()).await
    }
}

fn ended() -> Error {
    std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into()
}

async fn within<T>(
    limit: Duration,
    work: impl Future<Output = std::io::Result<T>>,
) -> Result<T, Error> {
    match tokio::time::timeout(limit, work).await {
        Ok(result) => Ok(result?),
        Err(_) => Err(Error::TimedOut),
    }
}

/// TLS that trusts Mozilla's roots, as Exo's other connections do.
fn config() -> Result<Arc<ClientConfig>, Error> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = ClientConfig::builder_with_provider(Arc::new(crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(std::io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(CONFIG.get_or_init(|| Arc::new(config)).clone())
}
