use super::*;
use std::fs;

fn config(dir: &tempfile::TempDir, cache_shards: usize) -> Config {
    let mut budget = pansou_core::Budget::from_env(2, true);
    budget.l1_bytes = 16 << 20;
    budget.redb_bytes = REDB_CACHE_BYTES;
    budget.queue_bytes = 8 << 20;
    Config {
        budget,
        cache: Some(dir.path().to_owned()),
        cache_bytes: 100 << 20,
        cache_shards,
        ..Config::with_workers(2)
    }
}
fn sample(generation: u64) -> Snapshot {
    Snapshot {
        generation,
        revision: 5,
        expires_at: now() + 600,
        missing: vec!["late".into()],
        records: vec![Record {
            title: "完整记录".repeat(120),
            ..Default::default()
        }],
    }
}
async fn queue(store: &Store, key: &str, snapshot: Snapshot) -> Result<oneshot::Receiver<Commit>> {
    let Write::Queued(ack) = store.put(key.to_owned(), Arc::new(snapshot)).await? else {
        anyhow::bail!("not queued")
    };
    Ok(ack)
}

#[tokio::test]
async fn snapshot_refs_follow_public_l1_identity_and_expiry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(&config(&dir, 1))?;
    let key = "catalog";
    let mut value = sample(10);
    assert_eq!(
        queue(&store, key, value.clone()).await?.await?,
        Commit::Committed
    );
    // Retain both the wrapper and the snapshot to exercise invalidation before drop.
    let old = store.l1.get(key).await.expect("public L1 entry");
    let first = store
        .snapshot_ref(key, &old.snapshot)
        .await
        .expect("original ref");
    assert!(Arc::ptr_eq(&first.upgrade().expect("live"), &old.snapshot));
    assert!(first.upgrade_at(value.expires_at - 1).is_some());
    assert!(first.upgrade_at(value.expires_at).is_none());
    assert!(
        store
            .snapshot_ref(key, &Arc::new(value.clone()))
            .await
            .is_none()
    );

    value.revision += 1;
    assert_eq!(
        queue(&store, key, value.clone()).await?.await?,
        Commit::Committed
    );
    assert!(first.upgrade().is_none());
    assert!(store.snapshot_ref(key, &old.snapshot).await.is_none());

    let current = store.l1.get(key).await.expect("replacement L1 entry");
    let second = store
        .snapshot_ref(key, &current.snapshot)
        .await
        .expect("replacement ref");
    store.l1.invalidate(key).await;
    assert!(second.upgrade().is_none());
    let restored = store.get(key).await?.expect("L2 hit");
    assert_eq!(*restored, value);
    assert!(store.snapshot_ref(key, &restored).await.is_some());
    assert!(store.snapshot_ref(key, &current.snapshot).await.is_none());
    assert!(second.upgrade().is_none());
    store.shutdown().await
}

