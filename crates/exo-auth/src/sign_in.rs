//! The installed-app flow (RFC 8252 with PKCE) both providers use: the system browser and a
//! loopback redirect. Then Google's code exchange, and checks that the account can be used.
//! Microsoft's are in [`crate::microsoft`].

use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gmail::oauth::{OAuthClient, Pkce, scopes};
use gmail::{Endpoints, StaticToken};
use jiff::Timestamp;
use tokio::net::TcpListener;
use url::Url;

use crate::accounts::Provider;
use crate::tokens::Access;
use crate::{Account, CALENDAR_SCOPES, Error, SCOPES, loopback};

/// How long sign-in waits for the browser to come back. It's long enough to type a password and
/// a second factor. The sign-in screen can give up sooner by dropping the future.
pub const TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// What an account signs in for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// Its mail, and everything else Exo does with it.
    Mail,
    /// Its calendars alone, for another account's calendar.
    Calendar,
}

impl Purpose {
    pub(crate) fn scopes(self, provider: Provider) -> &'static [&'static str] {
        match (provider, self) {
            (Provider::Google, Self::Mail) => SCOPES,
            (Provider::Google, Self::Calendar) => CALENDAR_SCOPES,
            (Provider::Microsoft, Self::Mail) => crate::MICROSOFT_SCOPES,
            (Provider::Microsoft, Self::Calendar) => crate::MICROSOFT_CALENDAR_SCOPES,
            // An app-specific password has no scopes.
            (Provider::ICloud, _) => &[],
        }
    }
}

/// A signed-in account and its tokens.
pub(crate) struct Grant {
    pub account: Account,
    pub refresh_token: String,
    pub access: Access,
}

/// A sign-in attempt's end of the redirect: a listener on a free loopback port, and the `state`
/// only this attempt's redirect carries.
pub(crate) struct Loopback {
    listener: TcpListener,
    redirect_uri: String,
    state: String,
}

impl Loopback {
    /// Listens on 127.0.0.1, for a redirect URI naming `host` (`127.0.0.1` or `localhost`) and
    /// the port.
    pub(crate) async fn bind(host: &str) -> Result<Self, Error> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(Error::Loopback)?;
        let port = listener.local_addr().map_err(Error::Loopback)?.port();
        Ok(Self {
            listener,
            redirect_uri: format!("http://{host}:{port}"),
            state: random_state(),
        })
    }

    pub(crate) fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    pub(crate) fn state(&self) -> &str {
        &self.state
    }

    /// Waits up to [`TIMEOUT`] for this attempt's redirect, returning it and its connection.
    pub(crate) async fn redirect(&self) -> Result<(Url, tokio::net::TcpStream), Error> {
        tokio::time::timeout(TIMEOUT, loopback::receive(&self.listener, &self.state))
            .await
            .map_err(|_| Error::TimedOut)?
            .map_err(Error::Loopback)
    }
}

/// Runs Google's flow for `purpose`: opens the browser at Google's consent screen, waits for the
/// redirect, exchanges the code, hands the grant to `commit`, and tells the browser how it went.
pub(crate) async fn authorize<T>(
    oauth: &OAuthClient,
    endpoints: &Endpoints,
    purpose: Purpose,
    login_hint: Option<&str>,
    open: impl FnOnce(&Url) -> io::Result<()>,
    commit: impl FnOnce(Grant) -> Result<T, Error>,
) -> Result<T, Error> {
    // The loopback IP rather than `localhost` (RFC 8252, section 8.3), which Google accepts on
    // any port for Desktop app clients.
    let loopback = Loopback::bind("127.0.0.1").await?;
    let redirect_uri = loopback.redirect_uri();
    let pkce = Pkce::generate();
    let mut url = oauth.authorization_url(
        redirect_uri,
        purpose.scopes(Provider::Google),
        loopback.state(),
        &pkce,
    );
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("include_granted_scopes", "true");
        if let Some(hint) = login_hint {
            query.append_pair("login_hint", hint);
        }
    }
    open(&url).map_err(Error::Browser)?;

    let (redirect, stream) = loopback.redirect().await?;
    let result = match exchange(oauth, endpoints, purpose, &redirect, &pkce, redirect_uri).await {
        Ok(grant) => commit(grant),
        Err(error) => Err(error),
    };
    loopback::respond(stream, Provider::Google, &result).await;
    result
}

/// Exchanges the code in the redirect, whose `state` is this attempt's, and checks the account
/// it signed in. The account needs every scope `purpose` asks for and, for mail, a mailbox.
async fn exchange(
    oauth: &OAuthClient,
    endpoints: &Endpoints,
    purpose: Purpose,
    redirect: &Url,
    pkce: &Pkce,
    redirect_uri: &str,
) -> Result<Grant, Error> {
    let param = |name| loopback::param(redirect, name);
    match param("error") {
        Some(error) if error == "access_denied" => return Err(Error::AccessDenied),
        Some(error) => return Err(Error::Authorization { error }),
        None => {}
    }
    let Some(code) = param("code") else {
        return Err(Error::Authorization {
            error: "no authorization code".into(),
        });
    };

    let issued = Timestamp::now();
    let tokens = oauth
        .exchange_code(&code, &pkce.verifier, redirect_uri)
        .await?;
    // Without `scope`, Google granted exactly what was asked (RFC 6749, section 5.1).
    if let Some(granted) = &tokens.scope {
        let granted: Vec<&str> = granted.split_whitespace().collect();
        let missing: Vec<String> = purpose
            .scopes(Provider::Google)
            .iter()
            .filter(|scope| !granted.contains(scope))
            .map(|scope| (*scope).to_owned())
            .collect();
        if !missing.is_empty() {
            return Err(Error::MissingScopes(missing));
        }
    }
    let refresh_token = tokens.refresh_token.ok_or(Error::NoRefreshToken)?;

    let google = gmail::Client::new(endpoints.clone(), StaticToken(tokens.access_token.clone()));
    let mailbox = async {
        if purpose == Purpose::Calendar {
            return Ok(());
        }
        google
            .gmail()
            .profile()
            .into_future()
            .await
            .map(drop)
            .map_err(|error| match &error {
                gmail::Error::Api(api)
                    if api.code == 400 && api.message.contains("Mail service not enabled") =>
                {
                    Error::NoMailbox
                }
                _ => error.into(),
            })
    };
    let (me, mailbox) = tokio::join!(google.userinfo().into_future(), mailbox);
    mailbox?;
    let me = me?;
    let email = me
        .email
        .ok_or_else(|| Error::MissingScopes(vec![scopes::USERINFO_EMAIL.to_owned()]))?;
    Ok(Grant {
        account: Account {
            email,
            name: me.name,
            ..Account::default()
        },
        refresh_token,
        access: Access::new(tokens.access_token, issued, tokens.expires_in),
    })
}

/// 128 random bits, base64url: a sign-in's `state`, and Microsoft's `nonce`.
pub(crate) fn random_state() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    URL_SAFE_NO_PAD.encode(bytes)
}
