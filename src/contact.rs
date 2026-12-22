//! The contact address sent to outside services that ask for one.
//!
//! Some services ask the client for an email address instead of, or before, a key:
//!
//! - **OpenAlex** issues a free key to an address (`POST /api-keys`) and emails a link that turns
//!   it on. The address is sent only when the admin presses "Request a key" on the Services page.
//! - **Crossref** serves requests that carry a `mailto=` parameter from its faster "polite" pool.
//!   The address goes with every Crossref request, only once the admin turns that on.
//!
//! The admin enters one default address on the Account page (an alias is advised, so that it can be
//! filtered or dropped, and shows which service leaked it if spam arrives); each service can use
//! its own address instead. Nothing here is shown on `/doc` or to MCP users.
//!
//! Stored in two settings: [`CONTACT_EMAIL`] (the default address, plain text) and
//! [`CONTACT_SERVICES`] (JSON `{slug: PerService}`); the last OpenAlex key request in
//! [`OPENALEX_KEY_REQUEST`].

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::db::Db;

/// Setting holding the default contact address, as plain text.
pub const CONTACT_EMAIL: &str = "contact_email";
/// Setting holding each service's own settings, as JSON `{slug: PerService}`.
pub const CONTACT_SERVICES: &str = "contact_services";
/// Setting holding the last OpenAlex key request, as JSON [`KeyRequest`].
pub const OPENALEX_KEY_REQUEST: &str = "openalex_key_request";

/// The longest address kept, in characters.
pub const EMAIL_MAX: usize = 254;

/// A service that takes a contact address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asker {
    /// OpenAlex, which emails a key to the address on request.
    OpenAlex,
    /// Crossref, which serves requests carrying `mailto=` from its "polite" pool.
    Crossref,
}

impl Asker {
    /// Every service that takes an address, in the order the admin pages list them.
    pub const ALL: [Asker; 2] = [Asker::OpenAlex, Asker::Crossref];

    /// The key of this service in [`CONTACT_SERVICES`] and in admin form names.
    pub fn slug(self) -> &'static str {
        match self {
            Asker::OpenAlex => "openalex",
            Asker::Crossref => "crossref",
        }
    }

    /// This service's entry in the catalogue of outside services.
    pub fn service(self) -> &'static crate::tools::ExternalService {
        match self {
            Asker::OpenAlex => &crate::tools::OPENALEX,
            Asker::Crossref => &crate::tools::CROSSREF,
        }
    }

    /// When the address is sent, for the admin pages.
    pub fn when(self) -> &'static str {
        match self {
            Asker::OpenAlex => "only when \"Request a key\" is pressed in its card on the Services page",
            Asker::Crossref => {
                "with every Crossref request (as mailto=), once switched on in its card on the Services page"
            }
        }
    }

    /// The [`Asker`] that is the outside service `svc`, if it takes an address.
    pub fn of(svc: &crate::tools::ExternalService) -> Option<Asker> {
        Asker::ALL.into_iter().find(|a| a.service().name == svc.name)
    }
}

/// A service's own settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerService {
    /// Its own address instead of the default one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Send the address with every request (Crossref).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub send: bool,
}

/// Where a service's address comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum From {
    /// The default address from the Account page.
    Default,
    /// The service's own address.
    Own,
}

/// Everything stored about contact addresses (see the module docs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Contact {
    /// The default address, if the admin entered one.
    pub default: Option<String>,
    /// Each service's own settings, by [`Asker::slug`]; a service with default settings is absent.
    pub per: BTreeMap<String, PerService>,
}

impl Contact {
    /// The settings of `a` (all defaults when none are stored).
    pub fn of(&self, a: Asker) -> PerService {
        self.per.get(a.slug()).cloned().unwrap_or_default()
    }

    /// The address `a` gets: its own, else the default.
    pub fn address(&self, a: Asker) -> Option<(&str, From)> {
        match self.per.get(a.slug()).and_then(|p| p.email.as_deref()) {
            Some(e) => Some((e, From::Own)),
            None => self.default.as_deref().map(|e| (e, From::Default)),
        }
    }

    /// The `mailto=` for Crossref requests, when the admin turned it on and there is an address.
    pub fn crossref_mailto(&self) -> Option<String> {
        self.of(Asker::Crossref)
            .send
            .then(|| self.address(Asker::Crossref).map(|(e, _)| e.to_string()))
            .flatten()
    }
}