#[tokio::test]
async fn legacy_to_shards_and_back_preserves_versions_and_expiry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let old = Database::create(dir.path().join("search.redb"))?;
    let write = old.begin_write()?;
    let snapshot = sample(74);
    let expired = Snapshot {
        expires_at: now() - 1,
        ..sample(88)
    };
    {
        let mut rows = write.open_table(ROWS)?;
        rows.insert("live", encode(&snapshot, 1)?.as_slice())?;
        rows.insert("expired", encode(&expired, 1)?.as_slice())?;
    }
    write.commit()?;
    old.close()?;
    let mut expected = snapshot;
    for count in [4, 2, 8, 1, 4] {
        let store = Store::open(&config(&dir, count))?;
        if expected.generation == 74 {
            assert!(!dir.path().join("search.redb").exists());
        }
        assert!(Store::open(&config(&dir, 1)).is_err());
        assert_eq!(store.usage().shard_count, count);
        assert_eq!(store.get("live").await?.as_deref(), Some(&expected));
        assert!(store.get("expired").await?.is_none());
        let next = store.next_generation();
        assert!(next > 88 && next > expected.generation);
        expected = sample(next);
        assert_eq!(
            queue(&store, "live", expected.clone()).await?.await?,
            Commit::Committed
        );
        store.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn moves_legacy_search_and_check_stores_without_losing_rows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let old_config = config(&dir, 1);
    let new_config = config(&dir, 4);
    let (store, checks) = Store::open_with_checks(&old_config)?;
    let checks = checks.ok_or_else(|| anyhow::anyhow!("missing checks"))?;
    let value = sample(33);
    assert_eq!(
        queue(&store, "live", value.clone()).await?.await?,
        Commit::Committed
    );
    let key = checks.key("", "uc", "test", "");
    let checked = u128::from(now()) * 1000;
    checks
        .put(key.clone(), "bad", "expired", checked, checked + 600_000, 1)
        .await?;
    checks.shutdown().await?;
    store.shutdown().await?;

    let old = root.join("rust-v1");
    let nested = old.join("checks-v1");
    fs::rename(root.join("search"), &old)?;
    fs::rename(root.join("checks"), &nested)?;
    for ext in ["redb", "layout", "lock"] {
        fs::rename(
            nested.join(format!("checks.{ext}")),
            nested.join(format!("search.{ext}")),
        )?;
    }
    let (store, checks) = Store::open_with_checks(&new_config)?;
    let checks = checks.ok_or_else(|| anyhow::anyhow!("checks not migrated"))?;
    assert!(!old.exists());
    assert_eq!(checks.usage().shard_count, 4);
    assert_eq!(store.get("live").await?.as_deref(), Some(&value));
    assert_eq!(key, checks.key("", "uc", "test", ""));
    assert_eq!(
        checks.get(&key).await.map(|row| row.checked_at),
        Some(checked)
    );
    let mut routed = Vec::new();
    for index in 0..4 {
        let key = (0..)
            .map(|candidate| {
                let key = checks.key("", "uc", &format!("routed-{candidate}"), "");
                (key, candidate)
            })
            .find(|(key, _)| layout::index(key, 4) == index)
            .map(|(key, _)| key)
            .ok_or_else(|| anyhow::anyhow!("could not find check shard {index}"))?;
        let checked = u128::from(now()) * 1000;
        let Write::Queued(ack) = checks
            .put(key, "ok", "routed", checked, checked + 86_400_000, 1)
            .await?
        else {
            anyhow::bail!("check write was not queued")
        };
        assert_eq!(ack.await?, Commit::Committed);
        routed.push(index);
    }
    assert_eq!(routed, [0, 1, 2, 3]);
    assert!(
        checks
            .usage()
            .shards
            .iter()
            .all(|shard| shard.writer.committed > 0)
    );
    checks.shutdown().await?;
    store.shutdown().await
}

#[tokio::test]
async fn recreates_missing_shard_without_dropping_other_entries() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(&dir, 4);
    let store = Store::open(&config)?;
    let value = sample(77);
    assert_ne!(layout::index("a", 4), layout::index("b", 4));
    assert_eq!(
        queue(&store, "b", value.clone()).await?.await?,
        Commit::Committed
    );
    store.shutdown().await?;

    let missing = dir
        .path()
        .join(format!("search-04-{:02}.redb", layout::index("a", 4)));
    fs::remove_file(&missing)?;
    let store = Store::open(&config)?;
    assert!(missing.is_file());
    assert!(store.get("a").await?.is_none());
    assert_eq!(store.get("b").await?.as_deref(), Some(&value));
    assert_eq!(queue(&store, "a", value).await?.await?, Commit::Committed);
    store.shutdown().await
}

#[tokio::test]
async fn failed_cutover_keeps_previous_layout_and_can_retry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(&config(&dir, 1))?;
    let value = sample(77);
    assert_eq!(
        queue(&store, "live", value.clone()).await?.await?,
        Commit::Committed
    );
    store.shutdown().await?;
    let obstacle = dir.path().join("search-04-02.redb");
    fs::create_dir(&obstacle)?;
    assert!(Store::open(&config(&dir, 4)).is_err());
    assert!(Store::open(&config(&dir, 3)).is_err());
    assert_eq!(
        fs::read_to_string(dir.path().join("search.layout"))?.trim(),
        "v1:1"
    );
    fs::remove_dir(obstacle)?;
    let store = Store::open(&config(&dir, 4))?;
    assert_eq!(store.get("live").await?.as_deref(), Some(&value));
    store.shutdown().await
}

