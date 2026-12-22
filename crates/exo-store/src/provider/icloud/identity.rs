//! Who an iCloud account is: its name, and every address it gets and sends mail with.
//!
//! An account signs in with one address and can have more: the same name at Apple's older
//! domains, aliases, and addresses at a domain of its own, whose mail Apple keeps in the same
//! inbox. No protocol lists them, so they're gathered from where they show (the calendars'
//! account, what was sent, whom Apple delivered to), and the outgoing server says which of them
//! the account may send from.

use std::collections::HashSet;

use super::folders::Role;
use super::index::Filter;
use super::{Account, ICloud, parse};
use crate::api::Failure;
use crate::db::Mailbox;
use crate::error::Result;
use crate::model::Alias;
use crate::quota::Lane;
use crate::sync::ATTEMPTS;

/// The domains of Apple's addresses. A name is the same person's at each.
const DOMAINS: [&str; 3] = ["icloud.com", "me.com", "mac.com"];

/// Domains that no one but their owner hosts. An Apple Account can be named after an address at
/// one, whose mail isn't in iCloud.
const ELSEWHERE: [&str; 20] = [
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "msn.com",
    "yahoo.com",
    "ymail.com",
    "aol.com",
    "proton.me",
    "protonmail.com",
    "pm.me",
    "gmx.com",
    "gmx.de",
    "gmx.net",
    "web.de",
    "qq.com",
    "163.com",
    "126.com",
    "naver.com",
];

/// How many of the newest messages are read for the addresses they were sent from, and as many
/// for those they came to.
const NEWEST: u32 = 60;

impl ICloud {
    /// Who the account is: its addresses, and the name on the last message it sent from each, since
    /// iCloud has no other to give. An address without one goes by the account's.
    pub(super) async fn whoami(&self) -> Result<Account> {
        let email = self.mail.email().to_owned();
        let own = email.to_lowercase();
        let mut addresses = vec![own.clone()];
        if let Some((name, domain)) = own.split_once('@')
            && DOMAINS.contains(&domain)
        {
            addresses.extend(
                DOMAINS
                    .iter()
                    .filter(|other| **other != domain)
                    .map(|other| format!("{name}@{other}")),
            );
        }
        let sent = self.newest(true, "FROM").await?;
        let named = |address: &str| {
            sent.iter()
                .find(|from| from.name.is_some() && from.email.eq_ignore_ascii_case(address))
                .and_then(|from| from.name.clone())
        };
        let name = named(&email).or_else(|| sent.iter().find_map(|from| from.name.clone()));
        let delivered = self.newest(false, "ORIGINAL-RECIPIENT").await?;

        let listed = match self.calendar.home().await {
            Ok(home) => home.addresses.clone(),
            Err(error) => {
                log::info!("iCloud didn't say what addresses the account has: {error}");
                Vec::new()
            }
        };
        let certain: Vec<String> = listed
            .into_iter()
            .chain(sent.iter().map(|from| from.email.clone()))
            .map(|address| address.to_lowercase())
            .collect();
        let mut found: Vec<String> = Vec::new();
        for address in certain
            .iter()
            .cloned()
            .chain(delivered.into_iter().map(|to| to.email.to_lowercase()))
        {
            if !addresses.contains(&address) && !found.contains(&address) && in_icloud(&address) {
                found.push(address);
            }
        }
        if !found.is_empty() {
            match self.mail.senders(&found).await {
                Ok(allowed) => found = allowed,
                Err(error) => {
                    log::info!("iCloud didn't say what it sends from: {error}");
                    // A sender can write the header that says whom a message was delivered to.
                    found.retain(|address| certain.contains(address));
                }
            }
        }
        addresses.extend(found.iter().cloned());

        let alias = |email: String, primary: bool| Alias {
            name: named(&email).or_else(|| name.clone()),
            email,
            signature: None,
            default: primary,
            primary,
            active: true,
        };
        Ok(Account {
            addresses,
            aliases: std::iter::once(alias(email, true))
                .chain(found.into_iter().map(|email| alias(email, false)))
                .collect(),
            name,
        })
    }

    /// The addresses in header `field` of the newest messages, newest first, each once with every
    /// name it had: of those the account sent, or of the others.
    async fn newest(&self, sent: bool, field: &str) -> Result<Vec<Mailbox>, Failure> {
        let folders = self.folders().await?;
        let filter = Filter {
            folders: if sent {
                let sent = folders.folder(Role::Sent).map(str::to_owned);
                sent.into_iter().collect()
            } else {
                folders.without(&[Role::Sent, Role::Drafts, Role::Junk])
            },
            flag: None,
        };
        let messages = self.index.page(&filter, (i64::MAX, i64::MAX), NEWEST)?;
        let blocks = self
            .header_fields(&messages, field, Lane::Show, ATTEMPTS)
            .await?;
        let mut seen = HashSet::new();
        Ok(blocks
            .iter()
            .filter_map(|block| {
                let headers = parse::headers(block);
                let [header] = headers.as_slice() else {
                    // More than one isn't only Apple's doing.
                    return None;
                };
                // `Original-Recipient: rfc822;ada@example.com` (RFC 8098)
                let value = header
                    .value
                    .split_once(';')
                    .filter(|(kind, _)| kind.trim().eq_ignore_ascii_case("rfc822"))
                    .map_or(header.value.as_str(), |(_, address)| address);
                Mailbox::parse_list(value).into_iter().next()
            })
            .filter(|mailbox| mailbox.email.contains('@'))
            .map(|mailbox| Mailbox {
                name: mailbox.name.filter(|name| !name.trim().is_empty()),
                ..mailbox
            })
            .filter(|mailbox| seen.insert((mailbox.email.to_lowercase(), mailbox.name.clone())))
            .collect())
    }
}

/// Whether `address` can be one whose mail is in iCloud.
fn in_icloud(address: &str) -> bool {
    address.rsplit_once('@').is_some_and(|(name, domain)| {
        !name.is_empty() && domain.contains('.') && !ELSEWHERE.contains(&domain)
    })
}

#[cfg(test)]
mod tests {
    use super::in_icloud;

    #[test]
    fn an_address_hosted_elsewhere_is_not_in_icloud() {
        assert!(in_icloud("ada@lovelace.example"));
        assert!(in_icloud("other@icloud.com"));
        assert!(!in_icloud("ada@gmail.com"));
        assert!(!in_icloud("ada"));
        assert!(!in_icloud("@icloud.com"));
    }
}
