//! The parts of tool results that did not fit the response limit, kept in memory so the
//! `continue_result` tool can serve them without asking OPS again.
//!
//! OPS sends a result in full; `crate::fit` shrinks it to the caller's limit and hands over the
//! [`Rest`] it left out. Each kept rest gets an unguessable continuation token, is served only to
//! the user whose call produced it, and is forgotten after `ttl` or when the cache needs the room
//! (oldest first, within `capacity` characters in total). Serving a rest shrinks it again, so a long
//! result can be read part after part, each part with its own token. Nothing is written to disk: a
//! restart forgets every rest, and the notes keep their other hints (`next_range`, `not_returned`)
//! for that case.

use crate::fit::Rest;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The rests of results that did not fit, by continuation token (see the module docs).
pub struct ResultCache {
    /// Total size of the rests kept, in characters; 0 turns the cache off.
    capacity: usize,
    /// How long a rest is kept.
    ttl: Duration,
    /// The rests kept, by continuation token. A poisoned lock is taken over: every change is a single
    /// map operation.
    entries: Mutex<HashMap<String, Entry>>,
}

/// One kept rest.
struct Entry {
    /// The user whose call produced it; nobody else is served it.
    user_id: i64,
    /// What was left out of the result.
    rest: Rest,
    /// Its size in characters, counted against the capacity.
    size: usize,
    /// When it was kept, for the time limit and to drop the oldest first.
    stored: Instant,
}

impl ResultCache {
    /// A cache of `capacity` characters keeping each rest for `ttl`.
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        ResultCache { capacity, ttl, entries: Mutex::new(HashMap::new()) }
    }

    /// Whether rests are kept at all (a capacity or time of 0 turns the cache off).
    pub fn enabled(&self) -> bool {
        self.capacity > 0 && !self.ttl.is_zero()
    }

    /// How long a rest is kept, in whole minutes (at least 1), as the notes state it.
    pub fn minutes(&self) -> u64 {
        (self.ttl.as_secs() / 60).max(1)
    }

    /// Keep `rest` for `user_id` and return its continuation token, or None when the cache is off
    /// or the rest alone is larger than the whole cache.
    pub fn put(&self, user_id: i64, rest: Rest) -> Option<String> {
        let size = rest.size();
        if !self.enabled() || size > self.capacity {
            return None;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        entries.retain(|_, e| now.duration_since(e.stored) < self.ttl);
        let mut used: usize = entries.values().map(|e| e.size).sum();
        while used + size > self.capacity {
            let Some(oldest) = entries.iter().min_by_key(|(_, e)| e.stored).map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(e) = entries.remove(&oldest) {
                used -= e.size;
            }
        }
        let token = new_token();
        entries.insert(token.clone(), Entry { user_id, rest, size, stored: now });
        Some(token)
    }

    /// The rest behind `token`, if it is still kept and belongs to `user_id`. It stays kept until it
    /// expires, so a call that was lost on the way can be repeated.
    pub fn get(&self, user_id: i64, token: &str) -> Option<Rest> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        entries.retain(|_, e| now.duration_since(e.stored) < self.ttl);
        // Another user's token is reported like an unknown one.
        entries.get(token).filter(|e| e.user_id == user_id).map(|e| e.rest.clone())
    }
}

/// The families that `family` with `numbers` fetched recently, per user, so that a later batch
/// can answer a number already seen as a member with `same_family_as` instead of asking OPS
/// again. A portfolio is usually compared over several batches (20 numbers each, and OPS allows
/// only a few dozen `inpadoc` requests a minute), and the same family often comes up in more than
/// one, under another publication of it.
///
/// Each family is kept with the number it was asked for, its id, `summary` and `priorities`,
/// under every member's publication key (see `tools::number_key`), for `ttl` (the same time as
/// result rests). Like rests, families are kept per user (another user's lookups are not
/// revealed), only in memory, and the oldest go first when more than `max_keys` keys are kept.
pub struct FamilyMemo {
    /// How long a family is kept.
    ttl: Duration,
    /// The most member keys kept, over all users.
    max_keys: usize,
    /// The families by (user id, publication key); a family is shared by the keys of all its members.
    entries: Mutex<HashMap<(i64, String), std::sync::Arc<KnownFamily>>>,
}

