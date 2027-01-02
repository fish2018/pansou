use anyhow::{Result, ensure};
use pansou_cache::{KeyLocks, Snapshot, Store, Write};
use pansou_core::{
    Config, SearchRequest, SearchResponse, SourceStatus, cache_key_with_scopes, unique_records,
};
use pansou_net::{Http, ProxyConfig};
use pansou_plugins::{AsyncPlugin, BatchData, SearchContext, Telegram, builtin_plugins};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex, RwLock, atomic::AtomicUsize},
    time::Duration,
};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinSet,
    time::{Instant, sleep_until, timeout_at},
};
use tokio_util::{
    sync::{CancellationToken, DropGuard},
    task::TaskTracker,
};

mod check;
mod liveness;
mod magnet;
mod reachability;
mod reload;
mod timing;
mod view;
pub use check::{
    CheckRequest, CheckRequestError, CheckResponse, CheckService, StatusResponse, check_links,
};
pub use liveness::Report as LivenessReport;
pub use reachability::TgHealth;
use reachability::{Gate, PROBE_BUDGET};
pub use view::SearchView;

#[cfg(test)]
mod tests;

type Source = Arc<dyn AsyncPlugin>;

pub fn publish_budget(window: Duration) -> Duration {
    window
        .saturating_sub(Duration::from_millis(800))
        .clamp(Duration::from_millis(1800), Duration::from_secs(8))
}
fn batch_budget(
    count: usize,
    concurrency: usize,
    p90: Duration,
    override_time: Duration,
    cap: Duration,
) -> Duration {
    if !override_time.is_zero() {
        return override_time;
    }
    let waves = count.max(1).div_ceil(concurrency.max(1));
    let estimate = p90 * waves as u32 + Duration::from_secs(1);
    let capped = if cap.is_zero() {
        estimate
    } else {
        estimate.min(cap)
    };
    capped.max(Duration::from_secs(4))
}

#[derive(Clone)]
struct Progress {
    snapshot: Arc<Snapshot>,
    pending: usize,
    state: &'static str,
    // Both a live batch and a stored snapshot can report "partial".
    cache_hit: bool,
}
impl Progress {
    fn cached(snapshot: Arc<Snapshot>) -> Self {
        let state = if snapshot.missing.is_empty() {
            "cached"
        } else {
            "partial"
        };
        Self {
            snapshot,
            pending: 0,
            state,
            cache_hit: true,
        }
    }
    fn unreachable() -> Self {
        Self {
            snapshot: Arc::default(),
            pending: 0,
            state: "unreachable",
            cache_hit: false,
        }
    }

    fn status(&self) -> SourceStatus {
        SourceStatus {
            generation: self.snapshot.generation,
            revision: self.snapshot.revision,
            state: self.state,
            pending: self.pending,
        }
    }
}
struct Flight {
    tx: watch::Sender<Progress>,
    batch_deadline: Instant,
    // A forced refresh bypassed the cache, so a reader may still find a hit.
    refresh: bool,
}

enum Subscription {
    Ready(Progress),
    Running {
        rx: watch::Receiver<Progress>,
        deadline: Instant,
    },
}

impl Subscription {
    fn has_cached_records(&self) -> bool {
        matches!(self, Self::Ready(p) if p.cache_hit && !p.snapshot.records.is_empty())
    }

    async fn read(self, wait: bool) -> Progress {
        match self {
            Self::Ready(progress) => progress,
            Self::Running { mut rx, deadline } => {
                if wait && deadline > Instant::now() {
                    let _ = timeout_at(deadline, rx.wait_for(|p| p.state != "running")).await;
                }
                rx.borrow().clone()
            }
        }
    }
}

impl Flight {
    // A subscriber reads the latest progress at its own deadline. Waking every
    // subscriber for every detail only makes them go back to sleep. The final
    // send_replace wakes everyone still waiting for this generation.
    fn update_running(&self, update: impl FnOnce(&mut Progress)) {
        self.tx.send_if_modified(|progress| {
            update(progress);
            false
        });
    }
}

#[derive(Default)]
struct Outcome {
    independent_details: bool,
    yielded: usize,
    error: Option<pansou_plugins::PluginError>,
    finished: Option<(Duration, Instant)>,
}

impl Outcome {
    fn verified(&self) -> bool {
        self.succeeded()
            || (self.independent_details
                && !matches!(
                    self.error,
                    Some(
                        pansou_plugins::PluginError::Cancelled
                            | pansou_plugins::PluginError::Budget
                    )
                ))
    }
    fn succeeded(&self) -> bool {
        self.finished.is_some() && self.error.is_none()
    }
}
type FlightSlot = Arc<Mutex<Option<Arc<Flight>>>>;

