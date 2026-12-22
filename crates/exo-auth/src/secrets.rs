//! Where refresh tokens and app-specific passwords live: the macOS Keychain, one item per account
//! and per calendar grant.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::Error;

/// Keeps one secret (a refresh token or an app-specific password) per key: an account's
/// [`Account::key`](crate::Account::key), or a calendar grant's.
///
/// Calls are synchronous and may block, because the Keychain can ask the user to allow access
/// (macOS asks again whenever an unsigned build changes). Keep them off the UI thread.
pub trait SecretStore: Send + Sync + 'static {
    /// The secret for `account`, if one is stored.
    ///
    /// # Errors
    /// [`Error::Secrets`] when the store can't be read.
    fn get(&self, account: &str) -> Result<Option<String>, Error>;

    /// Stores `secret` for `account`, replacing any earlier one.
    ///
    /// # Errors
    /// [`Error::Secrets`] when the store can't be written.
    fn set(&self, account: &str, secret: &str) -> Result<(), Error>;

    /// Forgets `account`'s secret. Forgetting one that isn't there succeeds.
    ///
    /// # Errors
    /// [`Error::Secrets`] when the store can't be written.
    fn delete(&self, account: &str) -> Result<(), Error>;
}

/// Lets a caller keep a handle on the store it hands over.
impl<S: SecretStore + ?Sized> SecretStore for Arc<S> {
    fn get(&self, account: &str) -> Result<Option<String>, Error> {
        (**self).get(account)
    }

    fn set(&self, account: &str, secret: &str) -> Result<(), Error> {
        (**self).set(account, secret)
    }

    fn delete(&self, account: &str) -> Result<(), Error> {
        (**self).delete(account)
    }
}

/// Secrets in memory only, for tests and mock-servers sessions.
#[derive(Default)]
pub struct MemorySecrets(Mutex<HashMap<String, String>>);

/// Leaves the secrets out.
impl std::fmt::Debug for MemorySecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("MemorySecrets").finish_non_exhaustive()
    }
}

impl MemorySecrets {
    fn secrets(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.0.lock().expect("secret map is never poisoned")
    }
}

impl SecretStore for MemorySecrets {
    fn get(&self, account: &str) -> Result<Option<String>, Error> {
        Ok(self.secrets().get(account).cloned())
    }

    fn set(&self, account: &str, secret: &str) -> Result<(), Error> {
        self.secrets().insert(account.to_owned(), secret.to_owned());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), Error> {
        self.secrets().remove(account);
        Ok(())
    }
}

/// The login keychain: a generic password per grant, named as Keychain Access shows them.
/// Microsoft grants live under `Exo Microsoft sign-in`: a mail account by its address, a calendar
/// grant by its key. Google grants live under `Exo Google sign-in`: a mail account by its address,
/// a calendar grant by its key. iCloud's app-specific passwords live under `Exo iCloud sign-in`, by
/// the account's address.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, Default)]
pub struct Keychain;

#[cfg(target_os = "macos")]
mod keychain {
    use security_framework::passwords::{
        PasswordOptions, delete_generic_password, generic_password, set_generic_password,
    };

    use super::{Keychain, SecretStore};
    use crate::Error;
    use crate::accounts::{CALENDAR_KEY, Provider, parse_key};

    const GOOGLE: &str = "Exo Google sign-in";
    const MICROSOFT: &str = "Exo Microsoft sign-in";
    const ICLOUD: &str = "Exo iCloud sign-in";
    /// `errSecItemNotFound`.
    const NOT_FOUND: i32 = -25300;

    fn failed(error: impl std::error::Error + Send + Sync + 'static) -> Error {
        Error::Secrets(Box::new(error))
    }

    /// The service and account name of `key`'s item.
    fn item(key: &str) -> (&'static str, &str) {
        if let Some(calendar) = key.strip_prefix(CALENDAR_KEY) {
            return match parse_key(calendar).0 {
                Provider::Microsoft => (MICROSOFT, key),
                Provider::Google => (GOOGLE, key),
                Provider::ICloud => (ICLOUD, key),
            };
        }
        match parse_key(key) {
            (Provider::Microsoft, email) => (MICROSOFT, email),
            (Provider::ICloud, email) => (ICLOUD, email),
            (Provider::Google, _) => (GOOGLE, key),
        }
    }

