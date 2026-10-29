//! Per-job HTTP accounting. A [`Usage`] scoped over a future with [`scope`]
//! counts the requests made from it, and from every task it starts with
//! [`Activity::spawn`](super::Activity::spawn), which carries the scope along.
//!
//! The outermost layer ([`layer`]) counts each request per host and tags it
//! with the caller's `Usage`, so layers that run in other tasks (coalescer,
//! scheduler) still know who it is for. A coalesced batch carries every
//! member's `Usage`, and [`QuotaCounter`](super::QuotaCounter) charges the
//! units it spends to each of them: two jobs sharing a batch both pay for it,
//! so their sum can exceed what the ledger books.

use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use dashmap::DashMap;
use serde::Serialize;
use tokio::task::futures::TaskLocalFuture;

use super::{BodyExtractorCow, Error, HttpClient, Request, Response};

/// What a piece of work's requests cost.
#[derive(Debug, Default)]
pub struct Usage {
    youtube_units: Arc<AtomicU64>,
    domains: DashMap<String, DomainCounts>,
}

#[derive(Debug, Default)]
struct DomainCounts {
    in_flight: AtomicUsize,
    done: AtomicUsize,
}

/// One domain's request counts, as returned by [`Usage::domains`]. Cache hits
/// count: `done` is every request made, not every upstream call.
#[derive(Clone, Debug, Serialize)]
pub struct DomainActivity {
    pub host: String,
    pub in_flight: usize,
    pub done: usize,
}

impl Usage {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// YouTube Data API units spent on this work's behalf.
    pub fn youtube_units(&self) -> u64 {
        self.youtube_units.load(Ordering::Relaxed)
    }

    /// The counter behind [`youtube_units`](Self::youtube_units), for code
    /// that takes a plain counter.
    pub fn youtube_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.youtube_units)
    }

    pub(crate) fn charge_youtube_unit(&self) {
        self.youtube_units.fetch_add(1, Ordering::Relaxed);
    }

    /// Domains with an in-flight request first, then by host name, so a
    /// truncated display shows what's actually happening right now.
    pub fn domains(&self) -> Vec<DomainActivity> {
        let mut out: Vec<DomainActivity> = self
            .domains
            .iter()
            .map(|e| DomainActivity {
                host: e.key().clone(),
                in_flight: e.in_flight.load(Ordering::Relaxed),
                done: e.done.load(Ordering::Relaxed),
            })
            .collect();
        out.sort_by(|a, b| {
            b.in_flight
                .cmp(&a.in_flight)
                .then_with(|| a.host.cmp(&b.host))
        });
        out
    }

    fn start<'a>(&'a self, host: &'a str) -> InFlight<'a> {
        self.domains
            .entry(host.to_owned())
            .or_default()
            .in_flight
            .fetch_add(1, Ordering::Relaxed);
        InFlight { usage: self, host }
    }
}

/// A request in flight, done once dropped (finished, failed or cancelled).
struct InFlight<'a> {
    usage: &'a Usage,
    host: &'a str,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Some(counts) = self.usage.domains.get(self.host) {
            counts.in_flight.fetch_sub(1, Ordering::Relaxed);
            counts.done.fetch_add(1, Ordering::Relaxed);
        }
    }
}

tokio::task_local! {
    static CURRENT: Option<Arc<Usage>>;
}

/// Run `fut` with its requests counted in `usage`.
pub async fn scope<F: Future>(usage: Arc<Usage>, fut: F) -> F::Output {
    CURRENT.scope(Some(usage), fut).await
}

/// The `Usage` the current task's requests are counted in.
pub fn current() -> Option<Arc<Usage>> {
    CURRENT.try_with(Clone::clone).ok().flatten()
}

/// `fut` in the current task's scope, for running it in another task.
pub(crate) fn inherit<F: Future>(fut: F) -> TaskLocalFuture<Option<Arc<Usage>>, F> {
    CURRENT.scope(current(), fut)
}

/// Add `from` to `into`, skipping any already there.
pub(crate) fn extend(into: &mut Vec<Arc<Usage>>, from: &[Arc<Usage>]) {
    for usage in from {
        if !into.iter().any(|u| Arc::ptr_eq(u, usage)) {
            into.push(Arc::clone(usage));
        }
    }
}

/// Wrap `inner` so every request is counted in, and tagged with, the
/// caller's `Usage`. Must be the outermost layer: it reads the scope from
/// the task the request is made in.
pub fn layer(inner: Arc<dyn HttpClient>) -> Arc<dyn HttpClient> {
    Arc::new(UsageLayer { inner })
}

struct UsageLayer {
    inner: Arc<dyn HttpClient>,
}

#[async_trait]
impl HttpClient for UsageLayer {
    async fn make_request(
        &self,
        mut req: Request,
        body_extractor: BodyExtractorCow<'static>,
    ) -> Result<Arc<Response>, Error> {
        let Some(usage) = current() else {
            return self.inner.make_request(req, body_extractor).await;
        };
        let host = extract_host(&req.url).to_owned();
        let _in_flight = usage.start(&host);
        extend(&mut req.usage, std::slice::from_ref(&usage));
        self.inner.make_request(req, body_extractor).await
    }
}

fn extract_host(url: &str) -> &str {
    url.split_once("://")
        .and_then(|(_, rest)| rest.split('/').next())
        .unwrap_or("unknown")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{Usage, current, scope};
    use crate::http::Activity;

    #[tokio::test]
    async fn spawned_tasks_inherit_the_scope() {
        let usage = Usage::new();
        let seen = scope(Arc::clone(&usage), async {
            Activity::new().spawn(async { current() }).await.unwrap()
        })
        .await;
        assert!(seen.is_some_and(|u| Arc::ptr_eq(&u, &usage)));
        assert!(
            Activity::new()
                .spawn(async { current() })
                .await
                .unwrap()
                .is_none()
        );
    }
}