#[derive(Clone, Copy)]
enum SearchCache {
    Shared,
    Session,
    // A completed empty contribution is reusable only alongside a positive hit.
    Supplement { reuse_empty: bool },
}

struct SnapshotReservation {
    _slot: OwnedSemaphorePermit,
    remaining_bytes: Arc<AtomicUsize>,
}

// Only new batches started by this request can share its snapshot space.
// Subscribing to another request's flight never grants capacity.
struct SearchAdmission {
    start: Instant,
    wait_for_completion: bool,
    reservation: Mutex<Option<Arc<SnapshotReservation>>>,
}

impl SearchAdmission {
    fn new(wait_for_completion: bool) -> Self {
        Self {
            start: Instant::now(),
            wait_for_completion,
            reservation: Mutex::new(None),
        }
    }
}

struct Batch {
    slot: FlightSlot,
    key: String,
    is_tg: bool,
    cache: SearchCache,
    sources: Vec<Source>,
    keyword: String,
    concurrency: usize,
    backfill: bool,
    context: SearchContext,
}

pub struct Service {
    pub config: Config,
    plugins: RwLock<Vec<Source>>,
    plugin_names: Vec<String>,
    reload: Mutex<()>,
    http: Arc<Http>,
    tg_gate: Arc<Gate>,
    store: Store,
    active: KeyLocks<Option<Arc<Flight>>>,
    timing: StdMutex<timing::Timing>,
    tasks: TaskTracker,
    cancel: DropGuard,
    logical: Arc<Semaphore>,
    tg_slots: Arc<Semaphore>,
    owners: Arc<Semaphore>,
    admission_waiters: Semaphore,
    liveness: StdMutex<liveness::Registry>,
    check: CheckService,
}
impl Service {
    pub fn new(mut config: Config) -> Result<Arc<Self>> {
        let plugins = builtin_plugins(&mut config)?;
        let service = Self::with_plugins(config, plugins)?;
        // The root redirect proves t.me is reachable without fetching a channel.
        let target = url::Url::parse("https://t.me/")?;
        let gate = service.tg_gate.clone();
        let http = service.http.clone();
        let cancel = service.cancel.token().clone();
        service.tasks.spawn(async move {
            gate.monitor(cancel, || http.probe_head(&target, PROBE_BUDGET))
                .await;
        });
        Ok(service)
    }
    /// Inject sources without starting an external Telegram monitor.
    pub fn with_plugins(config: Config, plugins: Vec<Source>) -> Result<Arc<Self>> {
        Self::with_plugins_and_proxy(config, plugins, ProxyConfig::from_env())
    }