#[tokio::test]
async fn blocked_writer_does_not_block_other_shards_and_shutdown_drains_all() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(&dir, 4);
    let store = Store::open(&config)?;
    assert_ne!(layout::index("a", 4), layout::index("b", 4));
    let txn = store
        .shard("a")
        .ok_or_else(|| anyhow::anyhow!("no shard"))?
        .db
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("no database"))?
        .begin_write()?;
    let mut first = queue(&store, "a", sample(100)).await?;
    store.l1.invalidate("a").await;
    assert!(matches!(
        store.put("a".into(), Arc::new(sample(99))).await?,
        Write::Stale
    ));
    let current = store
        .get("a")
        .await?
        .ok_or_else(|| anyhow::anyhow!("lost queued version"))?;
    assert_eq!(current.generation, 100);
    assert_eq!(current.missing, ["late"]);
    let other = queue(&store, "b", sample(101)).await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), other).await??,
        Commit::Committed
    );
    assert!(matches!(
        first.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    txn.abort()?;
    store.shutdown().await?;
    assert_eq!(first.await?, Commit::Committed);
    let store = Store::open(&config)?;
    for key in ["a", "b"] {
        assert!(store.get(key).await?.is_some());
    }
    store.shutdown().await
}

#[tokio::test]
async fn evicted_l1_cannot_roll_a_pending_revision_back_to_disk() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(&dir, 4);
    let store = Store::open(&config)?;
    let mut latest = sample(155);
    assert_eq!(
        queue(&store, "hot", latest.clone()).await?.await?,
        Commit::Committed
    );
    let txn = store
        .shard("hot")
        .ok_or_else(|| anyhow::anyhow!("no shard"))?
        .db
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("no database"))?
        .begin_write()?;
    latest.revision += 1;
    let ack = queue(&store, "hot", latest.clone()).await?;
    store.l1.invalidate("hot").await;
    assert_eq!(store.get("hot").await?.as_deref(), Some(&latest));
    txn.abort()?;
    assert_eq!(ack.await?, Commit::Committed);
    store.l1.invalidate("hot").await;
    assert!(matches!(
        store.put("hot".into(), Arc::new(sample(155))).await?,
        Write::Stale
    ));
    assert_eq!(store.get("hot").await?.as_deref(), Some(&latest));
    store.shutdown().await
}

