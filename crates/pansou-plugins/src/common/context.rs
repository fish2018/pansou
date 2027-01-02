use async_trait::async_trait;
use pansou_core::{Ext, MediaTagBudget, Record};
use pansou_net::Http;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::{
    sync::mpsc,
    time::{Instant, sleep, timeout_at},
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error(transparent)]
    Network(pansou_net::Error),
    #[error(transparent)]
    Address(#[from] url::ParseError),
    #[error("upstream JSON invalid")]
    Json(#[from] serde_json::Error),
    #[error("unrecognized or incomplete response")]
    Invalid,
    #[error("upstream rejected login with code {0}")]
    LoginRejected(i32),
    #[error("upstream requires browser verification")]
    Protected,
    #[error("upstream rate limited")]
    RateLimited,
    #[error("source timed out")]
    Timeout,
    #[error("batch result budget exhausted")]
    Budget,
    #[error("publication stopped")]
    Cancelled,
}

impl PluginError {
    // Some single-origin catalogs return 403 for a private item while their other details remain public.
    pub(crate) fn stops_details(&self, stop_on_forbidden: bool) -> bool {
        match self {
            Self::Protected | Self::RateLimited | Self::Budget | Self::Cancelled => true,
            Self::Network(pansou_net::Error::Http(error)) => error.status().is_some_and(|s| {
                matches!(s.as_u16(), 401 | 428 | 429) || (stop_on_forbidden && s.as_u16() == 403)
            }),
            _ => false,
        }
    }
}

impl From<pansou_net::Error> for PluginError {
    fn from(error: pansou_net::Error) -> Self {
        match error {
            pansou_net::Error::RateLimited => Self::RateLimited,
            other => Self::Network(other),
        }
    }
}

// Shared only by sources in the same search generation, including serial dispatch.
pub struct BatchData {
    searched_at: String,
    pub tg_reachability: pansou_net::BatchReachability,
    pub(crate) quarkres_selected: bool,
}

impl Default for BatchData {
    fn default() -> Self {
        Self::for_sources(&[])
    }
}

impl BatchData {
    pub fn for_sources(sources: &[Arc<dyn AsyncPlugin>]) -> Self {
        Self {
            searched_at: super::datetime_or_now(None),
            tg_reachability: Default::default(),
            quarkres_selected: sources.iter().any(|source| source.name() == "quarkres"),
        }
    }
}

#[derive(Clone)]
pub struct SearchContext {
    pub batch_data: Arc<BatchData>,
    pub http: Arc<Http>,
    pub ext: Arc<Ext>,
    pub cancel: CancellationToken,
    pub request_deadline: Instant,
    pub batch_deadline: Instant,
    pub publish_deadline: Instant,
    pub background_deadline: Instant,
    pub remaining_bytes: Arc<AtomicUsize>,
    pub publisher: mpsc::Sender<(Arc<str>, Vec<Record>)>,
    pub source_name: Arc<str>,
    pub media_tags: Option<Arc<std::sync::Mutex<MediaTagBudget>>>,
}

impl SearchContext {
    /// For idempotent public reads only. A stalled first attempt should not
    /// consume the entire batch. Never retry a rejection or a rate limit.
    pub(crate) async fn get_with_retry<F, Fut>(
        &self,
        first_timeout: Duration,
        get: F,
    ) -> Result<pansou_net::Body, PluginError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<pansou_net::Body, pansou_net::Error>>,
    {
        let deadline = self.background_deadline;
        for attempt in 0..2 {
            let now = Instant::now();
            if now >= deadline {
                return Err(PluginError::Timeout);
            }
            let limit = if attempt == 0 {
                deadline.min(now + first_timeout)
            } else {
                deadline
            };
            let result = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err(PluginError::Cancelled),
                response = timeout_at(limit, get()) => response,
            };
            let err = match result {
                Ok(Ok(body)) if body.status == 200 => return Ok(body),
                Ok(Ok(_)) => return Err(PluginError::Invalid),
                Ok(Err(pansou_net::Error::Http(e)))
                    if e.is_connect()
                        || e.is_timeout()
                        || e.is_body()
                        || e.status()
                            .is_some_and(|s| matches!(s.as_u16(), 500 | 502 | 503 | 504)) =>
                {
                    pansou_net::Error::Http(e).into()
                }
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => PluginError::Timeout,
            };
            if attempt > 0
                || deadline.saturating_duration_since(Instant::now()) < Duration::from_secs(1)
            {
                return Err(err);
            }
            tokio::select! {
                _ = self.cancel.cancelled() => return Err(PluginError::Cancelled),
                _ = sleep(Duration::from_millis(250)) => (),
            }
        }
        Err(PluginError::Timeout)
    }

    pub(crate) fn tag_budget(&self) -> Option<std::sync::MutexGuard<'_, MediaTagBudget>> {
        if self.cancel.is_cancelled() || Instant::now() >= self.background_deadline {
            return None;
        }
        self.media_tags.as_ref()?.lock().ok()
    }

    pub fn reserve_bytes(&self, bytes: usize) -> Result<(), PluginError> {
        self.remaining_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(bytes)
            })
            .map(|_| ())
            .map_err(|_| PluginError::Budget)
    }

    pub async fn publish(&self, mut rows: Vec<Record>) -> Result<(), PluginError> {
        let slot = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(PluginError::Cancelled),
            result = self.publisher.reserve() => result.map_err(|_| PluginError::Cancelled)?,
        };
        // Stamp once per search generation, before accounting and snapshot writes.
        let mut bytes = 0;
        for row in &mut rows {
            row.fill_plugin_datetime(&self.batch_data.searched_at);
            bytes += row.payload_bytes();
        }
        self.reserve_bytes(bytes)?;
        if self.media_tags.is_some()
            && let Some(mut budget) = self.tag_budget()
        {
            for row in &mut rows {
                if Instant::now() >= self.background_deadline || !budget.available() {
                    break;
                }
                super::media_tags::record(row, &mut budget);
            }
        }
        slot.send((self.source_name.clone(), rows));
        Ok(())
    }
}