    /// The item's text. The error leaves the bytes out (`FromUtf8Error` would list them).
    fn text(secret: Vec<u8>) -> Result<String, Error> {
        String::from_utf8(secret).map_err(|error| failed(error.utf8_error()))
    }

    impl SecretStore for Keychain {
        fn get(&self, key: &str) -> Result<Option<String>, Error> {
            let (service, account) = item(key);
            match generic_password(PasswordOptions::new_generic_password(service, account)) {
                Ok(secret) => text(secret).map(Some),
                Err(error) if error.code() == NOT_FOUND => Ok(None),
                Err(error) => Err(failed(error)),
            }
        }

        fn set(&self, key: &str, secret: &str) -> Result<(), Error> {
            let (service, account) = item(key);
            set_generic_password(service, account, secret.as_bytes()).map_err(failed)
        }

        fn delete(&self, key: &str) -> Result<(), Error> {
            let (service, account) = item(key);
            match delete_generic_password(service, account) {
                Err(error) if error.code() != NOT_FOUND => Err(failed(error)),
                _ => Ok(()),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn microsoft_grants_have_a_service_of_their_own() {
            assert_eq!(item("ada@example.com"), (GOOGLE, "ada@example.com"));
            assert_eq!(
                item("microsoft ada@example.com"),
                (MICROSOFT, "ada@example.com")
            );
            let google_cal = "calendar cal@example.com for ada@example.com";
            assert_eq!(item(google_cal), (GOOGLE, google_cal));
            let google_cal_for_ms = "calendar cal@example.com for microsoft ada@example.com";
            assert_eq!(item(google_cal_for_ms), (GOOGLE, google_cal_for_ms));
            let ms_cal_for_google = "calendar microsoft cal@example.com for ada@example.com";
            assert_eq!(item(ms_cal_for_google), (MICROSOFT, ms_cal_for_google));
            let ms_cal_for_ms = "calendar microsoft cal@example.com for microsoft ada@example.com";
            assert_eq!(item(ms_cal_for_ms), (MICROSOFT, ms_cal_for_ms));
            let ms_same_email = "calendar microsoft ada@example.com for ada@example.com";
            assert_eq!(item(ms_same_email), (MICROSOFT, ms_same_email));
            assert_ne!(item(ms_same_email), item("microsoft ada@example.com"));
        }

        #[test]
        fn icloud_passwords_have_a_service_of_their_own() {
            assert_eq!(item("icloud ada@icloud.com"), (ICLOUD, "ada@icloud.com"));
            let calendar = "calendar cal@example.com for icloud ada@icloud.com";
            assert_eq!(item(calendar), (GOOGLE, calendar));
        }

        #[test]
        fn a_garbled_item_stays_out_of_errors() {
            // The `Debug` of `FromUtf8Error` lists its bytes. `[49, 47, 47, …]` is `1//`.
            let error = text(b"1//secret\xff".to_vec()).unwrap_err();
            assert!(
                !format!("{error} {error:?}").contains("49, 47, 47"),
                "{error:?}"
            );
        }

        #[test]
        #[ignore = "writes to the login keychain"]
        fn round_trips_through_the_login_keychain() {
            let account = "exo-auth-test@example.invalid";
            Keychain.delete(account).unwrap();
            assert_eq!(Keychain.get(account).unwrap(), None);
            Keychain.set(account, "1//first").unwrap();
            Keychain.set(account, "1//second").unwrap();
            assert_eq!(Keychain.get(account).unwrap().as_deref(), Some("1//second"));
            Keychain.delete(account).unwrap();
            assert_eq!(Keychain.get(account).unwrap(), None);
            Keychain.delete(account).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_leaves_secrets_out() {
        let secrets = MemorySecrets::default();
        secrets.set("maya@brightmoor.co", "1//secret").unwrap();
        assert!(!format!("{secrets:?}").contains("1//secret"));
    }
}