// Run explicitly with --release --ignored --nocapture on the target filesystem.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "filesystem benchmark"]
async fn shard_benchmark() -> Result<()> {
    let keys = (0..256)
        .map(|id| {
            pansou_core::PluginKeys::new(&format!("query-{id}"), &Default::default()).key("fixture")
        })
        .collect::<Vec<_>>();
    for round in 0..3 {
        for count in [1, 2, 4, 8].into_iter().cycle().skip(round).take(4) {
            let dir = tempfile::tempdir()?;
            let mut config = config(&dir, count);
            let mut expected = HashMap::new();
            config.compress_at = usize::MAX;
            let store = Arc::new(Store::open(&config)?);
            for (width, size) in [(20, 4096), (256, 4096), (48, 262144)] {
                let before = store.usage();
                let generation = store.next_generation();
                let mut jobs = tokio::task::JoinSet::new();
                let payload = "x".repeat(size);
                let start = std::time::Instant::now();
                for key in &keys[..width] {
                    let key = key.clone();
                    let store = store.clone();
                    let value = Arc::new(Snapshot {
                        generation,
                        expires_at: now() + 600,
                        records: vec![Record {
                            content: payload.clone(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    });
                    jobs.spawn(async move {
                        let write = store.put(key.clone(), value).await?;
                        Ok::<_, anyhow::Error>((start.elapsed(), key, write))
                    });
                }
                let mut visible = Duration::ZERO;
                let mut acks = Vec::new();
                while let Some(job) = jobs.join_next().await {
                    let (elapsed, key, write) = job??;
                    visible = visible.max(elapsed);
                    match write {
                        Write::Queued(ack) => {
                            expected.insert(key, (generation, size));
                            acks.push(ack)
                        }
                        Write::L1Only => (),
                        _ => anyhow::bail!("unexpected write"),
                    }
                }
                for ack in acks {
                    assert_eq!(ack.await?, Commit::Committed);
                }
                let elapsed = start.elapsed();
                let after = store.usage();
                let committed = after.writer.committed - before.writer.committed;
                assert_eq!(
                    committed + after.dropped_writes - before.dropped_writes,
                    width as u64
                );
                println!(
                    "run={round} shards={count} keys={width} visible_us={} drain_us={} committed={committed} batches={}",
                    visible.as_micros(),
                    elapsed.as_micros(),
                    after.writer.batches - before.writer.batches
                );
            }
            Arc::into_inner(store)
                .ok_or_else(|| anyhow::anyhow!("outstanding reference"))?
                .shutdown()
                .await?;
            let store = Arc::new(Store::open(&config)?);
            assert_eq!(expected.len(), keys.len());
            let mut jobs = tokio::task::JoinSet::new();
            let start = std::time::Instant::now();
            for key in &keys {
                let key = key.clone();
                let store = store.clone();
                jobs.spawn(async move { (store.get(&key).await, key) });
            }
            let mut large = 0;
            while let Some(job) = jobs.join_next().await {
                let (read, key) = job?;
                let value = read?.ok_or_else(|| anyhow::anyhow!("missing durable key"))?;
                assert_eq!(
                    (value.generation, value.records[0].content.len()),
                    expected[&key]
                );
                if value.generation == 3 {
                    large += 1;
                }
            }
            println!(
                "run={round} shards={count} read_us={} large={large}",
                start.elapsed().as_micros()
            );
            Arc::into_inner(store)
                .ok_or_else(|| anyhow::anyhow!("outstanding reference"))?
                .shutdown()
                .await?;
        }
    }
    Ok(())
}

// Keep 256 independent clients active. Each waits for its own commit before
// updating the same key again, so dropped writes cannot inflate throughput.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "filesystem benchmark"]
async fn sustained_shard_benchmark() -> Result<()> {
    let keys = (0..256)
        .map(|id| {
            pansou_core::PluginKeys::new(&format!("query-{id}"), &Default::default()).key("fixture")
        })
        .collect::<Vec<_>>();
    for round in 0..3 {
        for count in [1, 2, 4, 8].into_iter().cycle().skip(round).take(4) {
            let dir = tempfile::tempdir()?;
            let mut config = config(&dir, count);
            config.compress_at = usize::MAX;
            let store = Arc::new(Store::open(&config)?);
            let mut jobs = tokio::task::JoinSet::new();
            let start = std::time::Instant::now();
            for key in &keys {
                let store = store.clone();
                let key = key.clone();
                jobs.spawn(async move {
                    let mut timings = Vec::new();
                    for revision in 1..=12 {
                        let snapshot = Snapshot {
                            generation: store.next_generation(),
                            revision,
                            expires_at: now() + 600,
                            records: vec![Record {
                                content: "x".repeat(4096),
                                ..Default::default()
                            }],
                            ..Default::default()
                        };
                        let begin = std::time::Instant::now();
                        let ack = queue(&store, &key, snapshot).await?;
                        let visible = begin.elapsed();
                        assert_eq!(ack.await?, Commit::Committed);
                        timings.push((visible.as_micros(), begin.elapsed().as_micros()));
                    }
                    Ok::<_, anyhow::Error>(timings)
                });
            }
            let mut visible = Vec::new();
            let mut durable = Vec::new();
            while let Some(job) = jobs.join_next().await {
                for (put, ack) in job?? {
                    visible.push(put);
                    durable.push(ack);
                }
            }
            let elapsed = start.elapsed();
            let usage = store.usage();
            assert_eq!(usage.dropped_writes, 0);
            assert_eq!(usage.writer.committed, durable.len() as u64);
            visible.sort_unstable();
            durable.sort_unstable();
            let p95 = (durable.len() * 95).div_ceil(100) - 1;
            let p99 = (durable.len() * 99).div_ceil(100) - 1;
            println!(
                "run={round} shards={count} writes_per_sec={:.1} put95_us={} put99_us={} ack95_us={} ack99_us={} batches={}",
                durable.len() as f64 / elapsed.as_secs_f64(),
                visible[p95],
                visible[p99],
                durable[p95],
                durable[p99],
                usage.writer.batches
            );
            Arc::into_inner(store)
                .ok_or_else(|| anyhow::anyhow!("outstanding reference"))?
                .shutdown()
                .await?;
        }
    }
    Ok(())
}
