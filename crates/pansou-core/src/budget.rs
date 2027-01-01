use crate::number;
use serde::Serialize;

const MIB: usize = 1 << 20;

#[derive(Clone, Debug, Serialize)]
pub struct Budget {
    pub cgroup_bytes: Option<u64>,
    pub target_bytes: usize,
    pub base_bytes: usize,
    pub worker_stack_bytes: usize,
    pub safety_bytes: usize,
    pub pool_bytes: usize,
    pub idle_per_host: usize,
    pub idle_timeout_seconds: u64,
    pub proxy_clients: usize,
    pub response_bytes: usize,
    pub parser_bytes: usize,
    pub l1_bytes: usize,
    pub detail_cache_bytes: usize,
    pub view_cache_bytes: usize,
    pub redb_bytes: usize,
    pub queue_bytes: usize,
    pub check_cache_bytes: usize,
    pub snapshot_bytes: usize,
    pub batch_bytes: usize,
    pub max_batches: usize,
}

fn cgroup_limit() -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ]
    .iter()
    .filter_map(|path| std::fs::read_to_string(path).ok()?.trim().parse().ok())
    .filter(|&limit| limit > 0 && limit < (1_u64 << 60))
    .min()
}

impl Budget {
    pub const CHECK_BYTES: usize = MIB;

    pub fn supports_checks(&self) -> bool {
        self.response_bytes >= Self::CHECK_BYTES && self.parser_bytes >= Self::CHECK_BYTES
    }

    pub fn from_env(workers: usize, cache: bool) -> Self {
        Self::plan(workers, cache, cgroup_limit(), number)
    }

    fn plan(
        workers: usize,
        cache: bool,
        cgroup_bytes: Option<u64>,
        read: impl Fn(&str, usize) -> usize,
    ) -> Self {
        let target_bytes = read("PANSOU_MEMORY_MIB", 1024).saturating_mul(MIB).min(
            cgroup_bytes
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(usize::MAX),
        );
        let worker_stack_bytes = workers.saturating_mul(2 * MIB);
        let base_bytes = 16 * MIB;
        let safety_bytes = target_bytes / 8;
        let available = target_bytes
            .saturating_sub(base_bytes)
            .saturating_sub(worker_stack_bytes)
            .saturating_sub(safety_bytes);
        // Each setting is an upper bound. Leave unused shares for allocator and request overhead.
        let share = |key, default, denominator| {
            read(key, default)
                .saturating_mul(MIB)
                .min(available / denominator)
                .min(1024 * MIB)
        };
        let disk = |key, default| if cache { share(key, default, 10) } else { 0 };
        let pool_bytes = share("HTTP_POOL_MIB", 16, 16);
        let snapshot_bytes = share("SNAPSHOT_MIB", 512, 4);
        // Reserve room for a published snapshot and a copy being assembled per owner.
        let batch_bytes = (snapshot_bytes / 4).clamp(1, 4 * MIB);
        let max_batches = (snapshot_bytes / (2 * batch_bytes)).clamp(2, 64);
        Self {
            cgroup_bytes,
            target_bytes,
            base_bytes,
            worker_stack_bytes,
            safety_bytes,
            pool_bytes,
            idle_per_host: read(
                "HTTP_MAX_IDLE_PER_HOST",
                read("UPSTREAM_MAX_IDLE_CONNS_PER_HOST", 12),
            )
            .min(pool_bytes / (256 << 10))
            .min(64),
            idle_timeout_seconds: read("UPSTREAM_IDLE_CONN_TIMEOUT_SECONDS", 60).clamp(1, 86400)
                as u64,
            proxy_clients: read("CHECK_PROXY_CLIENTS", 128)
                .min(pool_bytes / (64 << 10))
                .max(1),
            response_bytes: share("HTTP_INFLIGHT_MIB", 128, 5),
            parser_bytes: share("HTTP_PARSER_MIB", 64, 10),
            detail_cache_bytes: 0,
            view_cache_bytes: 0,
            l1_bytes: disk("CACHE_L1_MIB", 64),
            redb_bytes: disk("CACHE_REDB_MIB", 16),
            queue_bytes: disk("CACHE_QUEUE_MIB", 16),
            check_cache_bytes: share("CHECK_CACHE_MIB", 16, 16),
            snapshot_bytes,
            batch_bytes,
            max_batches,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_plans_without_room_for_one_check() {
        let plan = |workers, mib| {
            Budget::plan(workers, true, Some(mib * MIB as u64), |_, default| default)
        };
        assert!(!plan(2, 32).supports_checks());
        assert!(!plan(64, 128).supports_checks());
        assert!(plan(1, 32).supports_checks());
        assert!(plan(8, 64).supports_checks());
    }

    #[test]
    fn upstream_pool_uses_legacy_settings_within_budget() {
        let plan = |override_limit: Option<usize>| {
            Budget::plan(2, true, None, |key, default| match key {
                "HTTP_POOL_MIB" => 8,
                "UPSTREAM_MAX_IDLE_CONNS_PER_HOST" => 110,
                "UPSTREAM_IDLE_CONN_TIMEOUT_SECONDS" => 600,
                "HTTP_MAX_IDLE_PER_HOST" => override_limit.unwrap_or(default),
                _ => default,
            })
        };
        assert_eq!(plan(None).idle_per_host, 32);
        assert_eq!(plan(None).idle_timeout_seconds, 600);
        assert_eq!(plan(Some(3)).idle_per_host, 3);
    }

    #[test]
    fn caps_independent_budgets_at_container_limit() {
        for mib in [64, 128, 256, 1024] {
            let b = Budget::plan(2, true, Some((mib * MIB) as u64), |_, _| usize::MAX);
            assert_eq!(b.target_bytes, mib * MIB);
            assert!(
                b.base_bytes
                    + b.worker_stack_bytes
                    + b.safety_bytes
                    + b.pool_bytes
                    + b.response_bytes
                    + b.parser_bytes
                    + b.l1_bytes
                    + b.view_cache_bytes
                    + b.redb_bytes
                    + b.queue_bytes
                    + b.check_cache_bytes
                    + b.snapshot_bytes
                    <= b.target_bytes
            );
            assert!(2 * b.batch_bytes * b.max_batches <= b.snapshot_bytes);
        }
        let b = Budget::plan(2, false, None, |_, default| default);
        assert_eq!(b.l1_bytes + b.redb_bytes + b.queue_bytes, 0);
        assert_eq!(b.response_bytes, 128 * MIB);
    }
}
