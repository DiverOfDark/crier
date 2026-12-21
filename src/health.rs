//! `GET /health` for the platform's checks: healthy while the poll loop
//! keeps finishing cycles.
//!
//! A cycle that fails (a source or the LLM is down) still counts: restarting
//! crier would not fix those. Only a loop that stops finishing cycles at all,
//! such as one stuck on a request, turns the check unhealthy.

use axum::{extract::State, http::StatusCode, routing::get, Router};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Slack on top of two poll intervals for one long cycle: up to ten posts,
/// each with an article fetch, an LLM call and Telegram's spacing.
const CYCLE_SLACK: Duration = Duration::from_secs(15 * 60);

/// When the loop last showed it is alive: at start and after each cycle.
pub struct Health {
    last_beat: AtomicU64,
    allowed: Duration,
}

impl Health {
    pub fn new(poll_interval: Duration) -> Arc<Self> {
        Arc::new(Self {
            last_beat: AtomicU64::new(now()),
            allowed: poll_interval * 2 + CYCLE_SLACK,
        })
    }

    /// Records that a cycle ended, successfully or not.
    pub fn beat(&self) {
        self.last_beat.store(now(), Ordering::Relaxed);
    }

    pub fn is_healthy(&self) -> bool {
        let since = now().saturating_sub(self.last_beat.load(Ordering::Relaxed));
        since <= self.allowed.as_secs()
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn router(health: Arc<Health>) -> Router {
    Router::new()
        .route("/health", get(check))
        .with_state(health)
}

async fn check(State(health): State<Arc<Health>>) -> (StatusCode, &'static str) {
    if health.is_healthy() {
        (StatusCode::OK, "ok\n")
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "the poll loop has not finished a cycle in time\n",
        )
    }
}

/// Binds `addr` and serves the check in the background.
pub async fn serve(addr: SocketAddr, health: Arc<Health>) -> anyhow::Result<SocketAddr> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, router(health)).await {
            tracing::error!(error = %e, "health server stopped");
        }
    });
    tracing::info!(%bound, "serving /health");
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn healthy_until_the_loop_stops_beating() {
        let h = Health::new(Duration::from_secs(60));
        assert!(h.is_healthy());
        // The last beat was longer ago than two intervals and the slack.
        let stale = now() - (2 * 60 + CYCLE_SLACK.as_secs() + 1);
        h.last_beat.store(stale, Ordering::Relaxed);
        assert!(!h.is_healthy());
        h.beat();
        assert!(h.is_healthy());
    }

    #[tokio::test]
    async fn answers_over_http() {
        let h = Health::new(Duration::from_secs(60));
        let addr = serve("127.0.0.1:0".parse().unwrap(), h.clone())
            .await
            .unwrap();
        let url = format!("http://{addr}/health");
        let ok = reqwest::get(&url).await.unwrap();
        assert_eq!(ok.status(), 200);

        h.last_beat.store(0, Ordering::Relaxed);
        let stale = reqwest::get(&url).await.unwrap();
        assert_eq!(stale.status(), 503);

        let other = reqwest::get(format!("http://{addr}/")).await.unwrap();
        assert_eq!(other.status(), 404);
    }
}