/// A family fetched earlier.
#[derive(Debug, PartialEq)]
pub struct KnownFamily {
    /// The number it was asked for.
    pub number: String,
    /// The INPADOC family id, as `family` returns it.
    pub family_id: serde_json::Value,
    /// The `summary` `family` returned for it.
    pub summary: serde_json::Value,
    /// Its `priorities`, when they were fetched.
    pub priorities: Option<serde_json::Value>,
    /// The members' publication keys, with and without kind code.
    pub keys: Vec<String>,
    /// The members' publication and application numbers, for `granted_as`.
    pub filings: Vec<crate::family::Filing>,
    /// When it was kept.
    stored: Instant,
}

impl KnownFamily {
    /// A family to remember (its time is set by [`FamilyMemo::put`]).
    pub fn new(
        number: &str,
        family_id: serde_json::Value,
        summary: serde_json::Value,
        priorities: Option<serde_json::Value>,
        keys: Vec<String>,
        filings: Vec<crate::family::Filing>,
    ) -> Self {
        KnownFamily {
            number: number.to_string(),
            family_id,
            summary,
            priorities,
            keys,
            filings,
            stored: Instant::now(),
        }
    }
}

impl FamilyMemo {
    /// A memo keeping at most `max_keys` member keys, each for `ttl`.
    pub fn new(max_keys: usize, ttl: Duration) -> Self {
        FamilyMemo { ttl, max_keys, entries: Mutex::new(HashMap::new()) }
    }

    /// Remember a family fetched for `user_id` under each of its member keys.
    pub fn put(&self, user_id: i64, mut fam: KnownFamily) {
        if self.max_keys == 0
            || self.ttl.is_zero()
            || fam.keys.is_empty()
            || fam.keys.len() > self.max_keys
        {
            return;
        }
        let now = Instant::now();
        fam.stored = now;
        let fam = std::sync::Arc::new(fam);
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, f| now.duration_since(f.stored) < self.ttl);
        while entries.len() + fam.keys.len() > self.max_keys {
            let Some(oldest) = entries.values().min_by_key(|f| f.stored).cloned() else { break };
            entries.retain(|_, f| !std::sync::Arc::ptr_eq(f, &oldest));
        }
        for k in &fam.keys {
            entries.insert((user_id, k.clone()), fam.clone());
        }
    }

    /// The family `key` (a publication key) was seen in for `user_id`, if still kept.
    pub fn get(&self, user_id: i64, key: &str) -> Option<std::sync::Arc<KnownFamily>> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(&(user_id, key.to_string()))
            .filter(|f| Instant::now().duration_since(f.stored) < self.ttl)
            .cloned()
    }
}

/// Recent `published_search` responses, per user, so that repeating a search (to compare query
/// variants, to count after paging, or after a lost response) does not spend the search quota
/// again: OPS allows this server only a few searches a minute, and publication data does not change
/// within minutes.
///
/// A page is kept under the request it answered (path with constituents, query and range), as OPS
/// sent it, for `ttl`; the oldest pages go first when they would take more than `capacity` bytes.
/// Each query's `total` is also kept on its own (a few bytes), so a count (`range` 1-1) is answered
/// from any page of the same query seen within `ttl`. Like result rests, entries are per user and
/// only in memory.
pub struct SearchCache {
    /// The most bytes of pages kept, over all users; 0 turns the cache off.
    capacity: usize,
    /// How long a page or a total is kept.
    ttl: Duration,
    /// The pages by (user id, request key).
    pages: Mutex<HashMap<(i64, String), std::sync::Arc<CachedSearch>>>,
    /// The totals by (user id, query), with when they were seen.
    totals: Mutex<HashMap<(i64, String), (u64, Instant)>>,
}

/// A search response as OPS sent it.
#[derive(Debug)]
pub struct CachedSearch {
    /// Its `Content-Type`, served again with it.
    pub content_type: String,
    /// The body as OPS sent it.
    pub body: Vec<u8>,
    /// When it was kept.
    stored: Instant,
}

/// The most query totals kept, over all users.
const MAX_TOTALS: usize = 100_000;

