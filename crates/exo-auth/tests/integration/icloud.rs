//! iCloud sign-in with an app-specific password, against mock-servers' iCloud Mail.

use exo_auth::{Auth, ClientConfig, Error, MemorySecrets, Provider, SecretStore};
use icloud::PasswordProvider;
use mock_servers::{Config, Extensions, ICLOUD_PASSWORD, ICloudServer};
use std::sync::Arc;

use crate::support::{CLIENT_ID, CLIENT_SECRET, EMAIL};

/// The mock's account, as an iCloud one.
const KEY: &str = "icloud maya@brightmoor.co";

struct Harness {
    server: ICloudServer,
    secrets: Arc<MemorySecrets>,
    dir: tempfile::TempDir,
}

impl Harness {
    async fn new() -> Self {
        Self {
            server: ICloudServer::start(&Config::default(), Extensions::All)
                .await
                .unwrap(),
            secrets: Arc::default(),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn open(&self) -> Auth {
        let google = gmail::Endpoints::mock(&"http://127.0.0.1:1/".parse().unwrap());
        let config = ClientConfig::new(CLIENT_ID, CLIENT_SECRET, google)
            .with_icloud(self.server.endpoints());
        Auth::open(config, self.dir.path(), self.secrets.clone()).unwrap()
    }
}

#[tokio::test]
async fn signs_in_with_an_app_specific_password() {
    let harness = Harness::new().await;
    let auth = harness.open();
    let account = auth
        .sign_in_icloud(" Maya@Brightmoor.co ", &format!(" {ICLOUD_PASSWORD}\n"))
        .await
        .unwrap();
    assert_eq!(account.email, EMAIL);
    assert_eq!(account.provider, Provider::ICloud);
    assert_eq!(account.key(), KEY);
    assert_eq!(auth.accounts(), [account]);
    assert_eq!(
        harness.secrets.get(KEY).unwrap().as_deref(),
        Some(ICLOUD_PASSWORD)
    );
    let entry = std::fs::read_to_string(harness.dir.path().join("accounts.json")).unwrap();
    assert!(entry.contains(r#""provider": "icloud""#), "{entry}");
    assert!(
        !entry.contains(ICLOUD_PASSWORD),
        "the password is in the Keychain alone"
    );

    // The next launch has it too.
    let auth = harness.open();
    let passwords = auth.tokens(KEY).unwrap();
    assert_eq!(passwords.password().await.unwrap(), ICLOUD_PASSWORD);
    let client = icloud::Client::new(auth.icloud_endpoints().clone(), EMAIL, Arc::new(passwords));
    client.connect().await.unwrap();
}

#[tokio::test]
async fn a_wrong_password_saves_nothing() {
    let harness = Harness::new().await;
    let auth = harness.open();
    let error = auth.sign_in_icloud(EMAIL, "not-the-password").await;
    assert!(matches!(error, Err(Error::WrongPassword)), "{error:?}");
    let error = auth
        .sign_in_icloud("someone@icloud.com", ICLOUD_PASSWORD)
        .await;
    assert!(matches!(error, Err(Error::WrongPassword)), "{error:?}");
    assert!(auth.accounts().is_empty());
    assert_eq!(harness.secrets.get(KEY).unwrap(), None);
}

#[tokio::test]
async fn an_outage_is_not_a_wrong_password() {
    let mut harness = Harness::new().await;
    let auth = harness.open();
    harness.server.disconnect().await;
    let error = auth.sign_in_icloud(EMAIL, ICLOUD_PASSWORD).await;
    assert!(matches!(error, Err(Error::ICloud(_))), "{error:?}");
    assert!(auth.accounts().is_empty());
}

#[tokio::test]
async fn a_revoked_password_asks_to_sign_in_again() {
    let mut harness = Harness::new().await;
    let auth = harness.open();
    auth.sign_in_icloud(EMAIL, ICLOUD_PASSWORD).await.unwrap();
    let passwords = auth.tokens(KEY).unwrap();
    let client = icloud::Client::new(
        auth.icloud_endpoints().clone(),
        EMAIL,
        Arc::new(passwords.clone()),
    );
    harness.server.change_password("a-newer-one").await.unwrap();
    let error = client.connect().await.map(drop);
    assert!(
        matches!(error, Err(icloud::Error::Unauthorized(_))),
        "{error:?}"
    );
    assert!(passwords.password().await.is_err(), "it isn't tried again");

    // Signing in again with a new one brings the same account back.
    auth.sign_in_icloud(EMAIL, "a-newer-one").await.unwrap();
    assert_eq!(auth.accounts().len(), 1);
    assert_eq!(passwords.password().await.unwrap(), "a-newer-one");
    client.connect().await.unwrap();
}