#[async_trait]
pub trait AsyncPlugin: Send + Sync {
    fn name(&self) -> &str;
    fn priority(&self) -> u8 {
        3
    }
    fn skip_service_filter(&self) -> bool {
        false
    }
    /// True only for complete, independent records that remain usable if
    /// another detail or page fails or times out.
    fn independent_details(&self) -> bool {
        false
    }
    // Native implementations bump this when their output contract changes.
    fn cache_version(&self) -> &str {
        "1"
    }
    /// Opaque generation of the permissions and upstream session pinned by this instance.
    /// Keep it fixed for the instance. Account or permission changes require a fresh
    /// generation and a replacement instance. Never derive it from credentials.
    fn cache_scope(&self) -> Option<&[u8; 16]> {
        None
    }
    /// Share the same account-scoped batch between standalone and combined searches.
    fn independent_session_batch(&self) -> bool {
        false
    }
    /// Reuse this live session's previous rows on an empty refresh, up to their original expiry.
    fn retain_on_empty_refresh(&self) -> bool {
        false
    }
    fn session_valid(&self) -> bool {
        true
    }
    fn revoke_session(&self) {}
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError>;
}

#[cfg(test)]
type Publications = mpsc::Receiver<(Arc<str>, Vec<Record>)>;

#[cfg(test)]
pub(crate) fn test_context(name: &str) -> Result<(SearchContext, Publications), PluginError> {
    let (publisher, messages) = mpsc::channel(2);
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    let ctx = SearchContext {
        // Go replay fixtures represent missing publication dates with the zero timestamp.
        batch_data: Arc::new(BatchData {
            searched_at: super::ZERO_TIME.to_owned(),
            ..BatchData::default()
        }),
        http: Arc::new(Http::new(1)?),
        ext: Arc::new(Ext::new()),
        cancel: CancellationToken::new(),
        request_deadline: deadline,
        batch_deadline: deadline,
        publish_deadline: deadline,
        background_deadline: deadline,
        remaining_bytes: Arc::new(AtomicUsize::new(1 << 20)),
        publisher,
        source_name: Arc::from(name),
        media_tags: None,
    };
    Ok((ctx, messages))
}

#[cfg(test)]
#[tokio::test]
async fn stalled_public_read_releases_its_slot_before_retry()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{Router, routing::get};
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = url::Url::parse(&format!("http://{}/", listener.local_addr()?))?;
    let app = Router::new().route("/", get(|| async { "ok" }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let (ctx, _rx) = test_context("stall")?;
    let attempts = AtomicUsize::new(0);
    let read = || async {
        if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
            let _permit = ctx.http.limits().check_permit().await?;
            std::future::pending::<()>().await;
        }
        ctx.http
            .request_html(url.clone(), &url, "test", None, None, 4096)
            .await
    };
    let body = ctx.get_with_retry(Duration::from_millis(50), read).await?;
    assert_eq!(&body.bytes[..], b"ok");
    drop(body);
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    assert_eq!(ctx.http.limits().available_attempts(), 1);
    assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
    server.abort();
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn public_read_respects_deadline_and_cancellation() -> Result<(), PluginError> {
    let (mut ctx, _rx) = test_context("deadline")?;
    let attempts = AtomicUsize::new(0);
    let read = || async {
        attempts.fetch_add(1, Ordering::Relaxed);
        std::future::pending().await
    };
    ctx.background_deadline = Instant::now() + Duration::from_millis(250);
    assert!(matches!(
        ctx.get_with_retry(Duration::from_millis(10), read).await,
        Err(PluginError::Timeout)
    ));
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    ctx.background_deadline = Instant::now() + Duration::from_secs(5);
    ctx.cancel.cancel();
    assert!(matches!(
        ctx.get_with_retry(Duration::from_secs(1), read).await,
        Err(PluginError::Cancelled)
    ));
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn cancelled_publication_keeps_remaining_bytes() -> Result<(), PluginError> {
    let (ctx, mut messages) = test_context("cancel")?;
    let before = ctx.remaining_bytes.load(Ordering::Relaxed);
    ctx.cancel.cancel();
    assert!(matches!(
        ctx.publish(vec![Record::default()]).await,
        Err(PluginError::Cancelled)
    ));
    assert_eq!(ctx.remaining_bytes.load(Ordering::Relaxed), before);
    assert!(messages.try_recv().is_err());
    Ok(())
}
