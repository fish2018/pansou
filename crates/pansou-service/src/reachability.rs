use pansou_net::Probe;
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::Notify,
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;

pub(super) const PROBE_BUDGET: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(3);
const HEALTHY_TTL: Duration = Duration::from_secs(300);
const DOWN_TTL: Duration = Duration::from_secs(60);
const REQUIRED_FAILURES: u32 = 2;

#[derive(serde::Serialize)]
pub struct TgHealth {
    pub reachable: bool,
    pub reason: String,
    pub fail_streak: u32,
    pub required_failures: u32,
    pub checked_seconds_ago: Option<u64>,
}

#[derive(Default)]
struct LastCheck {
    checked: Option<Instant>,
    next_probe: Option<Instant>,
    search_failures: u32,
    failures: u32,
    reason: String,
}

#[derive(Default)]
pub(super) struct Gate {
    closed: AtomicBool,
    last: Mutex<LastCheck>,
    recheck: Notify,
}

impl Gate {
    pub(super) fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub(super) fn health(&self) -> TgHealth {
        let last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        TgHealth {
            reachable: !self.closed(),
            reason: if last.checked.is_some() {
                last.reason.clone()
            } else {
                "尚未探测（按可达处理）".into()
            },
            fail_streak: last.failures,
            required_failures: REQUIRED_FAILURES,
            checked_seconds_ago: last.checked.map(|at| at.elapsed().as_secs()),
        }
    }

    pub(super) fn observe_search(&self, at: Instant, outcome: Probe) {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.checked.is_some_and(|checked| checked > at) {
            return;
        }
        if let Probe::Response(status) = outcome {
            last.checked = Some(at);
            last.next_probe = Some(at + HEALTHY_TTL);
            last.failures = 0;
            last.search_failures = 0;
            last.reason = format!("搜索返回 HTTP {status}");
            self.closed.store(false, Ordering::Relaxed);
        } else if !self.closed() {
            last.search_failures = last.search_failures.saturating_add(1);
            if last.search_failures == REQUIRED_FAILURES {
                last.next_probe = Some(Instant::now());
                self.recheck.notify_one();
            }
        }
    }

    pub(super) fn record(&self, started: Instant, outcome: Probe) {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        // A search can succeed while a slower HEAD is still in flight.
        if last.checked.is_some_and(|checked| checked > started) {
            return;
        }
        let delay = match outcome {
            Probe::Response(status) => {
                last.failures = 0;
                last.reason = format!("探测返回 HTTP {status}");
                HEALTHY_TTL
            }
            Probe::Timeout | Probe::TransportError => {
                let confirming = last.search_failures >= REQUIRED_FAILURES;
                last.failures = last.failures.saturating_add(1);
                let cause = if outcome == Probe::Timeout {
                    "超时"
                } else {
                    "传输错误"
                };
                if confirming {
                    last.reason = format!("连续搜索失败，探测复核{cause}");
                    DOWN_TTL
                } else if last.failures < REQUIRED_FAILURES {
                    last.reason = format!(
                        "探测{cause}（连续失败 {}/{REQUIRED_FAILURES}，暂不改判）",
                        last.failures
                    );
                    RETRY
                } else {
                    last.reason = format!("连续 {} 次探测失败，{cause}", last.failures);
                    DOWN_TTL
                }
            }
            Probe::Deferred => {
                last.next_probe = Some(Instant::now() + RETRY);
                return;
            }
        };
        let closed = last.failures > 0
            && (last.failures >= REQUIRED_FAILURES || last.search_failures >= REQUIRED_FAILURES);
        let changed = self.closed.swap(closed, Ordering::Relaxed) != closed;
        if changed || last.checked.is_none() || last.failures == 1 {
            tracing::info!(
                reachable = !closed,
                fail_streak = last.failures,
                ?outcome,
                "TG reachability"
            );
        }
        let now = Instant::now();
        last.checked = Some(now);
        last.search_failures = 0;
        last.next_probe = Some(now + delay);
    }

    pub(super) async fn monitor<F: Future<Output = Probe>>(
        &self,
        cancel: CancellationToken,
        mut probe: impl FnMut() -> F,
    ) {
        cancel
            .run_until_cancelled(async {
                loop {
                    let next = self
                        .last
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .next_probe;
                    let now = Instant::now();
                    if let Some(deadline) = next.filter(|deadline| *deadline > now) {
                        tokio::select! {
                            _ = sleep_until(deadline) => (),
                            _ = self.recheck.notified() => (),
                        }
                        continue;
                    }
                    self.record(now, probe().await);
                }
            })
            .await;
    }
}
