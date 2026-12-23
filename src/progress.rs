//! What a tool call is doing while it waits, for the MCP client.
//!
//! `crate::mcp` runs each tool call inside [`scope`] with the caller's user id and, when the
//! client can receive them, a channel for progress messages. Code deep in the call (the OPS
//! pacer, the `family` batch) reads the user id to queue fairly and sends messages with
//! [`report`], without the context being passed through every function. `crate::mcp` turns the
//! messages into `notifications/progress` or `notifications/message` on the response stream.
//!
//! The context is task-local: it does not follow work handed to `tokio::spawn`.

use std::future::Future;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

/// How often a waiting call says it is still waiting.
pub const HEARTBEAT: Duration = Duration::from_secs(10);

/// What code deep inside a tool call needs to know about the call, without being passed it (see
/// the module docs).
#[derive(Clone, Default)]
pub struct CallContext {
    /// The user the call is for, used to queue fairly for shared budgets.
    pub user_id: i64,
    /// Where progress messages go, when the client streams the response; `None` otherwise.
    pub progress: Option<UnboundedSender<String>>,
    /// Counts the requests to outside services (see [`Meter`]); `None`: not counted.
    pub meter: Option<std::sync::Arc<Meter>>,
    /// The OPS requests it sent and may send; `None`: neither counted nor limited here.
    pub budget: Option<std::sync::Arc<Budget>>,
}

/// The OPS requests one tool call sent, each counted as a call toward the daily limits, and how
/// many it may send before a limit is reached.
#[derive(Default)]
pub struct Budget {
    /// Requests sent so far.
    sent: std::sync::atomic::AtomicI64,
    /// The most it may send, and what to say when it would send more; unset: no limit.
    limit: std::sync::OnceLock<(i64, String)>,
}

impl Budget {
    /// Allow `max` requests, `reached` being the error of the next one. Set once, before the first.
    pub fn allow(&self, max: i64, reached: String) {
        let _ = self.limit.set((max, reached));
    }

    /// Calls it counts for beyond the call itself: the requests after the first.
    pub fn more_calls(&self) -> i64 {
        (self.sent.load(std::sync::atomic::Ordering::Relaxed) - 1).max(0)
    }
}

/// The current call's [`Budget`].
pub fn budget() -> Option<std::sync::Arc<Budget>> {
    CALL.try_with(|c| c.budget.clone()).ok().flatten()
}

/// Why the current call may send no further OPS request, when a daily limit is reached.
pub fn refused() -> Option<String> {
    let b = budget()?;
    let (max, reached) = b.limit.get()?;
    (b.sent.load(std::sync::atomic::Ordering::Relaxed) >= *max).then(|| reached.clone())
}