impl SearchCache {
    /// A cache of `capacity` bytes keeping each page and total for `ttl`.
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        SearchCache {
            capacity,
            ttl,
            pages: Mutex::new(HashMap::new()),
            totals: Mutex::new(HashMap::new()),
        }
    }

    /// Whether searches are kept at all (a capacity or time of 0 turns the cache off).
    pub fn enabled(&self) -> bool {
        self.capacity > 0 && !self.ttl.is_zero()
    }

    /// The page kept for `user_id` under `key`, with its age.
    pub fn page(
        &self,
        user_id: i64,
        key: &str,
    ) -> Option<(std::sync::Arc<CachedSearch>, Duration)> {
        let pages = self.pages.lock().unwrap_or_else(|e| e.into_inner());
        let p = pages.get(&(user_id, key.to_string()))?;
        let age = p.stored.elapsed();
        (age < self.ttl).then(|| (p.clone(), age))
    }

    /// Keep a page for `user_id` under `key`, unless it alone is larger than the whole cache.
    pub fn put_page(&self, user_id: i64, key: &str, content_type: &str, body: &[u8]) {
        if !self.enabled() || body.len() > self.capacity {
            return;
        }
        let now = Instant::now();
        let mut pages = self.pages.lock().unwrap_or_else(|e| e.into_inner());
        pages.retain(|_, p| now.duration_since(p.stored) < self.ttl);
        let mut used: usize = pages.values().map(|p| p.body.len()).sum();
        while used + body.len() > self.capacity {
            let Some(oldest) = pages.iter().min_by_key(|(_, p)| p.stored).map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(p) = pages.remove(&oldest) {
                used -= p.body.len();
            }
        }
        let page = CachedSearch {
            content_type: content_type.to_string(),
            body: body.to_vec(),
            stored: now,
        };
        pages.insert((user_id, key.to_string()), std::sync::Arc::new(page));
    }

    /// The total of `query` seen for `user_id`, with its age.
    pub fn total(&self, user_id: i64, query: &str) -> Option<(u64, Duration)> {
        let totals = self.totals.lock().unwrap_or_else(|e| e.into_inner());
        let (n, at) = totals.get(&(user_id, query.to_string()))?;
        let age = at.elapsed();
        (age < self.ttl).then_some((*n, age))
    }

    /// Keep the total of `query` for `user_id`. Past [`MAX_TOTALS`], expired totals are dropped, and
    /// all of them if that is not enough (they are cheap to get again).
    pub fn put_total(&self, user_id: i64, query: &str, total: u64) {
        if !self.enabled() {
            return;
        }
        let now = Instant::now();
        let mut totals = self.totals.lock().unwrap_or_else(|e| e.into_inner());
        if totals.len() >= MAX_TOTALS {
            totals.retain(|_, (_, at)| now.duration_since(*at) < self.ttl);
            if totals.len() >= MAX_TOTALS {
                totals.clear();
            }
        }
        totals.insert((user_id, query.to_string()), (total, now));
    }
}

