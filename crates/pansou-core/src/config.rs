use std::{env, path::PathBuf, time::Duration};

// An explicit empty ENABLED_PLUGINS still means no plugins.
pub const DEFAULT_PLUGINS: &str = "5266ys,btbtlb,buerchen,clmao,clxiong,cyg,diduan,duanjuw,duoduo,dygang,dyyj,dyyjpro,erxiaopan,feikuai,gying,haitunsou,hdmoli,hjzhencai,huban,ikantv,jutoushe,kkv,labi,leso,lou1,meitizy,melost,muou,nyaa,ouge,qqpd,quark4k,quarkres,quarksoo,quarktv,sousou,susu,thepiratebay,u3c3,wanou,weibo,woniu,xb6v,xiaoban,xiaoyu,xiaozhang,xkykmovie,xuexizhinan,yunso,yunsou,zxzj";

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
    pub search_admission_max_waiters: usize,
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

/// Older configurations and saved searches may select either name or both.
/// Count and dispatch the catalog once, at its first position in the list.
pub fn normalize_plugin_aliases(names: &mut Vec<String>) {
    let mut seen_quarkres = false;
    names.retain_mut(|name| {
        if !name.eq_ignore_ascii_case("imjiaozi") && !name.eq_ignore_ascii_case("quarkres") {
            return true;
        }
        if seen_quarkres {
            return false;
        }
        seen_quarkres = true;
        "quarkres".clone_into(name);
        true
    });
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
    pub fn worker_threads() -> usize {
        // Use the CPU quota visible to this process. Bound automatic stack
        // reservations on large hosts, but honor an explicit worker count.
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        number("TOKIO_WORKER_THREADS", cpus.min(16))
    }

    pub fn from_env() -> Self {
        Self::with_workers(Self::worker_threads())
    }
    pub fn with_workers(workers: usize) -> Self {
        let cache_enabled = enabled("CACHE_ENABLED");
        let mut channels = csv(&env::var("CHANNELS").unwrap_or_default());
        if channels.is_empty() {
            channels.push("tgsearchers7".into());
        }
        let mut plugins = csv(env::var("ENABLED_PLUGINS")
            .as_deref()
            .unwrap_or(DEFAULT_PLUGINS));
        normalize_plugin_aliases(&mut plugins);
        let plugins_enabled = enabled("ASYNC_PLUGIN_ENABLED");
        let plugin_count = if plugins_enabled { plugins.len() } else { 0 };
        let automatic_concurrency = (channels.len() + plugin_count + 10).min(256);
        // Zero explicitly requests immediate rejection when all batches are busy.
        let admission_ms = env::var("SEARCH_ADMISSION_WAIT_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(150);
        let seconds = |key, default| Duration::from_secs(number(key, default).min(86400) as u64);
        Self {
            budget: crate::Budget::from_env(workers, cache_enabled),
            port: env::var("PORT")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(8888),
            concurrency: number("CONCURRENCY", automatic_concurrency).min(512),
            channels,
            plugins,
            plugins_enabled,
            outbound: number("OUTBOUND_MAX_CONCURRENCY", 160).min(1024),
            window: seconds("ASYNC_RESPONSE_TIMEOUT", 4),
            search_admission_wait: Duration::from_millis(admission_ms.min(1000)),
            search_admission_max_waiters: number("SEARCH_ADMISSION_MAX_WAITERS", 128).min(512),
            plugin_timeout: seconds("PLUGIN_TIMEOUT", 6),
            plugin_batch: seconds("PLUGIN_BATCH_TIMEOUT_SECONDS", 0),
            tg_timeout: seconds("TG_CHANNEL_REQUEST_TIMEOUT_SECONDS", 6),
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
            cache_bytes: number("CACHE_MAX_SIZE", 512).saturating_mul(1 << 20),
            cache_shards: env::var("CACHE_SHARDS").map_or(4, |s| s.trim().parse().unwrap_or(0)),
            ttl: Duration::from_secs(number("CACHE_TTL", 60).min(525600) as u64 * 60),
            http_compression: matches!(env::var("ENABLE_COMPRESSION").as_deref(), Ok("true" | "1")),
            compress_at: number("MIN_SIZE_TO_COMPRESS", 1024),
        }
    }
}
