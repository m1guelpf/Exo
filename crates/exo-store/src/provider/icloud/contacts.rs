//! iCloud's contacts (`CardDAV`), as the people the store lists. Only cards that changed since the
//! last listing are read again.

use std::collections::{BTreeMap, HashSet};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use icloud::content::Component;
use icloud::{Error, Resource};
use jiff::Timestamp;
use url::Url;

use super::ICloud;
use crate::contacts::{ContactList, ProviderContact, ProviderContacts};
use crate::error::Result;

/// What a contact photo's locator starts with. The card's path and version follow.
const PHOTO: &str = "icloud://contacts";

/// The version of each card, by path, which is what a listing's sync token holds.
type Versions = BTreeMap<String, String>;

impl ICloud {
    /// The account's contacts, and whether all of them could be read. When they couldn't, they're
    /// as `kept` had them.
    pub(super) async fn sync_contacts(
        &self,
        kept: Option<&ProviderContacts>,
        listed: Timestamp,
    ) -> (ProviderContacts, bool) {
        let kept = kept.map(|kept| &kept.saved);
        let (saved, complete) = match self.list_contacts(kept).await {
            Ok(saved) => (saved, true),
            Err(error) => {
                log::warn!("reading iCloud contacts: {error}");
                (kept.cloned().unwrap_or_default(), false)
            }
        };
        let contacts = ProviderContacts {
            listed,
            saved,
            directory: ContactList::default(),
            other: ContactList::default(),
        };
        (contacts, complete)
    }

    async fn list_contacts(&self, kept: Option<&ContactList>) -> Result<ContactList, Error> {
        let known: Versions = kept
            .and_then(|kept| kept.sync_token.as_deref())
            .and_then(|token| serde_json::from_str(token).ok())
            .unwrap_or_default();
        let mut versions = Versions::new();
        let mut contacts = Vec::new();
        for book in self.contacts.collections().await? {
            let cards = self.contacts.versions(&book.url).await?;
            let (same, changed): (Vec<Resource>, Vec<Resource>) =
                cards.into_iter().partition(|card| {
                    card.etag.is_some() && known.get(card.url.path()) == card.etag.as_ref()
                });
            let same: HashSet<&str> = same.iter().map(|card| card.url.path()).collect();
            contacts.extend(
                kept.iter()
                    .flat_map(|kept| &kept.contacts)
                    .filter(|contact| same.contains(contact.person.as_str()))
                    .cloned(),
            );
            versions.extend(
                same.iter()
                    .filter_map(|path| Some(((*path).to_owned(), known.get(*path)?.clone()))),
            );
            let urls: Vec<Url> = changed.into_iter().map(|card| card.url).collect();
            for card in self.contacts.files(&book.url, &urls).await? {
                contacts.extend(people(&card));
                if let Some(etag) = card.etag {
                    versions.insert(card.url.path().to_owned(), etag);
                }
            }
        }
        Ok(ContactList {
            sync_token: serde_json::to_string(&versions).ok(),
            contacts,
        })
    }

    /// The photo at `locator`, or `None` when its card has none now.
    pub(super) async fn contact_photo(&self, locator: &str) -> Result<Option<Vec<u8>>> {
        let Some(path) = locator
            .strip_prefix(PHOTO)
            .and_then(|rest| rest.split('#').next())
        else {
            return Ok(None);
        };
        match self.read_photo(path).await {
            Err(error) if matches!(error.status(), Some(404 | 410)) => Ok(None),
            other => other.map_err(crate::error::Error::ICloud),
        }
    }

    async fn read_photo(&self, path: &str) -> Result<Option<Vec<u8>>, Error> {
        let home = self.contacts.home().await?;
        let Some(url) = home.folders.first().and_then(|home| home.join(path).ok()) else {
            return Ok(None);
        };
        let card = self.contacts.file(&url).await?;
        let cards = Component::parse(&card.data);
        let Some(photo) = cards.first().and_then(|card| card.get("PHOTO")) else {
            return Ok(None);
        };
        // The photo itself, on its own or in a `data:` URL, or where it is.
        let inline = match photo.value.split_once(";base64,") {
            Some((_, data)) => Some(data),
            None if photo.param("ENCODING").is_some() => Some(photo.value.as_str()),
            None => None,
        };
        if let Some(data) = inline {
            let data: String = data.split_whitespace().collect();
            return Ok(BASE64_STANDARD.decode(data).ok());
        }
        match Url::parse(photo.value.trim()) {
            Ok(url) => self.contacts.bytes(&url).await.map(Some),
            Err(_) => Ok(None),
        }
    }
}