/// Count one OPS request toward the current call's [`Budget`].
pub fn spend() {
    if let Some(b) = budget() {
        b.sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

tokio::task_local! {
    static CALL: CallContext;
}

/// Run `f` with `ctx` as its call context.
pub async fn scope<F: Future>(ctx: CallContext, f: F) -> F::Output {
    CALL.scope(ctx, f).await
}

/// The user the current call is for; 0 outside a tool call.
pub fn user_id() -> i64 {
    CALL.try_with(|c| c.user_id).unwrap_or(0)
}

/// Whether the current call's client receives progress messages (its response is streamed), so
/// that it hears from a waiting call every [`HEARTBEAT`] and the call may wait longer.
pub fn listening() -> bool {
    CALL.try_with(|c| c.progress.is_some()).unwrap_or(false)
}

/// Tell the client what the call is waiting for. Does nothing when nobody listens.
pub fn report(message: impl Into<String>) {
    let _ = CALL.try_with(|c| {
        if let Some(tx) = &c.progress {
            let _ = tx.send(message.into());
        }
    });
}

/// The current call's [`Meter`], to hand to work it spawns (a portfolio job) so that its
/// requests are counted for the same call.
pub fn meter() -> Option<std::sync::Arc<Meter>> {
    CALL.try_with(|c| c.meter.clone()).ok().flatten()
}

/// Count a request the current call sent to the outside service named `service` (an
/// [`crate::tools::ExternalService::name`]). Does nothing outside a metered call.
pub fn count_request(service: &'static str, ok: bool) {
    let _ = CALL.try_with(|c| {
        if let Some(m) = &c.meter {
            m.add(service, 1, u64::from(!ok), 0);
        }
    });
}

/// Count `bytes` the current call received from the outside service named `service`.
pub fn count_bytes(service: &'static str, bytes: usize) {
    let _ = CALL.try_with(|c| {
        if let Some(m) = &c.meter {
            m.add(service, 0, 0, bytes as u64);
        }
    });
}

/// What one call (a tool call or a watch run) asked of each outside service: requests, failed
/// requests and bytes received. When the last handle is dropped (the call is over, and any job it
/// started too), the counts are written to the `service_usage` table, so that the dashboard can
/// show the use of each service by account, token and tool.
pub struct Meter {
    /// The account the call was made for.
    pub user_id: i64,
    /// The access token used, `None` for calls made without one (a watch run, the admin's test calls).
    pub token_id: Option<i64>,
    /// The tool that was called, or `watch` for a watch run.
    pub tool: String,
    /// Where the counts are written when the meter is dropped.
    db: crate::db::Db,
    /// Per service name: requests, failed requests, bytes received.
    counts: std::sync::Mutex<std::collections::BTreeMap<&'static str, [u64; 3]>>,
}

impl Meter {
    /// A meter for one call; hand clones of the `Arc` to whatever does work for that call.
    pub fn new(
        db: crate::db::Db,
        user_id: i64,
        token_id: Option<i64>,
        tool: impl Into<String>,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Meter {
            user_id,
            token_id,
            tool: tool.into(),
            db,
            counts: Default::default(),
        })
    }

    /// Add to the counts of `service`. A poisoned lock is taken over: the counts are plain numbers.
    fn add(&self, service: &'static str, requests: u64, failures: u64, bytes: u64) {
        let mut c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        let e = c.entry(service).or_default();
        e[0] += requests;
        e[1] += failures;
        e[2] += bytes;
    }

    /// Bytes received so far from the service named `service`.
    pub fn bytes(&self, service: &str) -> i64 {
        let c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        c.get(service).map_or(0, |[_, _, bytes]| *bytes as i64)
    }

    /// The counts by service id, for the services in the catalogue.
    pub fn rows(&self) -> Vec<crate::db::ServiceUse> {
        let c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        c.iter()
            .filter_map(|(name, [requests, failures, bytes])| {
                let svc = crate::tools::EXTERNAL_SERVICES.iter().find(|s| s.name == *name)?;
                Some(crate::db::ServiceUse {
                    service: svc.id.to_string(),
                    requests: *requests as i64,
                    failures: *failures as i64,
                    bytes: *bytes as i64,
                })
            })
            .filter(|r| r.requests > 0 || r.bytes > 0)
            .collect()
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        let rows = self.rows();
        if rows.is_empty() {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        let (db, user_id, token_id, tool) =
            (self.db.clone(), self.user_id, self.token_id, std::mem::take(&mut self.tool));
        rt.spawn(async move {
            if let Err(e) = db.log_service_usage(user_id, token_id, tool, rows).await {
                tracing::error!("failed to log service usage: {e:#}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn meter_counts_by_service_and_writes_when_dropped() {
        let db = crate::db::Db::open_in_memory().unwrap();
        let uid = db
            .create_user(crate::db::UserFields { name: "ann".into(), ..Default::default() })
            .await
            .unwrap();
        let m = Meter::new(db.clone(), uid, None, "literature_search");
        let ctx = CallContext { user_id: uid, meter: Some(m.clone()), ..Default::default() };
        scope(ctx, async {
            count_request(crate::tools::OPENALEX.name, true);
            count_bytes(crate::tools::OPENALEX.name, 1200);
            count_request(crate::tools::CORE.name, false);
            count_request("not a service", true);
        })
        .await;
        // Outside a metered call nothing is counted.
        count_request(crate::tools::CORE.name, true);
        let rows = m.rows();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].service.as_str(), rows[0].requests, rows[0].failures), ("core", 1, 1));
        assert_eq!(
            (rows[1].service.as_str(), rows[1].requests, rows[1].bytes),
            ("openalex", 1, 1200)
        );
        drop(m);
        for _ in 0..50 {
            tokio::task::yield_now().await;
            if !db.service_totals(&crate::db::UsageFilter::default()).await.unwrap().is_empty() {
                break;
            }
        }
        let totals = db.service_totals(&crate::db::UsageFilter::default()).await.unwrap();
        assert_eq!(totals.iter().map(|t| t.requests).sum::<i64>(), 2);
    }
}