/// Read the contact settings from the database.
pub async fn load(db: &Db) -> Result<Contact> {
    let default = db.get_setting(CONTACT_EMAIL).await?.map(|(v, _)| v);
    let per = match db.get_setting(CONTACT_SERVICES).await? {
        Some((raw, _)) => {
            serde_json::from_str(&raw).context("the stored contact settings are not valid JSON")?
        }
        None => BTreeMap::new(),
    };
    Ok(Contact { default, per })
}

/// Store the default address, or remove it with `None`.
pub async fn set_default(db: &Db, email: Option<String>) -> Result<()> {
    match email {
        Some(e) => db.set_setting(CONTACT_EMAIL, e).await,
        None => db.delete_setting(CONTACT_EMAIL).await,
    }
}

/// Store the settings of service `a`. Default settings are removed rather than stored, and the
/// whole setting is deleted when no service has any.
pub async fn set_service(db: &Db, a: Asker, p: PerService) -> Result<()> {
    let mut c = load(db).await?;
    if p == PerService::default() {
        c.per.remove(a.slug());
    } else {
        c.per.insert(a.slug().to_string(), p);
    }
    if c.per.is_empty() {
        db.delete_setting(CONTACT_SERVICES).await
    } else {
        db.set_setting(CONTACT_SERVICES, serde_json::to_string(&c.per)?).await
    }
}

/// An address as typed: trimmed; empty is `None`. `Err` says what is wrong with it.
pub fn clean_email(raw: &str) -> Result<Option<String>, &'static str> {
    let e = raw.trim();
    if e.is_empty() {
        return Ok(None);
    }
    let ok = e.chars().count() <= EMAIL_MAX
        && !e.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ',' | ';' | '"')
        })
        && e.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty()
                && !domain.contains('@')
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
        });
    if ok {
        Ok(Some(e.to_string()))
    } else {
        Err("This is not an email address (name@example.org).")
    }
}

/// The last OpenAlex key request: the address it went to and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRequest {
    /// The address the key was requested for.
    pub to: String,
    /// When it was requested, in Unix seconds.
    pub at: i64,
}

/// The last OpenAlex key request, if any. A stored value that does not parse counts as none.
pub async fn key_request(db: &Db) -> Result<Option<KeyRequest>> {
    match db.get_setting(OPENALEX_KEY_REQUEST).await? {
        Some((raw, _)) => Ok(serde_json::from_str(&raw).ok()),
        None => Ok(None),
    }
}

/// Record an OpenAlex key request, or forget it with `None`.
pub async fn set_key_request(db: &Db, r: Option<&KeyRequest>) -> Result<()> {
    match r {
        Some(r) => db.set_setting(OPENALEX_KEY_REQUEST, serde_json::to_string(r)?).await,
        None => db.delete_setting(OPENALEX_KEY_REQUEST).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert_eq!(clean_email("  "), Ok(None));
        assert_eq!(
            clean_email(" name+anteria@example.org "),
            Ok(Some("name+anteria@example.org".into()))
        );
        for bad in [
            "name",
            "name@",
            "@example.org",
            "a@b",
            "a b@example.org",
            "a@example.org, b@example.org",
            "a@.org",
        ] {
            assert!(clean_email(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn default_and_own_addresses() {
        let db = Db::open_in_memory().expect("in-memory database");
        let c = load(&db).await.unwrap();
        assert_eq!((c.address(Asker::Crossref), c.crossref_mailto()), (None, None));
        set_default(&db, Some("me+anteria@example.org".into())).await.unwrap();
        let c = load(&db).await.unwrap();
        assert_eq!(c.address(Asker::OpenAlex), Some(("me+anteria@example.org", From::Default)));
        assert_eq!(c.crossref_mailto(), None, "not sent until turned on");
        set_service(
            &db,
            Asker::Crossref,
            PerService { email: Some("me+crossref@example.org".into()), send: true },
        )
        .await
        .unwrap();
        let c = load(&db).await.unwrap();
        assert_eq!(c.crossref_mailto().as_deref(), Some("me+crossref@example.org"));
        assert_eq!(c.address(Asker::OpenAlex).map(|a| a.1), Some(From::Default));
        set_service(&db, Asker::Crossref, PerService::default()).await.unwrap();
        assert!(
            db.get_setting(CONTACT_SERVICES).await.unwrap().is_none(),
            "no empty setting left behind"
        );
        set_default(&db, None).await.unwrap();
        assert_eq!(load(&db).await.unwrap(), Contact::default());
    }
}
