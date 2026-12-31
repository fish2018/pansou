use super::Source;
use pansou_cache::Store;
use pansou_core::Config;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::Read,
    path::PathBuf,
    time::Duration,
};

const WINDOW: usize = 20;

#[derive(Default)]
struct History {
    samples: VecDeque<Duration>,
    missed: u8,
}

fn percentile(mut samples: Vec<Duration>, percent: usize) -> Option<Duration> {
    if samples.is_empty() {
        return None;
    }
    let index = (samples.len() - 1) * percent / 100;
    Some(*samples.select_nth_unstable(index).1)
}

pub(super) struct Timing {
    history: HashMap<String, History>,
    pub(super) adaptive: Adaptive,
}

impl Timing {
    pub(super) fn new(config: &Config, plugins: &[Source], proxy_scope: Option<String>) -> Self {
        Self {
            history: HashMap::new(),
            adaptive: Adaptive::new(config, plugins, proxy_scope),
        }
    }

    pub(super) fn plan(&self, sources: &mut [Source], sjf: bool) -> Duration {
        if sjf {
            sources.sort_by_cached_key(|source| {
                let history = self.history.get(source.name());
                if history.is_some_and(|h| h.missed >= 2) {
                    return (false, Duration::ZERO);
                }
                let median =
                    history.and_then(|h| percentile(h.samples.iter().copied().collect(), 50));
                (true, median.unwrap_or(Duration::from_secs(2)))
            });
        }
        let samples = sources
            .iter()
            .filter_map(|s| self.history.get(s.name()))
            .flat_map(|h| h.samples.iter().copied())
            .collect();
        percentile(samples, 90).unwrap_or(Duration::from_secs(4))
    }

    pub(super) fn observe(&mut self, name: &str, elapsed: Option<Duration>, missed: bool) {
        let history = self.history.entry(name.to_owned()).or_default();
        if let Some(elapsed) = elapsed {
            if history.samples.len() == WINDOW {
                history.samples.pop_front();
            }
            history.samples.push_back(elapsed);
        }
        history.missed = if missed {
            history.missed.saturating_add(1)
        } else {
            0
        };
    }
}

const MIN_LIMIT: usize = 8;
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Serialize, Deserialize)]
struct State {
    ceiling: usize,
    plugins: Vec<String>,
    proxy_scope: String,
    limit: f64,
    floor: Duration,
    expires_at: u64,
}

pub(super) struct Adaptive {
    enabled: bool,
    state: State,
    directory: Option<PathBuf>,
    restored: bool,
    adjustments: u64,
    undispatched: u64,
}

impl Adaptive {
    fn new(config: &Config, plugins: &[Source], proxy_scope: Option<String>) -> Self {
        let ceiling = config.concurrency.clamp(1, 512).min(config.outbound.max(1));
        let mut names: Vec<_> = plugins.iter().map(|p| p.name().to_owned()).collect();
        names.sort_unstable();
        let limit = (plugins.len() as f64 / 4.0)
            .max(MIN_LIMIT as f64)
            .min(ceiling as f64);
        let directory = if config.plugin_adaptive && proxy_scope.is_some() {
            config.cache.as_ref().map(|root| root.join("search"))
        } else {
            None
        };
        let mut controller = Self {
            enabled: config.plugin_adaptive,
            state: State {
                ceiling,
                plugins: names,
                proxy_scope: proxy_scope.unwrap_or_default(),
                limit,
                floor: Duration::ZERO,
                expires_at: 0,
            },
            directory,
            restored: false,
            adjustments: 0,
            undispatched: 0,
        };
        if let Some(state) = controller.load() {
            controller.state = state;
            controller.restored = true;
        }
        controller
    }

    pub(super) fn limit(&self) -> usize {
        if self.enabled {
            self.state.limit as usize
        } else {
            self.state.ceiling
        }
    }

    pub(super) fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": self.enabled,
            "ceiling": self.state.ceiling,
            "suggested_limit": self.state.limit as usize,
            "floor_ms": self.state.floor.as_millis(),
            "adjustments": self.adjustments,
            "undispatched": self.undispatched,
            "restored": self.restored,
        })
    }

    // Only a batch owner contributes. A tiny subset or a fast surviving
    // minority cannot establish the latency floor for all plugins.
    pub(super) fn samples_for(&self, total: usize) -> Option<Vec<Duration>> {
        (self.state.ceiling > MIN_LIMIT
            && total >= MIN_LIMIT.max(self.state.plugins.len().div_ceil(2)))
        .then(Vec::new)
    }

    pub(super) fn observe(
        &mut self,
        samples: Option<Vec<Duration>>,
        total: usize,
        undispatched: usize,
        timed_out: bool,
        permit_wait: bool,
    ) {
        self.undispatched += undispatched as u64;
        let Some(samples) = samples.filter(|samples| samples.len() >= total.div_ceil(2)) else {
            return;
        };
        let can_grow = !timed_out
            && undispatched == 0
            && total >= self.state.limit as usize
            && samples.len() * 5 >= total * 4;
        let Some(p90) = percentile(samples, 90) else {
            return;
        };
        let state = &mut self.state;
        if state.floor.is_zero() || p90 < state.floor {
            state.floor = p90;
        } else {
            state.floor += (p90 - state.floor) / 8;
        }
        if permit_wait || p90.as_secs_f64() > state.floor.as_secs_f64() * 1.6 {
            state.limit *= 0.85;
        } else if can_grow {
            state.limit *= 1.125;
        }
        state.limit = state
            .limit
            .clamp(MIN_LIMIT.min(state.ceiling) as f64, state.ceiling as f64);
        state.expires_at = Store::expiry(MAX_AGE);
        self.adjustments += 1;
    }

    fn load(&self) -> Option<State> {
        let path = self.directory.as_ref()?.join("adaptive.json");
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > 4096 {
            return None;
        }
        let state: State = serde_json::from_reader(fs::File::open(path).ok()?.take(4097)).ok()?;
        let now = Store::expiry(Duration::ZERO);
        let ceiling = self.state.ceiling;
        (state.ceiling == ceiling
            && state.plugins == self.state.plugins
            && state.proxy_scope == self.state.proxy_scope
            && (MIN_LIMIT.min(ceiling) as f64..=ceiling as f64).contains(&state.limit)
            && !state.floor.is_zero()
            && state.floor <= MAX_AGE
            && state.expires_at > now
            && state.expires_at <= now + MAX_AGE.as_secs())
        .then_some(state)
    }

    // The cache directory lock is still held. Keep disk I/O off the search path.
    pub(super) async fn checkpoint(self) {
        let Some(directory) = self.directory.filter(|_| self.adjustments > 0) else {
            return;
        };
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut file = tempfile::NamedTempFile::new_in(&directory)?;
            serde_json::to_writer(&mut file, &self.state)?;
            file.as_file().sync_all()?;
            file.persist(directory.join("adaptive.json"))?;
            #[cfg(unix)]
            fs::File::open(directory)?.sync_all()?;
            Ok(())
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            tracing::warn!(?result, "adaptive checkpoint failed");
        }
    }
}
