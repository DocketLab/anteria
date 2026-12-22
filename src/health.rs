//! How each outside service answered lately, for the admin Services page: the last success and the last failure, and request counts since the server started.
//!
//! The last success and failure are kept across restarts: [`save`] writes them to the setting
//! [`SERVICE_HEALTH`] (at most once a minute, from a task in `main`), and [`load`] reads them back
//! at startup. The Services page needs them to say how long a key has gone unused, for services
//! that delete unused keys (the USPTO after 90 days). The counts start at zero at each start.
//!
//! Services are keyed by their [`crate::tools::ExternalService::name`]. OPS keeps its own status
//! (`OpsClient::status`), which `main` copies here with [`note_ops`] before each save.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::db::Db;
use crate::tools::EXTERNAL_SERVICES;

/// Setting holding the last answers, as JSON `{service name: Saved}`.
pub const SERVICE_HEALTH: &str = "service_health";

/// What is known about one outside service's recent answers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    /// Unix time of the last answer that worked.
    pub ok_at: Option<i64>,
    /// Unix time and reason of the last failure.
    pub failed: Option<(i64, String)>,
    /// The last failure was the service refusing the key (HTTP 401 or 403, or its own "invalid key").
    pub key_refused: bool,
    /// Since the server started.
    pub calls: u64,
    /// Of [`Entry::calls`], how many failed.
    pub failures: u64,
}

/// What is kept of an entry across restarts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Saved {
    /// See [`Entry::ok_at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ok_at: Option<i64>,
    /// See [`Entry::failed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed: Option<(i64, String)>,
    /// See [`Entry::key_refused`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    key_refused: bool,
}

/// The entries of every service that has been called, by service name.
static HEALTH: LazyLock<Mutex<HashMap<&'static str, Entry>>> = LazyLock::new(Mutex::default);
/// Something changed since the last [`save`].
static DIRTY: AtomicBool = AtomicBool::new(false);

