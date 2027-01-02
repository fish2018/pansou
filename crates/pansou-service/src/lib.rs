use anyhow::{Result, ensure};
use futures_util::{
    StreamExt,
    future::join_all,
    stream::{self, FuturesUnordered},
};
use pansou_cache::{KeyLocks, Snapshot, Store, Write};
use pansou_core::{
    Config, PluginKeys, SearchRequest, SearchResponse, SourceStatus, tg_cache_key, unique_records,
};
use pansou_net::{Http, ProxyConfig};
use pansou_plugins::{AsyncPlugin, SearchContext, Telegram, builtin_plugins};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex, RwLock, atomic::AtomicUsize},
    time::Duration,
};
use tokio::{
    sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinSet,
    time::{Instant, sleep_until, timeout_at},
};
use tokio_util::{
    sync::{CancellationToken, DropGuard},
    task::TaskTracker,
};

mod check;
mod combinations;
mod liveness;
mod magnet;
mod reachability;
mod reload;
mod timing;
mod view;
pub use check::{
    CheckRequest, CheckRequestError, CheckResponse, CheckService, StatusResponse, check_links,
};
use combinations::CombinationCache;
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
        }
    }
    fn unreachable() -> Self {
        Self {
            snapshot: Arc::default(),
            pending: 0,
            state: "unreachable",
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

    // A combined read can span many individually full batches. Apply the same
    // payload limit as a cold plugin batch, keeping each source intact.
    fn within_budget(mut self, remaining: &mut usize) -> Self {
        let bytes = self
            .snapshot
            .records
            .iter()
            .map(pansou_core::Record::payload_bytes)
            .sum();
        if let Some(left) = remaining.checked_sub(bytes) {
            *remaining = left;
        } else {
            self.snapshot = Arc::new(Snapshot {
                generation: self.snapshot.generation,
                revision: self.snapshot.revision,
                ..Default::default()
            });
            self.pending = 0;
            self.state = "budget_exhausted";
        }
        self
    }
}
struct Flight {
    tx: watch::Sender<Progress>,
    batch_deadline: Instant,
    session: Option<[u8; 16]>,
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
    fn overloaded() -> Self {
        Self::Ready(Progress {
            state: "overloaded",
            ..Progress::unreachable()
        })
    }

    fn has_cached_records(&self) -> bool {
        matches!(self, Self::Ready(p) if !p.snapshot.records.is_empty())
    }

    async fn wait(&mut self) {
        if let Self::Running { rx, deadline } = self
            && *deadline > Instant::now()
        {
            let _ = timeout_at(*deadline, rx.wait_for(|p| p.state != "running")).await;
        }
    }

    fn progress(self) -> Progress {
        match self {
            Self::Ready(progress) => progress,
            Self::Running { rx, .. } => rx.borrow().clone(),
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
    output: usize,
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

    fn usable(&self) -> bool {
        self.yielded > 0 && self.verified()
    }
}
type FlightSlot = Arc<Mutex<Option<Arc<Flight>>>>;

// Keep a cold slot locked until the batch has a permit and a running owner.
// Dropping a cancelled request releases all its reservations.
struct Vacant {
    key: String,
    active: OwnedMutexGuard<Option<Arc<Flight>>>,
    empty: Option<Arc<Snapshot>>,
}

enum Lookup {
    Subscribed(Subscription),
    Vacant(Vacant),
}

enum PluginGroup<'a> {
    Main { remaining: &'a mut usize },
    Supplement { reuse_empty: bool },
}

impl PluginGroup<'_> {
    fn ready(&mut self, progress: Progress) -> Subscription {
        Subscription::Ready(match self {
            Self::Main { remaining } => progress.within_budget(remaining),
            Self::Supplement { .. } => progress,
        })
    }
}

enum BatchSources<'a> {
    Telegram(Vec<Source>),
    Plugins {
        selected: &'a [Source],
        remember_empty: bool,
    },
}

struct Output {
    key: String,
    slot: FlightSlot,
    flight: Arc<Flight>,
    // Telegram channels share one output. Each plugin owns its own output.
    plugin: Option<Source>,
}

struct Completion {
    progress: Progress,
    cacheable: bool,
    restore_on_empty: bool,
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

    fn deadline(&self, config: &Config, batch_deadline: Instant) -> Instant {
        if self.wait_for_completion {
            self.start + config.plugin_timeout
        } else {
            batch_deadline.min(self.start + config.window)
        }
    }
}

struct Batch {
    outputs: Vec<Output>,
    is_tg: bool,
    remember_empty: bool,
    sources: Vec<Source>,
    keyword: String,
    concurrency: usize,
    backfill: bool,
    context: SearchContext,
}

type Publication = (Arc<str>, std::ops::Range<usize>);

impl Batch {
    async fn unsubscribed(&self) {
        while let Some(output) = self
            .outputs
            .iter()
            .find(|output| output.flight.tx.receiver_count() > 0)
        {
            output.flight.tx.closed().await;
        }
    }

    fn publish(
        &self,
        (name, rows): (Arc<str>, Vec<pansou_core::Record>),
        outcomes: &mut HashMap<Arc<str>, Outcome>,
        publications: &mut Vec<Publication>,
    ) {
        let Some(outcome) = outcomes.get_mut(&name) else {
            return;
        };
        outcome.yielded += if self.is_tg {
            rows.len()
        } else {
            rows.iter().map(|row| row.links.len()).sum()
        };
        let output = &self.outputs[outcome.output];
        output.flight.update_running(|progress| {
            let snapshot = Arc::make_mut(&mut progress.snapshot);
            let start = snapshot.records.len();
            snapshot.records.extend(rows);
            if self.is_tg && snapshot.records.len() > start {
                publications.push((name, start..snapshot.records.len()));
            }
            snapshot.revision += 1;
        });
    }
}

pub struct Service {
    pub config: Config,
    plugins: RwLock<Vec<Source>>,
    plugin_names: Vec<String>,
    reload: Mutex<()>,
    http: Arc<Http>,
    tg_gate: Arc<Gate>,
    store: Store,
    combinations: Option<CombinationCache>,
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
        let mut storage = config.clone();
        let combinations = CombinationCache::allocate(&mut storage, &plugins);
        let (store, disk) = Store::open_with_checks(&storage)?;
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
            combinations,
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
            "plugin_combinations": self.combinations.as_ref().map(CombinationCache::usage),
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
        mut req: SearchRequest,
        sessions: &[Source],
        wait_for_completion: bool,
    ) -> Result<SearchView> {
        ensure!(!self.cancel.token().is_cancelled(), "service stopping");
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
            pansou_core::normalize_plugin_aliases(&mut req.plugins);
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
            // Hold the selected instances through lookup, dispatch and rendering.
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
        // Preserve the HTTP progress groups even when every plugin is cached separately.
        let is_session = |p: &Source| sessions.iter().any(|s| Arc::ptr_eq(p, s));
        let mut independent = Vec::new();
        let mut main = plugins.as_slice();
        let combined;
        if plugins.len() > 1 && !sessions.is_empty() {
            let has_public = plugins.iter().any(|p| !is_session(p));
            (independent, combined) = plugins.iter().cloned().partition::<Vec<_>, _>(|p| {
                is_session(p) && (has_public || p.independent_session_batch())
            });
            main = &combined;
        }
        let keys = PluginKeys::new(&req.kw, &req.ext);
        let main_keys: Vec<_> = main.iter().map(|p| keys.digest(p.name())).collect();
        let combinations = self.combinations.as_ref().filter(|_| {
            main.len() >= 2 && main.iter().all(|plugin| plugin.cache_scope().is_none())
        });
        let mut combination = None;
        let mut remaining = self.config.budget.batch_bytes;
        let (mut tg, mut subscriptions) = tokio::try_join!(
            self.subscribe_tg(channels, &req, &admission, || {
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
            }),
            async {
                if !req.refresh
                    && let Some((subscriptions, hit)) = combinations.and_then(|c| c.get(&main_keys))
                {
                    combination = Some(hit);
                    return Ok(subscriptions);
                }
                self.subscribe_plugins(
                    main,
                    &main_keys,
                    &req,
                    &admission,
                    PluginGroup::Main {
                        remaining: &mut remaining,
                    },
                )
                .await
            }
        )?;
        let reuse_empty = tg
            .iter()
            .chain(&subscriptions)
            .any(Subscription::has_cached_records);
        let wait_for_extra = req.refresh || !self.config.plugin_backfill || !reuse_empty;
        let mut extra = Vec::with_capacity(independent.len());
        for plugin in &independent {
            let subscription = self
                .subscribe_plugins(
                    std::slice::from_ref(plugin),
                    &[keys.digest(plugin.name())],
                    &req,
                    &admission,
                    PluginGroup::Supplement { reuse_empty },
                )
                .await?;
            for sub in subscription {
                extra.push((plugin.name().to_owned(), sub));
            }
        }
        // Only the running batches should retain the permits while we wait.
        drop(admission);
        // Read every latest snapshot together. An older flight or a non-blocking
        // supplement may have published while we waited for another plugin.
        let waiting = tg.iter_mut().chain(&mut subscriptions).chain(
            extra
                .iter_mut()
                .filter(|_| wait_for_extra)
                .map(|(_, sub)| sub),
        );
        join_all(waiting.map(Subscription::wait)).await;
        let tg = tg.map(Subscription::progress);
        let plugin_progress: Vec<_> = subscriptions
            .into_iter()
            .map(|sub| match sub {
                Subscription::Ready(progress) => progress,
                running => running.progress().within_budget(&mut remaining),
            })
            .collect();
        let supplements: Vec<_> = extra
            .into_iter()
            .map(|(name, sub)| (name, sub.progress()))
            .collect();
        if combination.is_none()
            && let Some(cache) = combinations
        {
            combination = cache
                .remember(&self.store, main_keys, &plugin_progress)
                .await;
        }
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
            combination,
            supplements,
        })
    }

    async fn memory_hit(
        &self,
        key: &str,
        plugin: Option<&Source>,
        req: &SearchRequest,
    ) -> Option<Arc<Snapshot>> {
        if req.refresh || self.config.cache.is_none() {
            return None;
        }
        let session = plugin.and_then(|p| p.cache_scope().copied());
        self.store.get_l1_for(key, session).await
    }

    async fn reserve(&self, key: String, hit: Option<Arc<Snapshot>>) -> Result<Lookup> {
        if let Some(snapshot) = hit {
            let cached = Progress::cached(snapshot);
            return Ok(Lookup::Subscribed(Subscription::Ready(cached)));
        }
        let active = self.active.get(&key).lock_owned().await;
        ensure!(!self.cancel.token().is_cancelled(), "service stopping");
        Ok(Lookup::Vacant(Vacant {
            key,
            active,
            empty: None,
        }))
    }

    async fn lookup(
        &self,
        lookup: Lookup,
        plugin: Option<&Source>,
        req: &SearchRequest,
        admission: &SearchAdmission,
    ) -> Result<Lookup> {
        let Lookup::Vacant(mut slot) = lookup else {
            return Ok(lookup);
        };
        let session = plugin.and_then(|p| p.cache_scope().copied());
        let blocked = || plugin.is_none() && self.tg_gate.closed();
        let shared = slot
            .active
            .as_ref()
            .filter(|flight| !req.refresh && !blocked() && flight.session == session);
        // Double-check under the key lock. During a refresh ordinary readers
        // can still use the previous result, including a disk-only snapshot.
        if !req.refresh && self.config.cache.is_some() && shared.is_none_or(|flight| flight.refresh)
        {
            let cached = if session.is_some() {
                self.store.get_l1_for(&slot.key, session).await
            } else {
                self.store.get(&slot.key).await?
            };
            if let Some(hit) = cached {
                if plugin.is_none() || !hit.records.is_empty() {
                    return Ok(Lookup::Subscribed(Subscription::Ready(Progress::cached(
                        hit,
                    ))));
                }
                slot.empty = Some(hit);
            }
        }
        if let Some(flight) = shared {
            return Ok(Lookup::Subscribed(Subscription::Running {
                rx: flight.tx.subscribe(),
                deadline: admission.deadline(&self.config, flight.batch_deadline),
            }));
        }
        if blocked() {
            return Ok(Lookup::Subscribed(Subscription::Ready(
                Progress::unreachable(),
            )));
        }
        Ok(Lookup::Vacant(slot))
    }

    async fn subscribe_tg(
        self: &Arc<Self>,
        channels: &[String],
        req: &SearchRequest,
        admission: &SearchAdmission,
        make_sources: impl FnOnce() -> Vec<Source>,
    ) -> Result<Option<Subscription>> {
        if channels.is_empty() {
            return Ok(None);
        }
        let key = tg_cache_key(&req.kw, channels)?;
        let hit = self.memory_hit(&key, None, req).await;
        let slot = self.reserve(key, hit).await?;
        let vacant = match self.lookup(slot, None, req, admission).await? {
            Lookup::Subscribed(sub) => return Ok(Some(sub)),
            Lookup::Vacant(vacant) => vacant,
        };
        let permit = self
            .admit(admission, vacant.active.is_none() && !req.refresh)
            .await;
        ensure!(!self.cancel.token().is_cancelled(), "service stopping");
        let Some(permit) = permit else {
            return Ok(Some(Subscription::overloaded()));
        };
        if self.tg_gate.closed() {
            return Ok(Some(Subscription::Ready(Progress::unreachable())));
        }
        let mut subscriptions = self.start_batch(
            req,
            admission,
            permit,
            vec![(0, vacant)],
            BatchSources::Telegram(make_sources()),
        );
        Ok(subscriptions.pop().map(|(_, sub)| sub))
    }

    async fn subscribe_plugins(
        self: &Arc<Self>,
        selected: &[Source],
        keys: &[[u8; 32]],
        req: &SearchRequest,
        admission: &SearchAdmission,
        mut group: PluginGroup<'_>,
    ) -> Result<Vec<Subscription>> {
        if selected.is_empty() {
            return Ok(Vec::new());
        }
        let cached_sibling = matches!(group, PluginGroup::Supplement { reuse_empty: true });
        let mut candidates = Vec::with_capacity(selected.len());
        for (i, plugin) in selected.iter().enumerate() {
            let key = hex::encode(keys[i]);
            let hit = self.memory_hit(&key, Some(plugin), req).await;
            candidates.push((i, key, hit));
        }
        let reuse_memory_hits = cached_sibling
            || candidates
                .iter()
                .any(|(_, _, hit)| hit.as_ref().is_some_and(|s| !s.records.is_empty()));
        // A hot search, including empty contributors, avoids the flight registry.
        if reuse_memory_hits && candidates.iter().all(|(_, _, hit)| hit.is_some()) {
            return Ok(candidates
                .into_iter()
                .filter_map(|(_, _, hit)| hit)
                .map(|snapshot| group.ready(Progress::cached(snapshot)))
                .collect());
        }

        // Acquire locks in a consistent order across overlapping requests.
        candidates.sort_unstable_by_key(|(i, _, _)| selected[*i].name());
        let mut reserved = Vec::with_capacity(selected.len());
        for (i, key, hit) in candidates {
            let usable = hit.filter(|_| reuse_memory_hits);
            reserved.push((i, self.reserve(key, usable).await?));
        }

        // Disk reads can proceed concurrently once the locks are ordered.
        // Consume them in registry order to keep budget decisions deterministic.
        reserved.sort_unstable_by_key(|(i, _)| *i);
        let mut reads = stream::iter(reserved)
            .map(|(i, slot)| async move {
                (
                    i,
                    self.lookup(slot, Some(&selected[i]), req, admission).await,
                )
            })
            .buffered(self.config.cache_shards.max(1));
        let mut subscriptions = Vec::with_capacity(selected.len());
        let mut vacant = Vec::new();
        while let Some((i, result)) = reads.next().await {
            match result? {
                Lookup::Subscribed(Subscription::Ready(p)) => {
                    subscriptions.push((i, group.ready(p)))
                }
                Lookup::Subscribed(sub) => subscriptions.push((i, sub)),
                Lookup::Vacant(slot) => vacant.push((i, slot)),
            }
        }
        // A completed empty contribution is reusable alongside a positive hit.
        // A standalone lookup or a fully empty query gets another attempt.
        let reuse_empty = cached_sibling
            || subscriptions
                .iter()
                .any(|(_, sub)| sub.has_cached_records());
        if reuse_empty {
            vacant.retain_mut(|(i, slot)| {
                if let Some(hit) = slot.empty.take() {
                    subscriptions.push((*i, Subscription::Ready(Progress::cached(hit))));
                    return false;
                }
                true
            });
        }
        if !vacant.is_empty() {
            let may_wait = !req.refresh
                && !cached_sibling
                && vacant.iter().all(|(_, slot)| slot.active.is_none());
            let permit = self.admit(admission, may_wait).await;
            ensure!(!self.cancel.token().is_cancelled(), "service stopping");
            if let Some(permit) = permit {
                subscriptions.extend(self.start_batch(
                    req,
                    admission,
                    permit,
                    vacant,
                    BatchSources::Plugins {
                        selected,
                        remember_empty: reuse_empty
                            || matches!(group, PluginGroup::Supplement { .. }),
                    },
                ));
            } else {
                subscriptions.extend(
                    vacant
                        .into_iter()
                        .map(|(i, _)| (i, Subscription::overloaded())),
                );
            }
        }
        subscriptions.sort_unstable_by_key(|(i, _)| *i);
        Ok(subscriptions.into_iter().map(|(_, sub)| sub).collect())
    }

    fn start_batch(
        self: &Arc<Self>,
        req: &SearchRequest,
        admission: &SearchAdmission,
        permit: Arc<SnapshotReservation>,
        vacant: Vec<(usize, Vacant)>,
        group: BatchSources<'_>,
    ) -> Vec<(usize, Subscription)> {
        let config = &self.config;
        let start = admission.start;
        let request_deadline = start + config.window;
        let is_tg = matches!(group, BatchSources::Telegram(_));
        let (mut sources, selected, remember_empty) = match group {
            BatchSources::Telegram(sources) => (sources, &[][..], false),
            BatchSources::Plugins {
                selected,
                remember_empty,
            } => {
                let sources = vacant.iter().map(|(i, _)| selected[*i].clone()).collect();
                (sources, selected, remember_empty)
            }
        };
        let (concurrency, batch, background) = if is_tg {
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
        let deadline = admission.deadline(config, batch_deadline);
        let generation = self.store.next_generation();
        let mut outputs = Vec::with_capacity(vacant.len());
        let mut subscriptions = Vec::with_capacity(vacant.len());
        for (i, mut slot) in vacant {
            let plugin = selected.get(i).cloned();
            let (tx, rx) = watch::channel(Progress {
                snapshot: Arc::new(Snapshot {
                    generation,
                    ..Default::default()
                }),
                pending: if is_tg { sources.len() } else { 1 },
                state: "running",
            });
            let flight = Arc::new(Flight {
                tx,
                batch_deadline,
                session: plugin.as_ref().and_then(|p| p.cache_scope().copied()),
                refresh: req.refresh,
            });
            *slot.active = Some(flight.clone());
            outputs.push(Output {
                key: slot.key,
                slot: OwnedMutexGuard::mutex(&slot.active).clone(),
                flight,
                plugin,
            });
            subscriptions.push((i, Subscription::Running { rx, deadline }));
        }
        let (publisher, messages) = mpsc::channel(16);
        let mut ext = req.ext.clone();
        if !is_tg && req.refresh {
            ext.insert("refresh".into(), true.into());
        }
        let context = SearchContext {
            batch_data: Arc::default(),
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
            outputs,
            is_tg,
            remember_empty,
            sources,
            keyword: req.kw.trim().to_owned(),
            concurrency,
            backfill: if is_tg {
                config.tg_backfill
            } else {
                config.plugin_backfill
            },
            context,
        };
        let service = self.clone();
        self.tasks.spawn(async move {
            let _permit = permit;
            service.run(batch, messages).await;
        });
        subscriptions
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
    ) {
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

    async fn save(&self, output: &Output, snapshot: Arc<Snapshot>) {
        if let Some(session) = output.flight.session {
            self.store
                .put_session(output.key.clone(), session, snapshot)
                .await;
            return;
        }
        match self.store.put(output.key.clone(), snapshot).await {
            Ok(Write::Queued(ack)) => {
                self.tasks.spawn(async move {
                    let status = ack.await;
                    tracing::debug!(?status, "L2 write");
                });
            }
            Ok(Write::L1Only) => tracing::warn!("cache queue full"),
            Err(error) => tracing::warn!(%error, "cache write failed"),
            _ => (),
        }
    }

    fn completion(
        &self,
        batch: &Batch,
        output: &Output,
        mut state: &'static str,
        outcomes: &HashMap<Arc<str>, Outcome>,
        publications: &[Publication],
    ) -> Completion {
        let sources = if let Some(plugin) = &output.plugin {
            std::slice::from_ref(plugin)
        } else {
            batch.sources.as_slice()
        };
        let mut missing = Vec::new();
        let mut usable = false;
        for source in sources {
            let outcome = outcomes.get(source.name());
            if !outcome.is_some_and(Outcome::succeeded) {
                missing.push(source.name().to_owned());
            }
            usable |= outcome.is_some_and(Outcome::usable);
        }
        if !missing.is_empty() && matches!(state, "succeeded" | "timed_out") {
            if usable {
                state = "partial";
            } else if state == "succeeded" {
                state = "failed";
            }
        }
        let mut progress = output.flight.tx.borrow().clone();
        progress.pending = 0;
        progress.state = state;
        let cacheable = self.config.cache.is_some()
            && (matches!(state, "succeeded" | "partial")
                || (!batch.is_tg && matches!(state, "failed" | "timed_out")));
        let restore_on_empty = output.flight.refresh
            && output.plugin.as_ref().is_some_and(|p| {
                p.retain_on_empty_refresh() && outcomes.get(p.name()).is_none_or(|o| o.yielded == 0)
            });

        // Reject whole failed pages before an unverified duplicate can displace
        // another source's record. Independently verified details remain usable.
        let records = &progress.snapshot.records;
        if cacheable || (!batch.is_tg && !usable && !records.is_empty()) {
            let winners = if batch.is_tg && !missing.is_empty() {
                let verified = publications
                    .iter()
                    .filter(|(name, _)| outcomes.get(name).is_some_and(Outcome::verified))
                    .flat_map(|(_, range)| &records[range.clone()]);
                unique_records(verified)
            } else if usable {
                unique_records(records.iter())
            } else {
                Vec::new()
            };
            progress.snapshot = Arc::new(Snapshot {
                generation: progress.snapshot.generation,
                revision: progress.snapshot.revision + u64::from(cacheable),
                expires_at: Store::expiry(self.config.ttl),
                missing,
                records: winners.into_iter().cloned().collect(),
            });
        }
        Completion {
            progress,
            cacheable,
            restore_on_empty,
        }
    }

    async fn finish_output(&self, output: &Output, completion: Completion, remember_empty: bool) {
        let Completion {
            mut progress,
            cacheable,
            restore_on_empty,
        } = completion;
        let flight = &output.flight;
        let mut active = output.slot.lock().await;
        let current = active
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, flight));
        if current && cacheable && output.plugin.as_ref().is_none_or(|p| p.session_valid()) {
            let empty = output.plugin.is_some() && progress.snapshot.records.is_empty();
            let mut save = !empty || remember_empty;
            // Preserve a valid previous snapshot across an empty refresh. Only
            // an opted-in account can also return it, with its original expiry.
            if empty && flight.refresh && (save || restore_on_empty) {
                if let Some(session) = flight.session {
                    if let Some(previous) = self.store.get_l1_for(&output.key, Some(session)).await
                    {
                        save = false;
                        if restore_on_empty && !previous.records.is_empty() {
                            progress = Progress::cached(previous);
                        }
                    }
                } else {
                    save = matches!(self.store.get(&output.key).await, Ok(None));
                }
            }
            if save {
                self.save(output, progress.snapshot.clone()).await;
            }
        }
        if current {
            *active = None;
        }
        // An empty source may have notified its readers before its siblings finished.
        if flight.tx.borrow().state == "running" {
            flight.tx.send_replace(progress);
        }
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
        mut messages: mpsc::Receiver<(Arc<str>, Vec<pansou_core::Record>)>,
    ) {
        let ctx = &batch.context;
        let keyword: Arc<str> = batch.keyword.as_str().into();
        let mut waiting = batch.sources.iter();
        let mut tasks = JoinSet::new();
        let mut writes = FuturesUnordered::new();
        let mut empty = Vec::new();
        let mut running = HashMap::new();
        let mut outcomes = HashMap::<Arc<str>, Outcome>::new();
        for (index, output) in batch.outputs.iter().enumerate() {
            if let Some(plugin) = &output.plugin {
                outcomes.entry(plugin.name().into()).or_default().output = index;
            }
        }
        let unsubscribed = batch.unsubscribed();
        tokio::pin!(unsubscribed);
        let mut permit = Box::pin(self.acquire_source(batch.is_tg));
        // Track a range per publication. Failed pages must be excluded before
        // deduplication so a richer, unverified row cannot displace a valid one.
        let mut publications = Vec::new();
        let state = loop {
            // The last task may finish before the receiver consumes its publication.
            if waiting.len() == 0 && tasks.is_empty() && messages.is_empty() {
                break "succeeded";
            }
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => break "cancelled",
                _ = &mut unsubscribed, if !batch.backfill => break "cancelled",
                _ = sleep_until(ctx.background_deadline) => break "timed_out",
                Some(()) = writes.next(), if !writes.is_empty() => {}
                Some(message) = messages.recv() => {
                    batch.publish(message, &mut outcomes, &mut publications);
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
                    // A task can finish between polling the channel and joining it.
                    // Consume its final publications before sealing this plugin.
                    for _ in 0..messages.len() {
                        if let Ok(message) = messages.try_recv() {
                            batch.publish(message, &mut outcomes, &mut publications);
                        }
                    }
                    let outcome = outcomes.entry(name).or_default();
                    outcome.finished = Some((elapsed,end));
                    outcome.error = error;
                    if matches!(outcome.error, Some(pansou_plugins::PluginError::Budget)) {
                        break "budget_exhausted";
                    }
                    let output = &batch.outputs[outcome.output];
                    let pending = waiting.len() + tasks.len();
                    if batch.is_tg {
                        output.flight.update_running(|p| p.pending = pending);
                    } else if pending > 0 {
                        let done = self.completion(&batch, output, "succeeded", &outcomes, &publications);
                        if done.cacheable && done.progress.snapshot.records.is_empty()
                            && !batch.remember_empty && !done.restore_on_empty
                        {
                            // Report completion, but keep this flight available for polls.
                            // Only persist a marker if the batch finds a usable result.
                            output.flight.tx.send_replace(done.progress.clone());
                            empty.push((output, done));
                        } else {
                            // Encoding and storage must not block other upstream work.
                            writes.push(self.finish_output(output, done, batch.remember_empty));
                        }
                    }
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
        self.observe_batch(&batch, state, &outcomes, &started, waiting.len());
        let remember_empty = batch.remember_empty || outcomes.values().any(Outcome::usable);
        for (output, done) in empty {
            writes.push(self.finish_output(output, done, remember_empty));
        }
        while writes.next().await.is_some() {}
        for output in &batch.outputs {
            if output.flight.tx.borrow().state == "running" {
                let done = self.completion(&batch, output, state, &outcomes, &publications);
                writes.push(self.finish_output(output, done, remember_empty));
            }
        }
        while writes.next().await.is_some() {}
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