/// "c_" and 32 hex digits (128 random bits).
fn new_token() -> String {
    let mut raw = [0u8; 16];
    rand::Rng::fill(&mut rand::thread_rng(), &mut raw);
    format!("c_{}", hex::encode(raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(n: usize) -> Rest {
        Rest::Text("x".repeat(n))
    }

    #[test]
    fn kept_for_its_user_only() {
        let c = ResultCache::new(1_000, Duration::from_secs(900));
        let t = c.put(1, Rest::Json(json!({"a": [1, 2]}))).unwrap();
        assert!(t.starts_with("c_") && t.len() == 34, "{t}");
        assert_eq!(c.get(1, &t), Some(Rest::Json(json!({"a": [1, 2]}))));
        // Still there for a repeated call; never for another user or an unknown token.
        assert!(c.get(1, &t).is_some());
        assert_eq!(c.get(2, &t), None);
        assert_eq!(c.get(1, "c_00000000000000000000000000000000"), None);
        assert_ne!(c.put(1, text(1)).unwrap(), t, "tokens are unique");
        assert_eq!(c.minutes(), 15);
    }

    #[test]
    fn oldest_make_room_and_oversized_or_disabled_are_not_kept() {
        let c = ResultCache::new(1_000, Duration::from_secs(900));
        let a = c.put(1, text(400)).unwrap();
        let b = c.put(1, text(400)).unwrap();
        let d = c.put(1, text(400)).unwrap(); // over 1,000: the oldest goes
        assert_eq!(
            (c.get(1, &a).is_some(), c.get(1, &b).is_some(), c.get(1, &d).is_some()),
            (false, true, true)
        );
        assert!(c.put(1, text(1_001)).is_none(), "larger than the whole cache");
        assert!(c.get(1, &b).is_some(), "a refused rest evicts nothing");
        assert!(ResultCache::new(0, Duration::from_secs(900)).put(1, text(1)).is_none());
        assert!(!ResultCache::new(1_000, Duration::ZERO).enabled());
    }

    #[test]
    fn families_are_kept_per_user_by_member() {
        let m = FamilyMemo::new(5, Duration::from_secs(900));
        let keys = |a: &[&str]| a.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        m.put(
            1,
            KnownFamily::new(
                "EP.1.A1",
                json!("100"),
                json!({"members": 2}),
                None,
                keys(&["EP1A1", "EP1", "US11B2"]),
                vec![],
            ),
        );
        let f = m.get(1, "US11B2").unwrap();
        assert_eq!((f.number.as_str(), &f.family_id), ("EP.1.A1", &json!("100")));
        assert!(m.get(2, "US11B2").is_none(), "not another user's");
        assert!(m.get(1, "EP2A1").is_none());
        // Over 5 keys: the oldest family goes, all its keys at once.
        m.put(
            1,
            KnownFamily::new(
                "EP.2.A1",
                json!("200"),
                json!({}),
                None,
                keys(&["EP2A1", "EP2", "JP2"]),
                vec![],
            ),
        );
        assert!(m.get(1, "EP1").is_none() && m.get(1, "US11B2").is_none());
        assert!(m.get(1, "JP2").is_some());
        // A family larger than the whole memo, or a memo turned off, keeps nothing.
        m.put(
            1,
            KnownFamily::new(
                "EP.3.A1",
                json!("300"),
                json!({}),
                None,
                keys(&["a", "b", "c", "d", "e", "f"]),
                vec![],
            ),
        );
        assert!(m.get(1, "a").is_none() && m.get(1, "JP2").is_some());
        let off = FamilyMemo::new(5, Duration::ZERO);
        off.put(
            1,
            KnownFamily::new("EP.1.A1", json!("100"), json!({}), None, keys(&["EP1"]), vec![]),
        );
        assert!(off.get(1, "EP1").is_none());
    }

    #[test]
    fn families_expire() {
        let m = FamilyMemo::new(10, Duration::from_millis(30));
        m.put(
            1,
            KnownFamily::new("EP.1.A1", json!("100"), json!({}), None, vec!["EP1".into()], vec![]),
        );
        std::thread::sleep(Duration::from_millis(60));
        assert!(m.get(1, "EP1").is_none());
    }

    #[test]
    fn searches_are_kept_per_user_and_within_capacity() {
        let c = SearchCache::new(1_000, Duration::from_secs(900));
        c.put_page(1, "a", "application/json", &[b'x'; 400]);
        assert_eq!(c.page(1, "a").unwrap().0.body.len(), 400);
        assert!(c.page(2, "a").is_none(), "not another user's");
        c.put_page(1, "b", "application/json", &[b'x'; 400]);
        c.put_page(1, "c", "application/json", &[b'x'; 400]);
        assert!(
            c.page(1, "a").is_none() && c.page(1, "b").is_some() && c.page(1, "c").is_some(),
            "the oldest made room"
        );
        c.put_page(1, "d", "application/json", &[b'x'; 1_001]);
        assert!(c.page(1, "d").is_none(), "larger than the whole cache");
        c.put_total(1, "pa=x", 812);
        assert_eq!(c.total(1, "pa=x").map(|t| t.0), Some(812));
        assert!(c.total(2, "pa=x").is_none());
        let off = SearchCache::new(0, Duration::from_secs(900));
        off.put_page(1, "a", "application/json", b"x");
        off.put_total(1, "q", 1);
        assert!(off.page(1, "a").is_none() && off.total(1, "q").is_none());
        let short = SearchCache::new(1_000, Duration::from_millis(30));
        short.put_page(1, "a", "application/json", b"x");
        short.put_total(1, "q", 1);
        std::thread::sleep(Duration::from_millis(60));
        assert!(short.page(1, "a").is_none() && short.total(1, "q").is_none());
    }

    #[test]
    fn rests_expire() {
        let c = ResultCache::new(1_000, Duration::from_millis(30));
        let t = c.put(1, text(10)).unwrap();
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(c.get(1, &t), None);
    }
}
