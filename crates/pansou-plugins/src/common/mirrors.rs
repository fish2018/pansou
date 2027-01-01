//! Retry a public search on a different origin only until a result has been published.
use super::{PluginError, SearchContext};
use pansou_core::Record;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::time::{Instant, timeout_at};

#[derive(Clone, Default)]
pub(crate) struct Attempt(Arc<AtomicBool>);

impl Attempt {
    pub async fn publish(&self, ctx: &SearchContext, rows: Vec<Record>) -> Result<(), PluginError> {
        ctx.publish(rows).await?;
        self.0.store(true, Ordering::Relaxed);
        Ok(())
    }
}

pub(crate) struct Mirrors<'a> {
    urls: &'a [&'a str],
    retry_at: Mutex<BTreeMap<usize, Instant>>,
}

impl<'a> Mirrors<'a> {
    pub const fn new(urls: &'a [&'a str]) -> Self {
        Self {
            urls,
            retry_at: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn primary(&self) -> Option<&str> {
        self.urls.first().copied()
    }

    pub async fn first<T, F, Fut>(&self, ctx: &SearchContext, fetch: F) -> Result<T, PluginError>
    where
        F: Fn(&'a str, Attempt) -> Fut,
        Fut: Future<Output = Result<T, PluginError>>,
    {
        let mut last = PluginError::Invalid;
        let mut available = (0..self.urls.len())
            .filter(|index| {
                self.retry_at
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(index)
                    .is_none_or(|until| *until <= Instant::now())
            })
            .peekable();
        while let Some(index) = available.next() {
            let url = self.urls[index];
            let now = Instant::now();
            let remaining = ctx.background_deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                return Err(PluginError::Timeout);
            }
            // Keep time for a backup until the first verified detail. After publication
            // finish the current origin using the rest of the shared search budget.
            let limit = if available.peek().is_some() && remaining > Duration::from_secs(2) {
                now + (remaining * 2 / 3).min(Duration::from_secs(10))
            } else {
                ctx.background_deadline
            };
            let attempt = Attempt::default();
            let search = fetch(url, attempt.clone());
            tokio::pin!(search);
            let result = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(PluginError::Cancelled),
                result = timeout_at(limit, &mut search) => result,
            };
            if attempt.0.load(Ordering::Relaxed) {
                self.retry_at
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&index);
                return match result {
                    Ok(finished) => finished,
                    Err(_) => tokio::select! {
                        biased;
                        _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
                        result = timeout_at(ctx.background_deadline, search) => result.unwrap_or(Err(PluginError::Timeout)),
                    },
                };
            }
            let result = result.unwrap_or(Err(PluginError::Timeout));
            match result {
                Ok(value) => {
                    self.retry_at
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&index);
                    return Ok(value);
                }
                Err(PluginError::Network(pansou_net::Error::Http(e)))
                    if e.status()
                        .is_some_and(|s| matches!(s.as_u16(), 401 | 403 | 428)) =>
                {
                    return Err(PluginError::Protected);
                }
                Err(
                    err @ (PluginError::Timeout
                    | PluginError::Invalid
                    | PluginError::Json(_)
                    | PluginError::Network(_)),
                ) => last = err,
                Err(err) => return Err(err),
            }
            if remaining >= Duration::from_secs(2) {
                self.retry_at
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(index, Instant::now() + Duration::from_secs(60));
            }
        }
        Err(last)
    }
}

#[cfg(test)]
#[tokio::test]
async fn failover_respects_empty_results_cooldown_and_recovery() -> Result<(), PluginError> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (ctx, _rx) = super::test_context("mirrors")?;
    let mirrors = Mirrors::new(&["primary", "backup"]);
    let calls = AtomicUsize::new(0);
    for _ in 0..2 {
        let calls = &calls;
        let result = mirrors
            .first(&ctx, |host, _| async move {
                if host == "primary" {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Err(PluginError::Timeout)
                } else {
                    Ok(host)
                }
            })
            .await?;
        assert_eq!(result, "backup");
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    mirrors
        .retry_at
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(0, Instant::now());
    let result = mirrors
        .first(&ctx, |host, _| async move {
            assert_eq!(host, "primary");
            Ok(Vec::<u8>::new())
        })
        .await?;
    assert!(result.is_empty());
    assert!(matches!(
        mirrors
            .first::<(), _, _>(&ctx, |_, _| async { Err(PluginError::Invalid) })
            .await,
        Err(PluginError::Invalid)
    ));
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn no_failover_on_login_rate_limit_or_after_publication() -> Result<(), PluginError> {
    let (mut ctx, mut rx) = super::test_context("mirrors")?;
    let mirrors = Mirrors::new(&["primary", "backup"]);
    for protected in [true, false] {
        let result = mirrors
            .first::<(), _, _>(&ctx, |host, _| async move {
                assert_eq!(host, "primary");
                Err(if protected {
                    PluginError::Protected
                } else {
                    PluginError::RateLimited
                })
            })
            .await;
        assert!(matches!(
            result,
            Err(PluginError::Protected | PluginError::RateLimited)
        ));
    }
    let result = mirrors
        .first::<(), _, _>(&ctx, |host, attempt| {
            let ctx = &ctx;
            async move {
                assert_eq!(host, "primary");
                attempt.publish(ctx, vec![Record::default()]).await?;
                Err(PluginError::Invalid)
            }
        })
        .await;
    assert!(matches!(result, Err(PluginError::Invalid)));
    assert!(rx.try_recv().is_ok() && rx.try_recv().is_err());
    ctx.cancel.cancel();
    let never = |_, _| async { panic!("should not start a cancelled or expired search") };
    assert!(matches!(
        mirrors.first::<(), _, _>(&ctx, never).await,
        Err(PluginError::Cancelled)
    ));
    ctx.background_deadline = Instant::now();
    assert!(matches!(
        mirrors.first::<(), _, _>(&ctx, never).await,
        Err(PluginError::Timeout)
    ));
    Ok(())
}