/// The entries. A poisoned lock is taken over: each update leaves an entry consistent.
fn lock() -> std::sync::MutexGuard<'static, HashMap<&'static str, Entry>> {
    HEALTH.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether a failure's reason says the service refused the key. The callers' texts: "refused the
/// key" (USPTO, Brave) and "answered HTTP 401/403" (OpenAlex, CORE, Crossref, arXiv).
fn is_key_refusal(why: &str) -> bool {
    why.contains("refused the key")
        || why.starts_with("answered HTTP 401")
        || why.starts_with("answered HTTP 403")
}

/// Note how a request to `service` ended. A "not found" answer is a working service: record
/// it as `Ok`.
pub fn record(service: &'static str, result: Result<(), &str>) {
    crate::progress::count_request(service, result.is_ok());
    let now = chrono::Utc::now().timestamp();
    let mut h = lock();
    let e = h.entry(service).or_default();
    e.calls += 1;
    match result {
        Ok(()) => e.ok_at = Some(now),
        Err(why) => {
            e.failures += 1;
            e.failed = Some((now, why.chars().take(300).collect()));
            e.key_refused = is_key_refusal(why);
        }
    }
    DIRTY.store(true, Ordering::Relaxed);
}

/// Copy OPS's own record (`OpsClient::status`) here, so that it is saved with the others. OPS
/// counts its requests itself, so the counts are left alone.
pub fn note_ops(ok_at: Option<i64>, failed: Option<(i64, String)>) {
    if ok_at.is_none() && failed.is_none() {
        return;
    }
    let mut h = lock();
    let e = h.entry(crate::tools::EPO_OPS.name).or_default();
    let ok_at = ok_at.or(e.ok_at);
    let failed = failed.or_else(|| e.failed.clone());
    if (e.ok_at, &e.failed) != (ok_at, &failed) {
        e.key_refused = failed.as_ref().is_some_and(|f| f.1.contains("401") || f.1.contains("403"));
        (e.ok_at, e.failed) = (ok_at, failed);
        DIRTY.store(true, Ordering::Relaxed);
    }
}

/// What is known about `service` (an [`crate::tools::ExternalService::name`]), if it was called.
pub fn get(service: &str) -> Option<Entry> {
    lock().get(service).cloned()
}

/// Read the last answers saved before the server stopped. Entries for services no longer in the
/// catalogue are dropped; the counts start at zero.
pub async fn load(db: &Db) -> Result<()> {
    let Some((raw, _)) = db.get_setting(SERVICE_HEALTH).await? else { return Ok(()) };
    let saved: BTreeMap<String, Saved> =
        serde_json::from_str(&raw).context("the stored service answers are not valid JSON")?;
    let names: Vec<&'static str> = EXTERNAL_SERVICES.iter().map(|s| s.name).collect();
    merge(&mut lock(), &saved, &names);
    Ok(())
}

/// Add the saved answers of the services `names` to `h`.
fn merge(
    h: &mut HashMap<&'static str, Entry>,
    saved: &BTreeMap<String, Saved>,
    names: &[&'static str],
) {
    for name in names {
        if let Some(s) = saved.get(*name) {
            let e = h.entry(name).or_default();
            // An answer recorded since the start is newer than the saved one.
            e.ok_at = e.ok_at.or(s.ok_at);
            if e.failed.is_none() {
                (e.failed, e.key_refused) = (s.failed.clone(), s.key_refused);
            }
        }
    }
}

/// The part of each entry that is kept across restarts.
fn snapshot(h: &HashMap<&'static str, Entry>) -> BTreeMap<String, Saved> {
    h.iter()
        .map(|(k, e)| {
            (
                k.to_string(),
                Saved { ok_at: e.ok_at, failed: e.failed.clone(), key_refused: e.key_refused },
            )
        })
        .collect()
}

/// Write the last answers to the database, if anything changed since the last call.
pub async fn save(db: &Db) -> Result<()> {
    if !DIRTY.swap(false, Ordering::Relaxed) {
        return Ok(());
    }
    let json = serde_json::to_string(&snapshot(&lock()))?;
    let r = db.set_setting(SERVICE_HEALTH, json).await;
    if r.is_err() {
        DIRTY.store(true, Ordering::Relaxed);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_success_and_failure() {
        let s = "test service (health)";
        assert_eq!(get(s), None);
        record(s, Ok(()));
        record(s, Err("answered HTTP 502"));
        let e = get(s).unwrap();
        assert_eq!((e.calls, e.failures), (2, 1));
        assert!(e.ok_at.is_some());
        assert_eq!(e.failed.unwrap().1, "answered HTTP 502");
        assert!(!e.key_refused);
        record(s, Err("the USPTO refused the key, HTTP 403"));
        assert!(get(s).unwrap().key_refused);
        record(s, Err("answered HTTP 401: invalid api key"));
        assert!(get(s).unwrap().key_refused);
    }

    #[test]
    fn last_answers_survive_a_restart() {
        let mut before = HashMap::new();
        before.insert(
            "svc",
            Entry {
                ok_at: Some(5),
                failed: Some((9, "refused the key".into())),
                key_refused: true,
                calls: 3,
                failures: 1,
            },
        );
        let json = serde_json::to_string(&snapshot(&before)).unwrap();
        assert!(!json.contains("calls"), "{json}");
        let saved: BTreeMap<String, Saved> = serde_json::from_str(&json).unwrap();
        let mut after = HashMap::new();
        merge(&mut after, &saved, &["svc", "other"]);
        let e = &after["svc"];
        assert_eq!((e.ok_at, e.calls, e.failures, e.key_refused), (Some(5), 0, 0, true));
        assert!(!after.contains_key("other"));
        // An answer since the start wins over the saved one.
        let mut fresh = HashMap::new();
        fresh.insert("svc", Entry { ok_at: Some(20), ..Default::default() });
        merge(&mut fresh, &saved, &["svc"]);
        assert_eq!(fresh["svc"].ok_at, Some(20));
    }
}