    pub fn with_plugins_and_proxy(
        config: Config,
        plugins: Vec<Source>,
        proxy: ProxyConfig,
    ) -> Result<Arc<Self>> {
        pansou_core::MediaTagBudget::warm_up();
        ensure!(
            config.budget.supports_checks(),
            "insufficient memory for one link check (1 MiB each for response and parser). Check PANSOU_MEMORY_MIB, cgroup limit and TOKIO_WORKER_THREADS"
        );
        let mut names = std::collections::HashSet::new();
        for source in &plugins {
            let name = source.name();
            ensure!(
                !name.is_empty() && names.insert(name.to_ascii_lowercase()),
                "empty or duplicate plugin name: {name}"
            );
        }
        let http = Arc::new(Http::with_proxy(config.outbound, &config.budget, proxy)?);
        let (store, disk) = Store::open_with_checks(&config)?;
        let mut check = CheckService::with_limits(
            http.limits().clone(),
            &config.budget,
            http.proxy_config().clone(),
        );
        check.disk = disk;
        let scope = check
            .disk
            .as_ref()
            .map(|disk| disk.key("adaptive-v1", "", &hex::encode(http.proxy_scope()), ""));
        let timing = StdMutex::new(timing::Timing::new(&config, &plugins, scope));
        Ok(Arc::new(Self {
            tg_slots: Arc::new(Semaphore::new(http.limits().per_host())),
            http,
            tg_gate: Arc::default(),
            store,
            logical: Arc::new(Semaphore::new(config.concurrency.max(1))),
            owners: Arc::new(Semaphore::new(config.budget.max_batches)),
            admission_waiters: Semaphore::new(config.search_admission_max_waiters),
            liveness: StdMutex::new(liveness::Registry::default()),
            check,
            config,
            plugin_names: plugins.iter().map(|p| p.name().to_owned()).collect(),
            plugins: RwLock::new(plugins),
            reload: Mutex::new(()),
            active: KeyLocks::default(),
            timing,
            tasks: TaskTracker::new(),
            cancel: CancellationToken::new().drop_guard(),
        }))
    }
    pub fn resources(&self) -> serde_json::Value {
        let limits = self.http.limits();
        let (response, parser) = limits.reserved_bytes();
        let (check_weight, clients) = self.check.usage();
        serde_json::json!({
            "budget":self.config.budget,
            "cache": self.store.usage(),
            "check_cache_weight":check_weight,
            "check_disk":self.check.disk.as_ref().map(|disk| disk.usage()),
            "proxy_clients":clients,
            "plugin_adaptive":self.timing.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner).adaptive.report(),
            "response_reserved_bytes":response,
            "parser_reserved_bytes":parser,
            "source_concurrency":self.config.concurrency,
            "outbound_limit":self.config.outbound,
            "outbound_per_host":limits.per_host(),
            "admission_wait_ms":self.config.search_admission_wait.as_millis(),
            "outbound_attempts":limits.started_attempts(),
            "outbound_active":self.config.outbound.max(1)-limits.available_attempts(),
            "active_batches":self.config.budget.max_batches-self.owners.available_permits(),
            "admission_max_waiters":self.config.search_admission_max_waiters,
            "admission_waiters":self.config.search_admission_max_waiters-self.admission_waiters.available_permits(),
        })
    }
    pub fn plugin_names(&self) -> Vec<&str> {
        self.plugin_names.iter().map(String::as_str).collect()
    }
    pub fn http(&self) -> &Arc<Http> {
        &self.http
    }
    pub async fn check_links(
        &self,
        request: CheckRequest,
    ) -> std::result::Result<CheckResponse, CheckRequestError> {
        self.check.check_links(request).await
    }
    pub async fn check_status(
        &self,
        request: CheckRequest,
    ) -> std::result::Result<StatusResponse, CheckRequestError> {
        self.check.check_status(request).await
    }
    pub fn magnet_mode(&self) -> Option<&'static str> {
        self.check
            .magnets
            .as_ref()
            .map(|_| magnet::Mode::Public.name())
    }
    pub async fn check_links_for(
        &self,
        request: CheckRequest,
        user: Option<&str>,
    ) -> std::result::Result<CheckResponse, CheckRequestError> {
        self.check.check_links_for(request, user).await
    }
    pub async fn check_status_for(
        &self,
        request: CheckRequest,
        user: Option<&str>,
    ) -> std::result::Result<StatusResponse, CheckRequestError> {
        self.check.check_status_for(request, user).await
    }
    pub fn tg_health(&self) -> TgHealth {
        self.tg_gate.health()
    }
    pub fn liveness(&self) -> LivenessReport {
        self.liveness
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot()
    }
    pub async fn search(self: &Arc<Self>, req: SearchRequest) -> Result<SearchResponse> {
        let view = self.prepare_search(req).await?;
        Ok(self.render_search(view).await)
    }
    pub async fn prepare_search(self: &Arc<Self>, req: SearchRequest) -> Result<SearchView> {
        self.prepare_search_with_session(req, None).await
    }

    /// The HTTP caller supplies the session already selected by its access policy.
    pub async fn prepare_search_with_session(
        self: &Arc<Self>,
        req: SearchRequest,
        session: Option<Source>,
    ) -> Result<SearchView> {
        self.prepare_search_with_sessions(req, session.as_slice())
            .await
    }

    pub async fn prepare_search_with_sessions(
        self: &Arc<Self>,
        req: SearchRequest,
        sessions: &[Source],
    ) -> Result<SearchView> {
        self.prepare_search_bounded(req, sessions, false).await
    }

    /// A management test waits for the selected plugin's bounded batch.
    pub async fn test_plugin_session(
        self: &Arc<Self>,
        req: SearchRequest,
        session: Source,
    ) -> Result<SearchView> {
        ensure!(
            req.src == "plugin",
            "management test requires plugin search"
        );
        self.prepare_search_bounded(req, &[session], true).await
    }

    async fn prepare_search_bounded(
        self: &Arc<Self>,
        req: SearchRequest,
        sessions: &[Source],
        wait_for_completion: bool,
    ) -> Result<SearchView> {
        let admission = SearchAdmission::new(wait_for_completion);
        let channels: &[String] = if req.src == "plugin" {
            &[]
        } else if req.channels.is_empty() {
            &self.config.channels
        } else {
            &req.channels
        };
        ensure!(channels.len() <= 512, "too many channels");
        let plugins: Vec<Source> = if req.src == "tg" {
            Vec::new()
        } else {
            let registry = self
                .plugins
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (i, source) in sessions.iter().enumerate() {
                ensure!(
                    source.cache_scope().is_some()
                        && !source.name().is_empty()
                        && registry
                            .iter()
                            .chain(&sessions[..i])
                            .all(|p| !p.name().eq_ignore_ascii_case(source.name())),
                    "invalid request session source"
                );
            }
            // Pin the rules and upstream session for both the key and the batch.
            registry
                .iter()
                .chain(sessions)
                .filter(|p| {
                    req.plugins.iter().all(String::is_empty)
                        || req.plugins.iter().any(|s| s.eq_ignore_ascii_case(p.name()))
                })
                .cloned()
                .collect()
        };
        // Only caller-supplied sessions are private. Keep them out of the shared
        // plugin key and snapshot, even when a registered source also has a scope.
        let is_session = |p: &Source| sessions.iter().any(|session| Arc::ptr_eq(p, session));
        let mut independent = Vec::new();
        let mut batch_plugins = plugins.as_slice();
        let combined;
        if plugins.len() > 1 && !sessions.is_empty() {
            let has_public = plugins.iter().any(|p| !is_session(p));
            // Account-only searches still report their main batch as "plugin".
            (independent, combined) = plugins.iter().cloned().partition::<Vec<_>, _>(|p| {
                is_session(p) && (has_public || p.independent_session_batch())
            });
            batch_plugins = &combined;
        }
        let plugin_cache = if batch_plugins.iter().any(is_session) {
            SearchCache::Session
        } else {
            SearchCache::Shared
        };
        let (tg, plugin_progress) = tokio::try_join!(
            self.subscribe(
                "tg",
                channels.iter().map(|name| (name.as_str(), "1", None)),
                &req,
                &admission,
                SearchCache::Shared,
                || {
                    let mut names = channels.to_vec();
                    names.sort_unstable();
                    names.dedup();
                    names
                        .into_iter()
                        .map(|channel| {
                            Arc::new(Telegram {
                                channel,
                                max_bytes: self.config.tg_bytes,
                            }) as Source
                        })
                        .collect()
                }
            ),
            self.subscribe(
                "plugin",
                batch_plugins.iter().map(|plugin| {
                    (plugin.name(), plugin.cache_version(), plugin.cache_scope())
                }),
                &req,
                &admission,
                plugin_cache,
                || batch_plugins.to_vec()
            )
        )?;
        let reuse_empty = tg
            .iter()
            .chain(&plugin_progress)
            .any(Subscription::has_cached_records);
        let wait = req.refresh || !self.config.plugin_backfill || !reuse_empty;
        let mut subscriptions = Vec::with_capacity(independent.len());
        for plugin in &independent {
            let key = (plugin.name(), plugin.cache_version(), plugin.cache_scope());
            if let Some(subscription) = self
                .subscribe(
                    "plugin",
                    std::iter::once(key),
                    &req,
                    &admission,
                    SearchCache::Supplement { reuse_empty },
                    || vec![plugin.clone()],
                )
                .await?
            {
                subscriptions.push((plugin.name().to_owned(), subscription));
            }
        }
        // Only the running batches should retain the permits while we wait.
        drop(admission);
        let supplements = futures_util::future::join_all(
            subscriptions
                .into_iter()
                .map(|(name, subscription)| async move { (name, subscription.read(wait).await) }),
        );
        let (supplements, tg, plugin_progress) = tokio::join!(
            supplements,
            Self::read_subscription(tg, true),
            Self::read_subscription(plugin_progress, true),
        );
        let mut active = tg
            .iter()
            .chain(&plugin_progress)
            .chain(supplements.iter().map(|(_, progress)| progress))
            .peekable();
        ensure!(
            active.peek().is_none() || !active.all(|p| p.state == "overloaded"),
            "search capacity exhausted"
        );
        Ok(SearchView {
            req,
            plugins,
            tg,
            plugin_progress,
            supplements,
        })
    }

    async fn read_subscription(subscription: Option<Subscription>, wait: bool) -> Option<Progress> {
        Some(subscription?.read(wait).await)
    }

    async fn subscribe<'a>(
        self: &Arc<Self>,
        kind: &str,
        names: impl ExactSizeIterator<Item = (&'a str, &'a str, Option<&'a [u8; 16]>)>,
        req: &SearchRequest,
        admission: &SearchAdmission,
        cache: SearchCache,
        make_sources: impl FnOnce() -> Vec<Source>,
    ) -> Result<Option<Subscription>> {
        if names.len() == 0 {
            return Ok(None);
        }
        let start = admission.start;
        let blocked = || kind == "tg" && self.tg_gate.closed();
        let ready_progress = |progress| Ok(Some(Subscription::Ready(progress)));
        if (req.refresh || self.config.cache.is_none()) && blocked() {
            return ready_progress(Progress::unreachable());
        }
        let key = cache_key_with_scopes(kind, &req.kw, names, &req.ext)?;
        let request_deadline = start + self.config.window;
        let config = &self.config;
        let backfill = if kind == "tg" {
            config.tg_backfill
        } else {
            config.plugin_backfill
        };
        // Older complete entries may contain an empty plugin batch.
        let usable = |s: &Arc<Snapshot>| {
            kind == "tg"
                || matches!(cache, SearchCache::Supplement { reuse_empty: true })
                || s.records.iter().any(|r| !r.links.is_empty())
        };
        // Hot readers need neither the flight registry nor its per-key lock.
        if !req.refresh
            && config.cache.is_some()
            && let Some(hit) = self.store.get_l1(&key).await.filter(usable)
        {
            ensure!(!self.cancel.token().is_cancelled(), "service stopping");
            return ready_progress(Progress::cached(hit));
        }
        let slot = self.active.get(&key);
        let mut active = slot.lock().await;
        ensure!(!self.cancel.token().is_cancelled(), "service stopping");
        let shared = active.as_ref().filter(|_| !req.refresh && !blocked());
        // A finished batch is stable until expiry or explicit refresh, even if some
        // sources failed. Only a running cold batch can still publish more rows.
        if !req.refresh && shared.is_none_or(|flight| flight.refresh) {
            let hit = if matches!(cache, SearchCache::Shared) {
                self.store.get(&key).await?
            } else {
                self.store.get_l1(&key).await
            };
            if let Some(hit) = hit.filter(usable) {
                return ready_progress(Progress::cached(hit));
            }
        }
        let response_deadline = |batch_deadline: Instant| {
            if admission.wait_for_completion {
                start + config.plugin_timeout
            } else {
                batch_deadline.min(request_deadline)
            }
        };
        let (rx, deadline) = if let Some(flight) = shared {
            (
                flight.tx.subscribe(),
                response_deadline(flight.batch_deadline),
            )
        } else {
            if blocked() {
                return ready_progress(Progress::unreachable());
            }
            // Hold the empty key slot while waiting so ordinary requests for
            // the same key share one admission attempt.
            // A supplementary account lookup must not queue a cached response
            // behind cold searches when all batch slots are occupied.
            let may_wait = active.is_none()
                && !req.refresh
                && !matches!(cache, SearchCache::Supplement { reuse_empty: true });
            let permit = self.admit(admission, may_wait).await;
            ensure!(!self.cancel.token().is_cancelled(), "service stopping");
            let Some(permit) = permit else {
                return ready_progress(Progress {
                    state: "overloaded",
                    ..Progress::unreachable()
                });
            };
            if blocked() {
                return ready_progress(Progress::unreachable());
            }
            let mut sources = make_sources();
            let (concurrency, batch, background) = if kind == "tg" {
                let concurrency = config
                    .concurrency
                    .max(1)
                    .min(self.http.limits().per_host())
                    .min(sources.len().max(1));
                let batch = if config.tg_batch.is_zero() {
                    config.tg_timeout
                } else {
                    config.tg_batch
                };
                (concurrency, batch, config.tg_timeout.max(batch))
            } else {
                let timing = self
                    .timing
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let concurrency = timing.adaptive.limit().min(sources.len().max(1));
                let p90 = timing.plan(&mut sources, config.plugin_sjf);
                (
                    concurrency,
                    batch_budget(
                        sources.len(),
                        concurrency,
                        p90,
                        config.plugin_batch,
                        config.plugin_timeout,
                    ),
                    config.plugin_timeout,
                )
            };
            let batch_deadline = start + batch;
            let snapshot = Arc::new(Snapshot {
                generation: self.store.next_generation(),
                ..Default::default()
            });
            let (tx, rx) = watch::channel(Progress {
                snapshot,
                pending: sources.len(),
                state: "running",
                cache_hit: false,
            });
            let flight = Arc::new(Flight {
                tx,
                batch_deadline,
                refresh: req.refresh,
            });
            *active = Some(flight.clone());
            let (publisher, messages) = mpsc::channel(16);
            let mut ext = req.ext.clone();
            if kind == "plugin" && req.refresh {
                ext.insert("refresh".into(), true.into());
            }
            let context = SearchContext {
                batch_data: Arc::new(BatchData::for_sources(&sources)),
                http: self.http.clone(),
                ext: Arc::new(ext),
                cancel: self.cancel.token().child_token(),
                request_deadline,
                batch_deadline,
                publish_deadline: (start + publish_budget(config.window))
                    .min(batch_deadline)
                    .min(request_deadline),
                background_deadline: start + background,
                remaining_bytes: permit.remaining_bytes.clone(),
                publisher,
                source_name: Arc::from(""),
                media_tags: None,
            };
            let batch = Batch {
                slot: slot.clone(),
                key,
                is_tg: kind == "tg",
                cache,
                sources,
                keyword: req.kw.trim().to_owned(),
                concurrency,
                backfill,
                context,
            };
            let service = self.clone();
            self.tasks.spawn(async move {
                let _permit = permit;
                service.run(batch, flight, messages).await;
            });
            (rx, response_deadline(batch_deadline))
        };
        Ok(Some(Subscription::Running { rx, deadline }))
    }

    async fn admit(
        &self,
        admission: &SearchAdmission,
        may_wait: bool,
    ) -> Option<Arc<SnapshotReservation>> {
        // Serialize only the admission step within a request. Prefer separate
        // budgets, but let a sibling use the same byte limit on a full pool.
        let mut reserved = admission.reservation.lock().await;
        let start = admission.start;
        let wait = self.config.search_admission_wait;
        if !wait.is_zero() && start.elapsed() >= self.config.window {
            return None;
        }
        let permit = if let Ok(permit) = self.owners.clone().try_acquire_owned() {
            permit
        } else {
            // Time spent behind another caller holding the same key counts too.
            let deadline = start + wait.min(self.config.window);
            if reserved.is_some() || !may_wait || deadline <= Instant::now() {
                return reserved.clone();
            }
            let _slot = self.admission_waiters.try_acquire().ok()?;
            tokio::select! {
                biased;
                _ = self.cancel.token().cancelled() => return None,
                _ = sleep_until(deadline) => return None,
                permit = self.owners.clone().acquire_owned() => permit.ok()?,
            }
        };
        let grant = Arc::new(SnapshotReservation {
            _slot: permit,
            remaining_bytes: Arc::new(AtomicUsize::new(self.config.budget.batch_bytes)),
        });
        *reserved = Some(grant.clone());
        Some(grant)
    }

    fn observe_batch(
        &self,
        batch: &Batch,
        state: &str,
        outcomes: &HashMap<Arc<str>, Outcome>,
        started: &std::collections::HashSet<&str>,
        waiting: usize,
    ) -> Vec<String> {
        let mut missing = Vec::new();
        {
            let mut registry = self
                .liveness
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut timing = self
                .timing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let measure = !batch.is_tg && matches!(state, "succeeded" | "timed_out");
            let mut samples = timing.adaptive.samples_for(batch.sources.len());
            for source in &batch.sources {
                let name = source.name();
                let outcome = outcomes.get(name);
                if let Some(outcome) = outcome
                    && outcome.finished.is_some()
                {
                    let error = outcome.error.as_ref().map(ToString::to_string);
                    registry.record(name, batch.is_tg, outcome.yielded, error.as_deref());
                } else if state == "timed_out" && started.contains(name) {
                    registry.record(name, batch.is_tg, 0, Some("source timed out"));
                }
                if !outcome.is_some_and(Outcome::succeeded) {
                    missing.push(name.to_owned());
                }
                if measure {
                    let elapsed = outcome
                        .filter(|o| o.succeeded())
                        .and_then(|o| o.finished)
                        .map(|(elapsed, _)| elapsed);
                    let missed = outcome
                        .and_then(|o| o.finished)
                        .is_none_or(|(_, end)| end > batch.context.batch_deadline);
                    timing.observe(name, elapsed, missed);
                    if let Some(samples) = &mut samples
                        && let Some(elapsed) = elapsed.filter(|d| !d.is_zero())
                    {
                        samples.push(elapsed);
                    }
                }
            }
            if measure {
                timing.adaptive.observe(
                    samples,
                    batch.sources.len(),
                    waiting,
                    state == "timed_out",
                    waiting > 0 && started.len() < batch.concurrency,
                );
            }
        }
        missing
    }

    // A refresh may reuse only rows from the same scoped snapshot. Its original
    // expiry still applies, even if other sources returned fresh records.
    async fn restore_session_rows(
        &self,
        batch: &Batch,
        progress: &mut Progress,
        outcomes: &HashMap<Arc<str>, Outcome>,
        missing: &mut Vec<String>,
    ) -> Option<u64> {
        if matches!(batch.cache, SearchCache::Shared)
            || !matches!(
                progress.state,
                "failed" | "timed_out" | "partial" | "succeeded"
            )
        {
            return None;
        }
        let candidates: Vec<_> = batch
            .sources
            .iter()
            .filter(|plugin| {
                plugin.retain_on_empty_refresh()
                    && plugin.cache_scope().is_some()
                    && !outcomes.get(plugin.name()).is_some_and(|o| o.yielded > 0)
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let previous = self.store.get_l1(&batch.key).await?;
        let mut restored = false;
        for plugin in candidates.into_iter().filter(|p| p.session_valid()) {
            let name = plugin.name();
            let rows = previous.records.iter().filter(|row| {
                row.channel.is_empty()
                    && row
                        .unique_id
                        .split_once('-')
                        .is_some_and(|(id, _)| id == name)
            });
            let bytes = rows.clone().map(|row| row.payload_bytes()).sum::<usize>();
            if bytes == 0 || batch.context.reserve_bytes(bytes).is_err() {
                continue;
            }
            Arc::make_mut(&mut progress.snapshot)
                .records
                .extend(rows.cloned());
            if !missing.iter().any(|id| id == name) {
                missing.push(name.to_owned());
            }
            restored = true;
        }
        if !restored {
            return None;
        }
        Arc::make_mut(&mut progress.snapshot).revision += 1;
        progress.state = if batch.sources.len() == 1 {
            "cached"
        } else {
            "partial"
        };
        Some(previous.expires_at)
    }

    async fn acquire_source(
        &self,
        is_tg: bool,
    ) -> Result<(OwnedSemaphorePermit, Option<OwnedSemaphorePermit>)> {
        // All TG batches target t.me. Queue here before taking a permit
        // shared with plugins talking to other hosts.
        let tg = if is_tg {
            Some(self.tg_slots.clone().acquire_owned().await?)
        } else {
            None
        };
        Ok((self.logical.clone().acquire_owned().await?, tg))
    }

    async fn run(
        &self,
        batch: Batch,
        flight: Arc<Flight>,
        mut messages: mpsc::Receiver<(Arc<str>, Vec<pansou_core::Record>)>,
    ) {
        let ctx = &batch.context;
        let keyword: Arc<str> = batch.keyword.as_str().into();
        let mut waiting = batch.sources.iter();
        let mut tasks = JoinSet::new();
        let mut running = HashMap::new();
        let mut outcomes = HashMap::<Arc<str>, Outcome>::new();
        let mut permit = Box::pin(self.acquire_source(batch.is_tg));
        // Track a range per publication. Failed pages must be excluded before
        // deduplication so a richer, unverified row cannot displace a valid one.
        let mut publications = Vec::new();
        let mut state = loop {
            // The last task may finish before the receiver consumes its publication.
            if waiting.len() == 0 && tasks.is_empty() && messages.is_empty() {
                break "succeeded";
            }
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => break "cancelled",
                _ = flight.tx.closed(), if !batch.backfill => break "cancelled",
                _ = sleep_until(ctx.background_deadline) => break "timed_out",
                Some((name, rows)) = messages.recv() => {
                    let count = if batch.is_tg {
                        rows.len()
                    } else {
                        rows.iter().map(|row| row.links.len()).sum()
                    };
                    outcomes.entry(name.clone()).or_default().yielded += count;
                    flight.update_running(|progress| {
                        let snapshot = Arc::make_mut(&mut progress.snapshot);
                        let start = snapshot.records.len();
                        snapshot.records.extend(rows);
                        if self.config.cache.is_some() && snapshot.records.len() > start {
                            publications.push((name, start..snapshot.records.len()));
                        }
                        snapshot.revision += 1;
                    });
                }
                Some(done) = tasks.join_next(), if !tasks.is_empty() => {
                    let (id, error, elapsed, end) = match done {
                        Ok(done) => done,
                        Err(error) => {
                            tracing::warn!(%error, "source task failed");
                            (error.id(), Some(pansou_plugins::PluginError::Cancelled), Duration::ZERO, Instant::now())
                        }
                    };
                    let Some(name) = running.remove(&id) else {continue};
                    if matches!(error, Some(pansou_plugins::PluginError::Protected)) {
                        tracing::warn!(source = %name, "upstream requires browser verification");
                    }
                    let outcome = outcomes.entry(name).or_default();
                    outcome.finished = Some((elapsed,end));
                    outcome.error = error;
                    if matches!(outcome.error, Some(pansou_plugins::PluginError::Budget)) {
                        break "budget_exhausted";
                    }
                    flight.update_running(|p| p.pending = waiting.len() + tasks.len());
                }
                // Keep one FIFO waiter per batch. Retain its queue position when
                // a publication arrives while another owner holds the permit.
                Ok(grant) = &mut permit, if waiting.len() > 0 && tasks.len() < batch.concurrency => {
                    permit.set(self.acquire_source(batch.is_tg));
                    let Some(source) = waiting.next().cloned() else { continue };
                    let mut context = ctx.clone();
                    let name: Arc<str> = source.name().into();
                    context.source_name = name.clone();
                    context.media_tags = Some(Arc::default());
                    outcomes.entry(name.clone()).or_default().independent_details = source.independent_details();
                    let keyword = keyword.clone();
                    let channel_timeout = batch.is_tg.then_some(self.config.tg_timeout);
                    let task = tasks.spawn(async move {
                        let _permit = grant;
                        let start = Instant::now();
                        let request = source.search(&context, &keyword);
                        let error = match channel_timeout {
                            Some(limit) => tokio::time::timeout(limit, request)
                                .await
                                .unwrap_or(Err(pansou_plugins::PluginError::Timeout))
                                .err(),
                            None => request.await.err(),
                        };
                        (tokio::task::id(), error, start.elapsed(), Instant::now())
                    });
                    running.insert(task.id(), name);
                }
            }
        };
        drop(permit);
        ctx.cancel.cancel();
        tasks.shutdown().await;
        if batch.is_tg
            && matches!(state, "succeeded" | "timed_out")
            && let Some((at, outcome)) = ctx.batch_data.tg_reachability.observation()
        {
            self.tg_gate.observe_search(at, outcome);
        }
        let started = running.values().map(AsRef::as_ref).collect();
        let mut missing = self.observe_batch(&batch, state, &outcomes, &started, waiting.len());
        let mut progress = flight.tx.borrow().clone();
        let usable = outcomes.values().any(|o| o.verified() && o.yielded > 0);
        if !missing.is_empty() && matches!(state, "succeeded" | "timed_out") {
            if usable {
                state = "partial";
            } else if state == "succeeded" {
                state = "failed";
            }
        }
        progress.pending = 0;
        progress.state = state;
        let cacheable = matches!(state, "succeeded" | "partial") && (usable || batch.is_tg);
        let mut active = batch.slot.lock().await;
        if active
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &flight))
        {
            // Remember completion even if the supplemental source timed out or
            // returned nothing. Preserve a usable snapshot across a failed refresh.
            let remember_empty = !usable
                && matches!(batch.cache, SearchCache::Supplement { .. })
                && matches!(state, "succeeded" | "failed" | "timed_out")
                && self.store.get_l1(&batch.key).await.is_none();
            let fresh_len = progress.snapshot.records.len();
            let mut expires_at = Store::expiry(self.config.ttl);
            if flight.refresh
                && self.config.cache.is_some()
                && let Some(expiry) = self
                    .restore_session_rows(&batch, &mut progress, &outcomes, &mut missing)
                    .await
            {
                expires_at = expires_at.min(expiry);
            }
            if self.config.cache.is_some() && (cacheable || remember_empty) {
                let mut snapshot = Snapshot {
                    generation: progress.snapshot.generation,
                    revision: progress.snapshot.revision + 1,
                    expires_at,
                    missing,
                    records: Vec::new(),
                };
                let records = &progress.snapshot.records;
                let winners = if snapshot.missing.is_empty() {
                    unique_records(records.iter())
                } else {
                    let verified = publications
                        .into_iter()
                        .filter(|(name, _)| outcomes.get(name).is_some_and(Outcome::verified))
                        .flat_map(|(_, range)| &records[range]);
                    // Restored rows were verified when the previous snapshot was saved.
                    unique_records(verified.chain(&records[fresh_len..]))
                };
                snapshot.records = winners.into_iter().cloned().collect();
                let cached = Arc::new(snapshot);
                progress.snapshot = cached.clone();
                if !matches!(batch.cache, SearchCache::Shared) {
                    self.store.put_l1(batch.key, cached).await;
                } else {
                    match self.store.put(batch.key, cached).await {
                        Ok(Write::Queued(ack)) => {
                            self.tasks.spawn(async move {
                                let status = ack.await;
                                tracing::debug!(?status, "L2 write");
                            });
                        }
                        Ok(Write::L1Only) => tracing::warn!("cache queue full"),
                        Err(error) => tracing::warn!(%error,"cache write failed"),
                        _ => (),
                    }
                }
            }
            *active = None;
        }
        flight.tx.send_replace(progress);
    }

    pub async fn shutdown(self: Arc<Self>) -> Result<()> {
        self.cancel.token().cancel();
        self.tasks.close();
        self.tasks.wait().await;
        let service =
            Arc::into_inner(self).ok_or_else(|| anyhow::anyhow!("service still in use"))?;
        service
            .timing
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .adaptive
            .checkpoint()
            .await;
        let (search, checks) = tokio::join!(service.store.shutdown(), async {
            match service.check.disk {
                Some(disk) => disk.shutdown().await,
                None => Ok(()),
            }
        });
        search.and(checks)
    }
}
