use super::movie_feed::Movie;
use async_trait::async_trait;
use pansou_core::{Ext, MediaTagBudget, Record};
use pansou_net::Http;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::{sync::mpsc, time::Instant};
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
    pub(super) movie_feed: tokio::sync::OnceCell<Result<Vec<Movie>, PluginError>>,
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
            movie_feed: Default::default(),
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
    pub(crate) fn tag_budget(&self) -> Option<std::sync::MutexGuard<'_, MediaTagBudget>> {
        if self.cancel.is_cancelled() || Instant::now() >= self.background_deadline {
            return None;
        }
        self.media_tags.as_ref()?.lock().ok()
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
        self.remaining_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(bytes)
            })
            .map_err(|_| PluginError::Budget)?;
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