/// The person on `card`, once for each of their addresses.
fn people(card: &Resource) -> Vec<ProviderContact> {
    let cards = Component::parse(&card.data);
    let Some(contact) = cards.first().filter(|card| card.name == "VCARD") else {
        return Vec::new();
    };
    // A group's members are cards of their own.
    if ["KIND", "X-ADDRESSBOOKSERVER-KIND"].iter().any(|kind| {
        contact
            .get(kind)
            .is_some_and(|kind| kind.value.trim().eq_ignore_ascii_case("group"))
    }) {
        return Vec::new();
    }
    let filled = |text: String| Some(text.trim().to_owned()).filter(|text| !text.is_empty());
    let text = |name: &str| contact.get(name).and_then(|line| filled(line.text()));
    let name = text("FN").or_else(|| {
        // Family, given, additional, prefix, suffix.
        let fields = contact.get("N")?.fields();
        let field = |at: usize| fields.get(at).map_or("", String::as_str).trim();
        filled(format!("{} {}", field(1), field(0)))
    });
    let company = contact
        .get("ORG")
        .and_then(|line| filled(line.fields().into_iter().next()?));
    let path = card.url.path();
    let photo = contact.get("PHOTO").map(|_| {
        let version = card.etag.as_deref().unwrap_or_default().trim_matches('"');
        format!("{PHOTO}{path}#{version}")
    });
    let mut seen = HashSet::new();
    contact
        .all("EMAIL")
        .filter_map(|line| filled(line.text()))
        .filter(|email| email.contains('@') && seen.insert(email.to_lowercase()))
        .map(|email| ProviderContact {
            person: path.to_owned(),
            email,
            name: name.clone(),
            photo: photo.clone(),
            company: company.clone(),
            title: text("TITLE"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(card: &str) -> Vec<ProviderContact> {
        people(&Resource {
            url: "https://p1-contacts.icloud.com/1/carddavhome/card/ada.vcf"
                .parse()
                .unwrap(),
            etag: Some("\"7\"".into()),
            data: format!("BEGIN:VCARD\r\nVERSION:3.0\r\n{card}END:VCARD\r\n"),
        })
    }

    #[test]
    fn a_card_is_a_contact_for_each_address() {
        let people = read(
            "N:Lovelace;Ada;;;\r\nFN:Ada Lovelace\r\nORG:Analytical\\, Inc;Engines\r\n\
             TITLE:Countess\r\nEMAIL;type=HOME:ada@example.com\r\n\
             item1.EMAIL;type=INTERNET:Ada@Work.example\r\nEMAIL:ADA@example.com\r\n\
             PHOTO;ENCODING=b;TYPE=JPEG:AAAA\r\n",
        );
        let emails: Vec<&str> = people.iter().map(|one| one.email.as_str()).collect();
        assert_eq!(emails, ["ada@example.com", "Ada@Work.example"]);
        assert_eq!(people[0].name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(people[0].company.as_deref(), Some("Analytical, Inc"));
        assert_eq!(people[0].title.as_deref(), Some("Countess"));
        assert_eq!(
            people[0].photo.as_deref(),
            Some("icloud://contacts/1/carddavhome/card/ada.vcf#7")
        );
    }

    #[test]
    fn a_card_without_a_full_name_goes_by_its_parts() {
        let people = read("N:Lovelace;Ada;;;\r\nFN:\r\nEMAIL:ada@example.com\r\n");
        assert_eq!(people[0].name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(people[0].photo, None);
    }

    #[test]
    fn groups_and_cards_without_an_address_are_left_out() {
        assert!(read("X-ADDRESSBOOKSERVER-KIND:group\r\nEMAIL:a@b.example\r\n").is_empty());
        assert!(read("FN:Ada\r\nTEL:123\r\n").is_empty());
    }
}
