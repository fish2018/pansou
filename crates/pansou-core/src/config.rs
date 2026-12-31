use std::{env, path::PathBuf, time::Duration};

#[derive(Clone)]
pub struct Config {
    pub port: u16,
    pub budget: crate::Budget,
    pub channels: Vec<String>,
    pub plugins: Vec<String>,
    pub plugins_enabled: bool,
    pub concurrency: usize,
    pub outbound: usize,
    pub window: Duration,
    pub search_admission_wait: Duration,
    pub plugin_timeout: Duration,
    pub plugin_batch: Duration,
    pub tg_timeout: Duration,
    pub tg_batch: Duration,
    pub tg_bytes: usize,
    pub tg_backfill: bool,
    pub plugin_backfill: bool,
    pub plugin_sjf: bool,
    pub plugin_adaptive: bool,
    pub cache: Option<PathBuf>,
    pub cache_bytes: usize,
    pub cache_shards: usize,
    pub ttl: Duration,
    pub http_compression: bool,
    pub compress_at: usize,
}

pub fn csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn number(key: &str, fallback: usize) -> usize {
    env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(fallback)
}

pub fn enabled(key: &str) -> bool {
    !matches!(env::var(key).as_deref(), Ok("false" | "0"))
}

pub fn cache_root() -> PathBuf {
    env::var_os("CACHE_PATH")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| "cache".into())
}

impl Config {
    pub fn from_env() -> Self {
        Self::with_workers(std::thread::available_parallelism().map_or(1, usize::from))
    }
    pub fn with_workers(workers: usize) -> Self {
        let cache_enabled = enabled("CACHE_ENABLED");
        let mut channels = csv(&env::var("CHANNELS").unwrap_or_default());
        if channels.is_empty() {
            channels.push("tgsearchers7".into());
        }
        let plugins = csv(&env::var("ENABLED_PLUGINS").unwrap_or_default());
        let seconds = |key, default| Duration::from_secs(number(key, default).min(86400) as u64);
        Self {
            budget: crate::Budget::from_env(workers, cache_enabled),
            port: env::var("PORT")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(8888),
            concurrency: number("CONCURRENCY", channels.len() + plugins.len() + 10).min(512),
            channels,
            plugins,
            plugins_enabled: enabled("ASYNC_PLUGIN_ENABLED"),
            outbound: number("OUTBOUND_MAX_CONCURRENCY", 128).min(1024),
            window: seconds("ASYNC_RESPONSE_TIMEOUT", 4),
            search_admission_wait: Duration::from_millis(
                number("SEARCH_ADMISSION_WAIT_MS", 0).min(1000) as u64,
            ),
            plugin_timeout: seconds("PLUGIN_TIMEOUT", 10),
            plugin_batch: seconds("PLUGIN_BATCH_TIMEOUT_SECONDS", 0),
            tg_timeout: seconds("TG_CHANNEL_REQUEST_TIMEOUT_SECONDS", 10),
            tg_batch: seconds("TG_CHANNEL_TIMEOUT_SECONDS", 0),
            tg_bytes: number("TG_RESPONSE_MAX_BYTES", 2 << 20).min(16 << 20),
            tg_backfill: enabled("TG_BACKFILL_ENABLED"),
            plugin_backfill: enabled("PLUGIN_BACKFILL_ENABLED"),
            plugin_sjf: enabled("PLUGIN_SJF_ENABLED"),
            plugin_adaptive: matches!(
                env::var("PLUGIN_ADAPTIVE_ENABLED").as_deref(),
                Ok("true" | "1")
            ),
            cache: cache_enabled.then(cache_root),
            cache_bytes: number("CACHE_MAX_SIZE", 100).saturating_mul(1 << 20),
            cache_shards: env::var("CACHE_SHARDS").map_or(4, |s| s.trim().parse().unwrap_or(0)),
            ttl: Duration::from_secs(number("CACHE_TTL", 60).min(525600) as u64 * 60),
            http_compression: matches!(env::var("ENABLE_COMPRESSION").as_deref(), Ok("true" | "1")),
            compress_at: number("MIN_SIZE_TO_COMPRESS", 1024),
        }
    }
}
