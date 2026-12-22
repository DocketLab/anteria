//! The admin's "Trusted" mark on outside services.
//!
//! An admin who has read a service's terms and data protection notice and found them safe for the
//! requests this server sends (no training on them, no keeping them beyond what the service needs,
//! no passing them on) marks the service as trusted, with a note saying what was checked. The mark
//! is the admin's statement, not something the server can check: it records who made it and when,
//! so that a reader can judge how fresh it is. It is shown on the admin Services and tool pages and
//! on `/doc` (date and note only, not the admin's name).
//!
//! The marks are kept in one setting, [`TRUSTED_SERVICES`], as JSON keyed by service name, and read
//! from the database by each page that shows them.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::db::Db;
use crate::tools::{ExternalService, EXTERNAL_SERVICES};

/// Setting holding the marks, as JSON `{service name: Trust}`.
pub const TRUSTED_SERVICES: &str = "trusted_services";

/// The longest note kept with a mark, in characters.
pub const NOTE_MAX: usize = 1000;

/// One mark: who made it, when (Unix seconds) and what they checked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trust {
    /// Username of the admin who made the mark.
    pub by: String,
    /// When the mark was made, in Unix seconds.
    pub at: i64,
    /// What the admin checked (terms, data protection notice…), at most [`NOTE_MAX`] characters.
    pub note: String,
}

/// The marks, by service name.
#[derive(Clone, Debug, Default)]
pub struct Marks(BTreeMap<String, Trust>);

impl Marks {
    /// The mark on `svc`, if it has one.
    pub fn get(&self, svc: &ExternalService) -> Option<&Trust> {
        self.0.get(svc.name)
    }

    /// Whether `svc` carries the admin's mark (used by the "trusted only" token filter).
    pub fn is_trusted(&self, svc: &ExternalService) -> bool {
        self.0.contains_key(svc.name)
    }

    #[cfg(test)]
    pub fn insert_for_test(&mut self, svc: &ExternalService) {
        self.0.insert(svc.name.into(), Trust { by: "test".into(), at: 0, note: String::new() });
    }

    /// How many of the catalogue's services are marked.
    pub fn count(&self) -> usize {
        EXTERNAL_SERVICES.iter().filter(|s| self.is_trusted(s)).count()
    }
}

/// The service of the catalogue with this name.
pub fn service(name: &str) -> Option<&'static ExternalService> {
    EXTERNAL_SERVICES.iter().copied().find(|s| s.name == name)
}

/// The stored marks. Marks for a service no longer in the catalogue are dropped.
pub async fn load(db: &Db) -> Result<Marks> {
    let Some((raw, _)) = db.get_setting(TRUSTED_SERVICES).await? else {
        return Ok(Marks::default());
    };
    let mut map: BTreeMap<String, Trust> = serde_json::from_str(&raw)
        .context("the stored trusted-service marks are not valid JSON")?;
    map.retain(|name, _| service(name).is_some());
    Ok(Marks(map))
}

/// Mark `svc` as trusted (`Some`) or remove its mark (`None`).
pub async fn set(db: &Db, svc: &ExternalService, mark: Option<Trust>) -> Result<()> {
    let Marks(mut map) = load(db).await?;
    match mark {
        Some(t) => map.insert(svc.name.to_string(), t),
        None => map.remove(svc.name),
    };
    if map.is_empty() {
        db.delete_setting(TRUSTED_SERVICES).await
    } else {
        db.set_setting(TRUSTED_SERVICES, serde_json::to_string(&map)?).await
    }
}

/// A note as typed in the form: CRLF made LF, trimmed. `Err` says what is wrong with it.
pub fn clean_note(raw: &str) -> Result<String, &'static str> {
    let note = raw.replace("\r\n", "\n").trim().to_string();
    if note.is_empty() {
        Err("Say what you checked: which terms, read when, and what they say about training and keeping requests.")
    } else if note.chars().count() > NOTE_MAX {
        Err("The note is too long (at most 1,000 characters).")
    } else {
        Ok(note)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{BRAVE, OPENALEX};

    #[tokio::test]
    async fn marks_are_stored_and_removed() {
        let db = Db::open_in_memory().expect("in-memory database");
        assert_eq!(load(&db).await.unwrap().count(), 0);
        let t =
            Trust { by: "admin".into(), at: 1_764_000_000, note: "Terms §4: no training.".into() };
        set(&db, &OPENALEX, Some(t.clone())).await.unwrap();
        set(&db, &BRAVE, Some(t.clone())).await.unwrap();
        let m = load(&db).await.unwrap();
        assert_eq!(m.get(&OPENALEX), Some(&t));
        assert_eq!(m.count(), 2);
        set(&db, &BRAVE, None).await.unwrap();
        let m = load(&db).await.unwrap();
        assert!(m.is_trusted(&OPENALEX) && !m.is_trusted(&BRAVE));
        set(&db, &OPENALEX, None).await.unwrap();
        assert!(
            db.get_setting(TRUSTED_SERVICES).await.unwrap().is_none(),
            "no empty setting left behind"
        );
    }

    #[tokio::test]
    async fn marks_of_unknown_services_are_dropped() {
        let db = Db::open_in_memory().expect("in-memory database");
        let raw =
            r#"{"Gone API":{"by":"a","at":1,"note":"x"},"OpenAlex":{"by":"a","at":1,"note":"y"}}"#;
        db.set_setting(TRUSTED_SERVICES, raw.into()).await.unwrap();
        let m = load(&db).await.unwrap();
        assert_eq!(m.0.len(), 1);
        assert!(m.is_trusted(&OPENALEX));
    }

    #[test]
    fn notes_are_checked() {
        assert!(clean_note("  \r\n ").is_err());
        assert!(clean_note(&"x".repeat(NOTE_MAX + 1)).is_err());
        assert_eq!(clean_note(" a\r\nb ").unwrap(), "a\nb");
    }
}
