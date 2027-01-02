use super::*;
use async_trait::async_trait;
use pansou_core::{Link, Record, cache_key};
use pansou_plugins::{Aipan, HtmlPlugin, PluginError};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::{advance, sleep};

struct Script(AtomicUsize);

struct OutOfOrder(AtomicUsize);

#[async_trait]
impl AsyncPlugin for OutOfOrder {
    fn name(&self) -> &str {
        "race"
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let call = self.0.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            sleep(Duration::from_secs(2)).await;
        }
        ctx.publish(vec![Record {
            unique_id: format!("race-{call}"),
            title: keyword.into(),
            links: vec![Link {
                kind: "quark".into(),
                url: call.to_string(),
                ..Default::default()
            }],
            ..Default::default()
        }])
        .await
    }
}

#[tokio::test(start_paused = true)]
async fn refresh_isolates_late_owner() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let plugin = Arc::new(OutOfOrder(AtomicUsize::new(0)));
    let service = Service::with_plugins(
        Config {
            concurrency: 2,
            cache: Some(dir.path().into()),
            ..config()
        },
        vec![plugin.clone()],
    )?;
    let refresh = || SearchRequest {
        refresh: true,
        ..query()
    };
    let first = service.clone();
    let call = tokio::spawn(async move { first.search(refresh()).await });
    while plugin.0.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    let new = service.search(refresh()).await?;
    let old = call.await??;
    assert_eq!(old.merged_by_type["quark"][0].url, "0");
    assert_eq!(new.merged_by_type["quark"][0].url, "1");
    assert_eq!(
        service.search(query()).await?.merged_by_type["quark"][0].url,
        "1"
    );
    service.shutdown().await
}

#[async_trait]
impl AsyncPlugin for Script {
    fn name(&self) -> &str {
        "script"
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        for (delay, id) in [(2, "A"), (4, "B")] {
            sleep(Duration::from_secs(delay)).await;
            ctx.publish(vec![Record {
                unique_id: format!("script-{id}"),
                title: format!("{keyword} {id}"),
                links: vec![Link {
                    kind: "quark".into(),
                    url: id.to_owned(),
                    ..Default::default()
                }],
                ..Default::default()
            }])
            .await?;
        }
        Ok(())
    }
}
fn query() -> SearchRequest {
    SearchRequest {
        kw: "movie".into(),
        src: "plugin".into(),
        ..Default::default()
    }
}
fn config() -> Config {
    Config {
        cache: None,
        window: Duration::from_secs(4),
        plugin_timeout: Duration::from_secs(10),
        plugin_batch: Duration::ZERO,
        plugin_backfill: true,
        plugin_adaptive: false,
        ..Config::from_env()
    }
}

#[tokio::test]
async fn refresh_fallback_uses_only_the_same_live_account() -> Result<()> {
    struct RetainedSession([u8; 16]);
    #[async_trait]
    impl AsyncPlugin for RetainedSession {
        fn name(&self) -> &str {
            "retained"
        }
        fn retain_on_empty_refresh(&self) -> bool {
            true
        }
        fn cache_scope(&self) -> Option<&[u8; 16]> {
            Some(&self.0)
        }
        async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
            if ctx.ext.contains_key("refresh") {
                return Err(PluginError::Timeout);
            }
            ScriptedSource::new("retained").search(ctx, keyword).await
        }
    }
    let dir = tempfile::tempdir()?;
    let source: Source = Arc::new(RetainedSession([1; 16]));
    let service = Service::with_plugins(
        Config {
            cache: Some(dir.path().into()),
            ..config()
        },
        vec![Arc::new(ScriptedSource::new("fast"))],
    )?;
    for plugins in [vec!["retained".into()], vec![]] {
        let search = |refresh, account| {
            service.prepare_search_with_session(
                SearchRequest {
                    refresh,
                    plugins: plugins.clone(),
                    ..query()
                },
                Some(account),
            )
        };
        let old = search(false, source.clone()).await?.render();
        let refreshed = search(true, source.clone()).await?.render();
        assert_eq!(refreshed.total, old.total);
        assert!(
            refreshed.merged_by_type["quark"]
                .iter()
                .any(|link| link.source == "plugin:retained")
        );
        let other = search(true, Arc::new(RetainedSession([2; 16])))
            .await?
            .render();
        assert!(
            other
                .merged_by_type
                .values()
                .flatten()
                .all(|link| link.source != "plugin:retained")
        );
    }
    service.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn standalone_and_combined_search_share_the_session_batch() -> Result<()> {
    struct IndependentSession(AtomicUsize);

    #[async_trait]
    impl AsyncPlugin for IndependentSession {
        fn name(&self) -> &str {
            "independent"
        }
        fn independent_session_batch(&self) -> bool {
            true
        }
        fn cache_scope(&self) -> Option<&[u8; 16]> {
            Some(&[1; 16])
        }
        async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            sleep(Duration::from_secs(1)).await;
            ctx.publish(vec![Record {
                unique_id: "independent-1".into(),
                title: keyword.into(),
                links: vec![Link {
                    kind: "115".into(),
                    url: "https://115cdn.com/s/fixture".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }])
            .await
        }
    }

    let upstream = Arc::new(IndependentSession(AtomicUsize::new(0)));
    let service = Service::with_plugins(config(), vec![Arc::new(Script(AtomicUsize::new(0)))])?;
    let (single, combined) = tokio::try_join!(
        service.prepare_search_with_session(
            SearchRequest {
                plugins: vec!["independent".into()],
                ..query()
            },
            Some(upstream.clone()),
        ),
        service.prepare_search_with_session(query(), Some(upstream.clone())),
    )?;
    let single = single.render();
    let combined = combined.render();
    assert_eq!(combined.sources["independent"].state, "succeeded");
    assert_eq!(
        combined.merged_by_type["115"][0].source,
        "plugin:independent"
    );
    assert_eq!(
        combined.merged_by_type["115"][0].url,
        single.merged_by_type["115"][0].url
    );
    assert!(combined.merged_by_type.contains_key("quark"));
    assert_eq!(upstream.0.load(Ordering::SeqCst), 1);
    service.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn cached_plugins_do_not_wait_for_a_slow_session_on_repeat_search() -> Result<()> {
    struct SlowSession(AtomicUsize);

    #[async_trait]
    impl AsyncPlugin for SlowSession {
        fn name(&self) -> &str {
            "independent"
        }
        fn independent_session_batch(&self) -> bool {
            true
        }
        fn cache_scope(&self) -> Option<&[u8; 16]> {
            Some(&[2; 16])
        }
        async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
            let call = self.0.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                std::future::pending::<()>().await;
            }
            sleep(Duration::from_secs(5)).await;
            ScriptedSource::new("independent")
                .search(ctx, keyword)
                .await
        }
    }

    let dir = tempfile::tempdir()?;
    let session = Arc::new(SlowSession(AtomicUsize::new(0)));
    let fast = Arc::new(ScriptedSource::new("fast"));
    let service = Service::with_plugins(
        Config {
            cache: Some(dir.path().into()),
            channels: vec![],
            concurrency: 3,
            ..config()
        },
        vec![fast.clone()],
    )?;
    let search = || async {
        let req = serde_json::from_str(r#"{"kw":"仙逆"}"#)?;
        Ok::<_, anyhow::Error>(
            service
                .prepare_search_with_session(req, Some(session.clone()))
                .await?
                .render(),
        )
    };
    let first = search().await?;
    assert_eq!(first.sources["plugin"].state, "succeeded");
    assert_eq!(first.sources["independent"].state, "running");
    assert_eq!(first.total, 1);
    for gap in [2, 3] {
        advance(Duration::from_secs(gap)).await;
        tokio::task::yield_now().await;
        let start = Instant::now();
        let repeat = search().await?;
        assert_eq!(repeat.sources["plugin"].state, "cached");
        assert_eq!(
            start.elapsed(),
            Duration::ZERO,
            "cached result waited for slow session"
        );
        assert_eq!(repeat.total, 1);
        assert_eq!(repeat.sources["independent"].state, "running");
    }
    advance(Duration::from_secs(3)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    for _ in 0..3 {
        let completed = search().await?;
        assert_eq!(completed.total, 1);
        assert_eq!(completed.pending_sources, 0);
        assert_eq!(
            completed.sources["independent"].generation,
            first.sources["independent"].generation
        );
    }
    assert_eq!(session.0.load(Ordering::SeqCst), 1);
    // A standalone search can still retry the session and supply its results
    // to subsequent combined searches.
    let retry = service
        .prepare_search_with_session(
            SearchRequest {
                kw: "仙逆".into(),
                plugins: vec!["independent".into()],
                ..query()
            },
            Some(session.clone()),
        )
        .await?
        .render();
    assert_eq!(retry.pending_sources, 1);
    advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    let completed = search().await?;
    assert_eq!(completed.total, 2);
    assert_eq!(completed.sources["independent"].state, "cached");
    assert_eq!(fast.calls.load(Ordering::SeqCst), 1);
    assert_eq!(session.0.load(Ordering::SeqCst), 2);
    service.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn exhausted_budget_ends_batch_without_caching_partial_results() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut config = Config {
        cache: Some(dir.path().into()),
        ..config()
    };
    config.budget.batch_bytes = 1;
    let plugin = Arc::new(OutOfOrder(AtomicUsize::new(0)));
    let service = Service::with_plugins(config, vec![plugin.clone()])?;
    for _ in 0..2 {
        let response = service.search(query()).await?;
        assert_eq!(response.sources["plugin"].state, "budget_exhausted");
        assert_eq!(response.pending_sources, 0);
        assert_eq!(response.total, 0);
    }
    assert_eq!(plugin.0.load(Ordering::SeqCst), 2);
    assert_eq!(service.resources()["active_batches"], 0);
    service.shutdown().await
}

#[tokio::test]
async fn rejects_unusable_budget_before_opening_cache() {
    let mut config = config();
    config.budget.parser_bytes = 1;
    assert!(Service::with_plugins(config, vec![]).is_err());
}
#[test]
fn deadlines() {
    let s = Duration::from_secs;
    assert_eq!(publish_budget(s(4)), Duration::from_millis(3200));
    assert_eq!(batch_budget(5, 2, s(4), s(0), s(30)), s(13));
    assert_eq!(batch_budget(5, 2, s(4), s(0), s(2)), s(4));
    assert_eq!(batch_budget(5, 2, s(4), s(1), s(2)), s(1));
}
#[test]
fn source_keys_only_include_extensions_used_by_the_batch() -> Result<()> {
    use pansou_core::Ext;
    use serde_json::json;

    let metadata = serde_json::from_str(
        r#"{"referer":"https://web.example","page":2,"request_id":"abc","timestamp":42,
            "refresh":true,"_ctx":{},"_depth":1,"_main_cache_key":"other"}"#,
    )?;
    let title = serde_json::from_str(r#"{"title_en":"Alien"}"#)?;
    let padded = serde_json::from_str(r#"{"title_en":"  Alien  ","referer":"other"}"#)?;
    let other_title = serde_json::from_str(r#"{"title_en":"Aliens"}"#)?;
    let empty = Ext::new();
    for name in ["ikantv", "nyaa", "thepiratebay"] {
        let key = |ext: &Ext| cache_key("plugin", "异形", &[name.into()], ext);
        let base = key(&empty)?;
        assert_eq!(key(&metadata)?, base);
        for value in [
            json!(null),
            json!(1),
            json!(""),
            json!("  "),
            json!(["Alien"]),
        ] {
            let mut invalid = Ext::new();
            invalid.insert("title_en".into(), value);
            assert_eq!(key(&invalid)?, base);
        }
        assert_ne!(key(&serde_json::from_str(r#"{"title_en":"1"}"#)?)?, base);
        assert_ne!(key(&title)?, base);
        assert_ne!(key(&title)?, key(&other_title)?);
        assert_eq!(key(&padded)?, key(&title)?);
    }
    let mixed = |ext| cache_key("plugin", "异形", &["melost".into(), "nyaa".into()], ext);
    assert_ne!(mixed(&empty)?, mixed(&title)?);
    for (kind, name) in [("tg", "nyaa"), ("plugin", "melost")] {
        let key = |ext| cache_key(kind, "异形", &[name.into()], ext);
        assert_eq!(key(&title)?, key(&empty)?);
        assert_eq!(key(&metadata)?, key(&empty)?);
    }
    let account = |scope, ext| {
        cache_key_with_scopes(
            "plugin",
            "异形",
            [("qqpd", "1", Some(scope))].into_iter(),
            ext,
        )
    };
    assert_eq!(account(&[1; 16], &title)?, account(&[1; 16], &empty)?);
    assert_ne!(account(&[1; 16], &title)?, account(&[2; 16], &title)?);
    Ok(())
}
#[tokio::test(start_paused = true)]
async fn coalesces_and_survives_first_disconnect() -> Result<()> {
    let plugin = Arc::new(Script(AtomicUsize::new(0)));
    let service = Service::with_plugins(
        Config {
            plugin_backfill: false,
            ..config()
        },
        vec![plugin.clone()],
    )?;
    let mut calls = Vec::new();
    for id in 0..50 {
        let service = service.clone();
        let mut request = query();
        request.ext.insert("request_id".into(), id.into());
        calls.push(tokio::spawn(async move { service.search(request).await }));
    }
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        service
            .active
            .get(&cache_key(
                "plugin",
                "movie",
                &["script".into()],
                &Default::default()
            )?)
            .lock()
            .await
            .as_ref()
            .map(|f| f.tx.receiver_count()),
        Some(50)
    );
    calls.remove(0).abort();
    for call in calls {
        assert_eq!(call.await??.total, 1);
    }
    assert_eq!(plugin.0.load(Ordering::SeqCst), 1);
    service.shutdown().await
}
#[tokio::test(start_paused = true)]
async fn shared_progress_is_visible_at_each_deadline_and_notifies_only_at_completion() -> Result<()>
{
    let plugin = Arc::new(Script(AtomicUsize::new(0)));
    let service = Service::with_plugins(
        Config {
            plugin_batch: Duration::from_secs(10),
            ..config()
        },
        vec![plugin.clone()],
    )?;
    let first = service.clone();
    let early = tokio::spawn(async move { first.search(query()).await });
    while plugin.0.load(Ordering::Relaxed) == 0 {
        tokio::task::yield_now().await;
    }
    let key = cache_key("plugin", "movie", &["script".into()], &Default::default())?;
    let mut observer = service
        .active
        .get(&key)
        .lock()
        .await
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("inactive search"))?
        .tx
        .subscribe();
    advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    advance(Duration::from_secs(1)).await;
    let late = service.clone();
    let later = tokio::spawn(async move { late.search(query()).await });
    let partial = early.await??;
    assert_eq!((partial.total, partial.pending_sources), (1, 1));
    assert!(!observer.has_changed()?);
    assert_eq!(
        observer.borrow().snapshot.revision,
        partial.snapshot_revision
    );
    let full = later.await??;
    observer.changed().await?;
    assert_eq!(observer.borrow().state, "succeeded");
    assert_eq!((full.total, full.pending_sources), (2, 0));
    assert_eq!(
        full.sources["plugin"].generation,
        partial.sources["plugin"].generation
    );
    assert_eq!(plugin.0.load(Ordering::Relaxed), 1);
    service.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn first_response_backfill_and_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = Config {
        cache: Some(dir.path().to_owned()),
        ..config()
    };
    let plugin = Arc::new(Script(AtomicUsize::new(0)));
    let service = Service::with_plugins(config.clone(), vec![plugin.clone()])?;
    let first = service.search(query()).await?;
    assert_eq!(first.total, 1);
    assert_eq!(first.pending_sources, 1);
    advance(Duration::from_secs(3)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let full = service.search(query()).await?;
    assert_eq!(full.total, 2);
    assert!(full.snapshot_revision > first.snapshot_revision);
    service.shutdown().await?;
    let service = Service::with_plugins(config, vec![plugin.clone()])?;
    let restored = service.search(query()).await?;
    assert_eq!(restored.total, 2);
    assert_eq!(restored.sources["plugin"].state, "cached");
    assert_eq!(restored.snapshot_revision, full.snapshot_revision);
    assert_eq!(plugin.0.load(Ordering::SeqCst), 1);
    let refresh = service
        .search(SearchRequest {
            refresh: true,
            ..query()
        })
        .await?;
    assert!(refresh.sources["plugin"].generation > restored.sources["plugin"].generation);
    assert_eq!(plugin.0.load(Ordering::SeqCst), 2);
    service.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn tg_search_defers_probes_and_failures_trigger_confirmation() -> Result<()> {
    use pansou_net::Probe::*;
    let gate = Arc::new(Gate::default());
    let cancel = CancellationToken::new();
    let monitor = gate.clone();
    let token = cancel.clone();
    let task = tokio::spawn(async move {
        let mut replies = [Response(302), Deferred, Timeout, Response(302)].into_iter();
        monitor
            .monitor(token, || {
                std::future::ready(replies.next().unwrap_or(Response(500)))
            })
            .await;
    });
    let tick = |seconds| async move {
        advance(Duration::from_secs(seconds)).await;
        tokio::task::yield_now().await;
    };
    tokio::task::yield_now().await;
    let stale = Instant::now();
    tick(250).await;
    gate.observe_search(Instant::now(), Response(429));
    gate.record(stale, Timeout);
    tick(51).await;
    assert!(gate.health().reason.contains("429"));
    gate.observe_search(Instant::now(), TransportError);
    tick(4).await;
    assert!(!gate.closed());
    gate.observe_search(Instant::now(), TransportError);
    tokio::task::yield_now().await;
    assert!(!gate.closed());
    tick(3).await;
    assert!(gate.closed());
    tick(60).await;
    assert!(!gate.closed());
    assert!(gate.health().reason.contains("302"));
    cancel.cancel();
    task.await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn tg_probe_schedule_and_recovery() -> Result<()> {
    use pansou_net::Probe::*;
    let gate = Arc::new(Gate::default());
    let cancel = CancellationToken::new();
    let monitor = gate.clone();
    let token = cancel.clone();
    let initial = gate.health();
    assert!(initial.reachable);
    assert_eq!(initial.checked_seconds_ago, None);
    assert_eq!(initial.required_failures, 2);
    let task = tokio::spawn(async move {
        let mut outcomes = [
            Timeout,
            TransportError,
            Response(405),
            Timeout,
            Deferred,
            Response(403),
        ]
        .into_iter();
        monitor
            .monitor(token, || {
                std::future::ready(outcomes.next().unwrap_or(Response(500)))
            })
            .await;
    });
    let tick = |seconds| async move {
        advance(Duration::from_secs(seconds)).await;
        tokio::task::yield_now().await;
    };
    tokio::task::yield_now().await;
    assert_eq!(gate.health().fail_streak, 1);
    tick(2).await;
    assert!(!gate.closed());
    tick(1).await;
    assert!(gate.closed());
    assert_eq!(gate.health().fail_streak, 2);
    tick(59).await;
    assert!(gate.closed());
    tick(1).await;
    assert!(gate.health().reason.contains("405"));
    assert!(!gate.closed());
    tick(299).await;
    assert_eq!(gate.health().fail_streak, 0);
    tick(1).await;
    assert_eq!(gate.health().fail_streak, 1);
    tick(3).await;
    assert_eq!(gate.health().checked_seconds_ago, Some(3));
    assert!(!gate.closed());
    tick(3).await;
    assert_eq!(gate.health().fail_streak, 0);
    assert!(gate.health().reason.contains("403"));
    cancel.cancel();
    task.await?;
    Ok(())
}

#[tokio::test]
async fn closed_tg_preserves_cache_and_plugin_results() -> Result<()> {
    use pansou_net::Probe;
    let dir = tempfile::tempdir()?;
    let config = Config {
        channels: vec!["first".into(), "second".into()],
        cache: Some(dir.path().into()),
        ..config()
    };
    let service = Service::with_plugins(config.clone(), vec![])?;
    let key = |kw| cache_key("tg", kw, &config.channels, &Default::default());
    let cached = Arc::new(Snapshot {
        generation: 7,
        revision: 3,
        expires_at: Store::expiry(Duration::from_secs(600)),
        ..Default::default()
    });
    let Write::Queued(ack) = service.store.put(key("saved")?, cached.clone()).await? else {
        anyhow::bail!("seed snapshot was not queued")
    };
    service.shutdown().await?;
    assert_eq!(ack.await?, pansou_cache::Commit::Committed);
    let plugin = Arc::new(OutOfOrder(AtomicUsize::new(1)));
    let service = Service::with_plugins(config.clone(), vec![plugin.clone()])?;
    service.tg_gate.record(Instant::now(), Probe::Timeout);
    service
        .tg_gate
        .record(Instant::now(), Probe::TransportError);
    let request = |kw: &str, refresh| SearchRequest {
        kw: kw.into(),
        src: "tg".into(),
        refresh,
        ..Default::default()
    };
    let owners = service
        .owners
        .try_acquire_many(config.budget.max_batches as u32)?;
    let hit = service.search(request("saved", false)).await?;
    assert_eq!(hit.sources["tg"].state, "cached");
    assert_eq!(hit.snapshot_revision, 3);
    for req in [request("saved", true), request("movie", false)] {
        let skipped = service.search(req).await?;
        assert_eq!(skipped.sources["tg"].state, "unreachable");
        assert_eq!(skipped.sources["tg"].generation, 0);
        assert_eq!((skipped.total, skipped.pending_sources), (0, 0));
    }
    drop(owners);
    let mixed = service
        .search(SearchRequest {
            src: "all".into(),
            ..query()
        })
        .await?;
    assert_eq!(mixed.sources["tg"].state, "unreachable");
    assert_eq!(mixed.sources["plugin"].state, "succeeded");
    assert_eq!(mixed.total, 1);
    assert_eq!(plugin.0.load(Ordering::SeqCst), 2);
    assert!(service.store.get(&key("movie")?).await?.is_none());
    assert_eq!(service.store.get(&key("saved")?).await?, Some(cached));
    service.tg_gate.record(Instant::now(), Probe::Response(404));
    let resumed = service
        .subscribe(
            "tg",
            config
                .channels
                .iter()
                .map(|name| (name.as_str(), "1", None)),
            &request("movie", false),
            &SearchAdmission::new(false),
            SearchCache::Shared,
            || vec![plugin.clone()],
        )
        .await?;
    assert_eq!(
        Service::read_subscription(resumed, true)
            .await
            .map(|p| p.state),
        Some("succeeded")
    );
    assert_eq!(plugin.0.load(Ordering::SeqCst), 3);
    let liveness = service.liveness();
    assert_eq!(liveness.channel_total, 1);
    assert_eq!(liveness.plugin_total, 1);
    service.shutdown().await
}

#[tokio::test]
async fn changed_rule_skips_old_disk_snapshot_and_rollback_reuses_it() -> Result<()> {
    struct Version(&'static str);
    #[async_trait]
    impl AsyncPlugin for Version {
        fn name(&self) -> &str {
            "fixture"
        }
        fn cache_version(&self) -> &str {
            self.0
        }
        async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
            ctx.publish(vec![Record {
                unique_id: "fixture-1".into(),
                title: keyword.into(),
                links: vec![Link {
                    kind: "quark".into(),
                    url: self.0.into(),
                    ..Default::default()
                }],
                ..Default::default()
            }])
            .await
        }
    }
    let dir = tempfile::tempdir()?;
    let config = Config {
        cache: Some(dir.path().into()),
        ..config()
    };
    for (version, state) in [
        ("first", "succeeded"),
        ("second", "succeeded"),
        ("first", "cached"),
    ] {
        let service = Service::with_plugins(config.clone(), vec![Arc::new(Version(version))])?;
        let result = service.search(query()).await?;
        assert_eq!(result.sources["plugin"].state, state);
        assert_eq!(result.merged_by_type["quark"][0].url, version);
        service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn reload_is_atomic_and_retains_inflight_and_native_sources() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let duoduo = pansou_plugins::builtin_rule("duoduo").ok_or(PluginError::Invalid)?;
    let kkv = pansou_plugins::builtin_rule("kkv").ok_or(PluginError::Invalid)?;
    let service = Service::with_plugins(
        config(),
        vec![
            Arc::new(HtmlPlugin::builtin("duoduo")?),
            Arc::new(HtmlPlugin::builtin("kkv")?),
            Arc::new(Aipan::default()),
        ],
    )?;
    let snapshot = || {
        service
            .plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    };
    let before = snapshot();
    let first = dir.path().join("duoduo.toml");
    let second = dir.path().join("kkv.toml");
    std::fs::write(
        &first,
        duoduo.replace("max_details = 50", "max_details = 49"),
    )?;
    assert!(service.reload_rules(dir.path()).await.is_err());
    for invalid in [
        kkv.replace(".entry-content", ".missing"),
        " ".repeat(65537),
        "invalid".to_owned(),
    ] {
        std::fs::write(&second, invalid)?;
        assert!(service.reload_rules(dir.path()).await.is_err());
        for (a, b) in before.iter().zip(snapshot()) {
            assert!(Arc::ptr_eq(a, &b));
        }
    }
    std::fs::write(&second, kkv.replace("max_details = 10", "max_details = 9"))?;
    assert_eq!(service.reload_rules(dir.path()).await?, 2);
    let after = snapshot();
    for i in 0..2 {
        assert_ne!(before[i].cache_version(), after[i].cache_version());
    }
    assert!(Arc::ptr_eq(&before[2], &after[2]));
    std::fs::write(first, duoduo)?;
    std::fs::write(second, kkv)?;
    service.reload_rules(dir.path()).await?;
    for (a, b) in before.iter().zip(snapshot()) {
        assert_eq!(a.cache_version(), b.cache_version());
    }
    service.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn session_switch_isolates_cached_and_inflight_searches() -> Result<()> {
    struct Session {
        scope: [u8; 16],
        url: &'static str,
        calls: AtomicUsize,
        refresh_started: tokio::sync::Notify,
        finish_refresh: tokio::sync::Notify,
    }

    #[async_trait]
    impl AsyncPlugin for Session {
        fn name(&self) -> &str {
            "account"
        }
        fn cache_scope(&self) -> Option<&[u8; 16]> {
            Some(&self.scope)
        }
        async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
            if self.calls.fetch_add(1, Ordering::Relaxed) == 1 {
                self.refresh_started.notify_one();
                self.finish_refresh.notified().await;
            }
            ctx.publish(vec![Record {
                unique_id: "account-1".into(),
                title: keyword.into(),
                links: vec![Link {
                    kind: "quark".into(),
                    url: self.url.into(),
                    ..Default::default()
                }],
                ..Default::default()
            }])
            .await
        }
    }

    let session = |generation, url| {
        Arc::new(Session {
            scope: [generation; 16],
            url,
            calls: AtomicUsize::new(0),
            refresh_started: tokio::sync::Notify::new(),
            finish_refresh: tokio::sync::Notify::new(),
        })
    };
    let old = session(1, "old");
    let next = session(2, "new");
    let dir = tempfile::tempdir()?;
    let config = Config {
        cache: Some(dir.path().into()),
        concurrency: 2,
        ..config()
    };
    let service = Service::with_plugins(config.clone(), vec![old.clone()])?;
    let assert_result = |result: SearchResponse, url, state| {
        assert_eq!(result.sources["plugin"].state, state);
        assert_eq!(result.merged_by_type["quark"][0].url, url);
    };
    assert_result(service.search(query()).await?, "old", "succeeded");
    let cached = service.search(query()).await?;
    let old_generation = cached.sources["plugin"].generation;
    assert_result(cached, "old", "cached");

    let original = service.clone();
    let pending = tokio::spawn(async move {
        original
            .search(SearchRequest {
                refresh: true,
                ..query()
            })
            .await
    });
    old.refresh_started.notified().await;
    service
        .replace_plugin_session(old.scope, next.clone())
        .await?;
    assert!(
        service
            .replace_plugin_session(old.scope, session(3, "stale"))
            .await
            .is_err()
    );
    assert_result(service.search(query()).await?, "new", "succeeded");
    old.finish_refresh.notify_one();
    assert_result(pending.await??, "old", "succeeded");
    let cached = service.search(query()).await?;
    assert_ne!(cached.sources["plugin"].generation, old_generation);
    assert_result(cached, "new", "cached");
    service.shutdown().await?;

    let restarted = Service::with_plugins(config, vec![next.clone()])?;
    assert_result(restarted.search(query()).await?, "new", "cached");
    assert_eq!(next.calls.load(Ordering::Relaxed), 1);
    restarted.shutdown().await
}

struct ScriptedSource {
    name: &'static str,
    scope: Option<[u8; 16]>,
    calls: AtomicUsize,
    fail_first: bool,
    independent: bool,
    empty: bool,
    resume: tokio::sync::Notify,
}

impl ScriptedSource {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            scope: None,
            calls: AtomicUsize::new(0),
            fail_first: false,
            independent: false,
            empty: false,
            resume: tokio::sync::Notify::new(),
        }
    }
}

#[async_trait]
impl AsyncPlugin for ScriptedSource {
    fn cache_scope(&self) -> Option<&[u8; 16]> {
        self.scope.as_ref()
    }
    fn independent_details(&self) -> bool {
        self.independent
    }
    fn name(&self) -> &str {
        self.name
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.empty {
            return Ok(());
        }
        if self.fail_first && call > 0 {
            self.resume.notified().await;
        }
        ctx.publish(vec![Record {
            title: keyword.into(),
            unique_id: format!("{}-item", self.name),
            links: vec![Link {
                kind: "quark".into(),
                url: format!("{}-{call}", self.name),
                ..Default::default()
            }],
            ..Default::default()
        }])
        .await?;
        if self.fail_first && call == 0 {
            return Err(PluginError::Timeout);
        }
        Ok(())
    }
}

#[tokio::test]
async fn mixed_search_restores_only_public_plugins_when_capacity_is_exhausted() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = Config {
        cache: Some(dir.path().into()),
        search_admission_wait: Duration::ZERO,
        ..config()
    };
    let public = Arc::new(ScriptedSource::new("public"));
    let account = Arc::new(ScriptedSource {
        scope: Some([1; 16]),
        ..ScriptedSource::new("account")
    });
    let service = Service::with_plugins(config.clone(), vec![public.clone()])?;
    let first = service
        .prepare_search_with_session(query(), Some(account.clone()))
        .await?
        .render();
    assert_eq!(first.total, 2);
    service.shutdown().await?;

    let service = Service::with_plugins(config, vec![public.clone()])?;
    let busy = service
        .owners
        .try_acquire_many(service.config.budget.max_batches as u32)?;
    let mut web_query = query();
    web_query.ext = serde_json::from_str(r#"{"referer":"web","request_id":2,"title_en":"Other"}"#)?;
    let restored = service
        .prepare_search_with_session(web_query, Some(account.clone()))
        .await?
        .render();
    assert_eq!(restored.sources["plugin"].state, "cached");
    assert_eq!(restored.sources["account"].state, "overloaded");
    assert_eq!(restored.total, 1);
    assert_eq!(restored.merged_by_type["quark"][0].source, "plugin:public");
    let shared = service.search(query()).await?;
    assert_eq!(shared.total, 1);
    assert_eq!(
        shared.sources["plugin"].generation,
        first.sources["plugin"].generation
    );
    assert_eq!(public.calls.load(Ordering::SeqCst), 1);
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    drop(busy);
    service.shutdown().await
}

#[tokio::test]
async fn partial_cache_discards_whole_failed_pages_before_picking_winners() -> Result<()> {
    struct Pages(&'static str);
    #[async_trait]
    impl AsyncPlugin for Pages {
        fn name(&self) -> &str {
            self.0
        }

        async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
            for page in 0..2 {
                let rows = (0..3)
                    .map(|row| Record {
                        unique_id: format!("item-{page}-{row}"),
                        title: keyword.into(),
                        content: if self.0 == "failed" {
                            "richer".into()
                        } else {
                            String::new()
                        },
                        links: vec![Link {
                            url: format!("{}-{page}-{row}", self.0),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                    .collect();
                ctx.publish(rows).await?;
                tokio::task::yield_now().await;
            }
            if self.0 == "failed" {
                return Err(PluginError::Timeout);
            }
            Ok(())
        }
    }
    let dir = tempfile::tempdir()?;
    let service = Service::with_plugins(
        Config {
            cache: Some(dir.path().into()),
            ..config()
        },
        vec![Arc::new(Pages("valid")), Arc::new(Pages("failed"))],
    )?;
    assert_eq!(
        service.search(query()).await?.sources["plugin"].state,
        "partial"
    );
    let key = cache_key(
        "plugin",
        "movie",
        &["valid".into(), "failed".into()],
        &Default::default(),
    )?;
    let cached = service
        .store
        .get(&key)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing verified pages"))?;
    assert_eq!(cached.missing, ["failed"]);
    assert_eq!(cached.records.len(), 6);
    for (index, row) in cached.records.iter().enumerate() {
        assert_eq!(
            row.links[0].url,
            format!("valid-{}-{}", index / 3, index % 3)
        );
    }
    service.shutdown().await
}

#[tokio::test]
async fn partial_snapshot_is_stable_across_restart_and_concurrent_reads_until_refresh() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let config = Config {
        cache: Some(dir.path().into()),
        ..config()
    };
    let a = Arc::new(ScriptedSource::new("a"));
    let b = Arc::new(ScriptedSource {
        fail_first: true,
        ..ScriptedSource::new("b")
    });
    let plugins: Vec<Source> = vec![a.clone(), b.clone()];
    let key = cache_key(
        "plugin",
        "movie",
        &["a".into(), "b".into()],
        &Default::default(),
    )?;
    let service = Service::with_plugins(config.clone(), plugins.clone())?;
    let first = service.search(query()).await?;
    assert_eq!(first.sources["plugin"].state, "partial");
    let partial = service
        .store
        .get(&key)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing partial"))?;
    assert_eq!(partial.missing, ["b"]);
    assert_eq!(first.total, 1);
    assert_eq!(first.snapshot_revision, partial.revision);
    assert_eq!(partial.records.len(), 1);
    assert_eq!(partial.records[0].unique_id, "a-item");
    let searched_at = &partial.records[0].datetime;
    assert!(!searched_at.is_empty());
    assert_eq!(&first.merged_by_type["quark"][0].datetime, searched_at);
    service.shutdown().await?;
    let service = Service::with_plugins(config, plugins)?;
    let restored = service.search(query()).await?;
    assert_eq!(restored.sources["plugin"].generation, partial.generation);
    assert_eq!(restored.total, 1);
    assert_eq!(restored.sources["plugin"].state, "partial");
    assert_eq!(&restored.merged_by_type["quark"][0].datetime, searched_at);
    assert_eq!(b.calls.load(Ordering::SeqCst), 1);
    let mut requests = JoinSet::new();
    for _ in 0..50 {
        let service = service.clone();
        requests.spawn(async move { service.search(query()).await });
    }
    while let Some(result) = requests.join_next().await {
        let response = result??;
        assert_eq!(response.sources["plugin"].state, "partial");
        assert_eq!(response.total, 1);
        assert_eq!(response.merged_by_type["quark"][0].url, "a-0");
    }
    assert_eq!(a.calls.load(Ordering::SeqCst), 1);
    assert_eq!(b.calls.load(Ordering::SeqCst), 1);
    assert_eq!(service.resources()["active_batches"], 0);
    b.resume.notify_one();
    let refreshed = service
        .search(SearchRequest {
            refresh: true,
            ..query()
        })
        .await?;
    assert_eq!(refreshed.total, 2);
    assert!(refreshed.sources["plugin"].generation > partial.generation);
    let cached = service.search(query()).await?;
    assert_eq!(cached.total, 2);
    assert_eq!(
        cached.sources["plugin"].generation,
        refreshed.sources["plugin"].generation
    );
    assert_eq!(a.calls.load(Ordering::SeqCst), 2);
    assert_eq!(b.calls.load(Ordering::SeqCst), 2);
    service.shutdown().await
}

#[tokio::test]
async fn empty_plugin_success_is_not_negative_cached() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = Arc::new(ScriptedSource {
        empty: true,
        ..ScriptedSource::new("empty")
    });
    let service = Service::with_plugins(
        Config {
            cache: Some(dir.path().into()),
            ..config()
        },
        vec![source.clone()],
    )?;
    for _ in 0..2 {
        let response = service.search(query()).await?;
        assert_eq!(response.total, 0);
        assert_eq!(response.sources["plugin"].state, "succeeded");
    }
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    service.shutdown().await
}

#[test]
fn historical_dispatch_uses_go_percentiles_and_promotes_missed_sources() {
    let mut sources: Vec<Source> = vec![
        Arc::new(ScriptedSource::new("slow")),
        Arc::new(ScriptedSource::new("fast")),
    ];
    let mut timing = timing::Timing::new(&config(), &sources, None);
    let s = Duration::from_secs;
    assert_eq!(timing.plan(&mut sources, true), s(4));
    timing.observe("slow", Some(s(7)), false);
    timing.observe("fast", Some(s(1)), false);
    timing.observe("fast", Some(s(3)), false);
    assert_eq!(timing.plan(&mut sources, false), s(3));
    assert_eq!(sources[0].name(), "slow");
    timing.plan(&mut sources, true);
    assert_eq!(sources[0].name(), "fast");
    for _ in 0..2 {
        timing.observe("slow", None, true);
    }
    timing.plan(&mut sources, true);
    assert_eq!(sources[0].name(), "slow");
}

#[tokio::test(start_paused = true)]
async fn adaptive_dispatch_grows_on_complete_batches_and_restores_after_shutdown() -> Result<()> {
    struct Timed(String);
    #[async_trait]
    impl AsyncPlugin for Timed {
        fn name(&self) -> &str {
            &self.0
        }
        async fn search(&self, _: &SearchContext, _: &str) -> Result<(), PluginError> {
            sleep(Duration::from_millis(100)).await;
            Ok(())
        }
    }

    let dir = tempfile::tempdir()?;
    let config = Config {
        cache: Some(dir.path().into()),
        concurrency: 16,
        outbound: 12,
        plugin_adaptive: true,
        ..config()
    };
    let plugins: Vec<Source> = (0..10)
        .map(|i| Arc::new(Timed(format!("s{i}"))) as Source)
        .collect();
    let service = Service::with_plugins(config.clone(), plugins.clone())?;
    let start = Instant::now();
    let response = service.search(query()).await?;
    assert_eq!(response.sources["plugin"].state, "succeeded");
    assert_eq!(start.elapsed(), Duration::from_millis(200));
    assert_eq!(service.resources()["plugin_adaptive"]["suggested_limit"], 9);
    service.shutdown().await?;

    let service = Service::with_plugins(config.clone(), plugins.clone())?;
    let report = &service.resources()["plugin_adaptive"];
    assert_eq!(report["restored"], true);
    assert_eq!(report["suggested_limit"], 9);
    assert_eq!(report["floor_ms"], 100);
    service.shutdown().await?;

    let config = Config {
        outbound: 4,
        ..config
    };
    let service = Service::with_plugins(config, plugins)?;
    let report = &service.resources()["plugin_adaptive"];
    assert_eq!(report["restored"], false);
    assert_eq!(report["suggested_limit"], 4);
    service.shutdown().await
}

#[test]
fn adaptive_shadow_observes_saturation_without_changing_dispatch_limit() {
    let parts = (0..10)
        .map(|_| Arc::new(ScriptedSource::new("test")) as Source)
        .collect::<Vec<_>>();
    let config = Config {
        concurrency: 16,
        outbound: 12,
        ..config()
    };
    let mut timing = timing::Timing::new(&config, &parts, None);
    let adaptive = &mut timing.adaptive;
    let samples = || Some(vec![Duration::from_millis(100); 10]);
    adaptive.observe(samples(), 10, 0, false, false);
    assert_eq!(adaptive.report()["suggested_limit"], 9);
    assert_eq!(adaptive.limit(), 12);
    adaptive.observe(samples(), 10, 0, true, false);
    assert_eq!(adaptive.report()["suggested_limit"], 9);
    adaptive.observe(samples(), 12, 2, true, true);
    assert_eq!(adaptive.report()["suggested_limit"], 8);
    adaptive.observe(Some(vec![Duration::from_millis(10)]), 10, 0, false, false);
    assert_eq!(adaptive.report()["floor_ms"], 100);
    assert_eq!(adaptive.report()["undispatched"], 2);
}

#[tokio::test]
async fn saturated_owner_pool_preserves_the_other_branch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = Service::with_plugins(
        Config {
            cache: Some(dir.path().into()),
            channels: vec!["news".into()],
            ..config()
        },
        vec![Arc::new(ScriptedSource::new("p"))],
    )?;
    let key = cache_key("tg", "movie", &["news".into()], &Default::default())?;
    let saved = Snapshot {
        expires_at: Store::expiry(Duration::from_secs(60)),
        generation: service.store.next_generation(),
        records: vec![Record {
            channel: "news".into(),
            title: "movie".into(),
            links: vec![Link {
                kind: "quark".into(),
                url: "a".into(),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    service.store.put(key, Arc::new(saved)).await?;
    let permits = service
        .owners
        .clone()
        .acquire_many_owned(service.config.budget.max_batches as u32)
        .await?;
    assert!(service.search(query()).await.is_err());
    let response = service
        .search(SearchRequest {
            src: "all".into(),
            ..query()
        })
        .await?;
    assert_eq!(response.sources["tg"].state, "cached");
    assert_eq!(response.sources["plugin"].state, "overloaded");
    assert_eq!(response.total, 1);
    drop(permits);
    service.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn last_slot_can_serve_both_branches_of_one_cold_search() -> Result<()> {
    // Let Telegram connect but keep it busy past the first response.
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut settings = Config {
        channels: vec!["news".into()],
        search_admission_wait: Duration::ZERO,
        tg_timeout: Duration::from_secs(10),
        tg_backfill: true,
        ..config()
    };
    settings.budget.max_batches = 1;
    let service = Service::with_plugins_and_proxy(
        settings,
        vec![Arc::new(ScriptedSource::new("public"))],
        ProxyConfig::new(format!("http://{}", proxy.local_addr()?), String::new()),
    )?;
    let account = Arc::new(ScriptedSource {
        scope: Some([2; 16]),
        ..ScriptedSource::new("account")
    });
    let result = service
        .prepare_search_with_session(
            SearchRequest {
                src: "all".into(),
                ..query()
            },
            Some(account),
        )
        .await?
        .render();
    assert_eq!(result.sources["tg"].state, "running");
    assert_eq!(result.sources["plugin"].state, "succeeded");
    assert_eq!(result.sources["account"].state, "succeeded");
    assert_eq!(result.total, 2);
    assert_eq!(service.resources()["active_batches"], 1);
    let other = SearchRequest {
        kw: "other".into(),
        ..query()
    };
    assert!(service.search(other).await.is_err());
    service.shutdown().await
}

#[tokio::test]
async fn branches_sharing_one_slot_share_its_byte_limit_until_completion() -> Result<()> {
    let mut settings = config();
    settings.budget.max_batches = 1;
    settings.budget.batch_bytes = 2048;
    let service = Service::with_plugins(settings, vec![Arc::new(ScriptedSource::new("public"))])?;
    let account = Arc::new(ScriptedSource {
        scope: Some([1; 16]),
        ..ScriptedSource::new("account")
    });
    // Each source uses the keyword as its title. Either record fits, but not both.
    let result = service
        .prepare_search_with_session(
            SearchRequest {
                kw: "x".repeat(1024),
                ..query()
            },
            Some(account),
        )
        .await?
        .render();
    let mut states = [
        result.sources["plugin"].state,
        result.sources["account"].state,
    ];
    states.sort_unstable();
    assert_eq!(states, ["budget_exhausted", "succeeded"]);
    assert_eq!(result.total, 1);
    assert_eq!(service.resources()["active_batches"], 0);
    assert_eq!(service.search(query()).await?.total, 1);
    service.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn cold_search_admission_waits_and_coalesces_by_key() -> Result<()> {
    let mut settings = config();
    settings.budget.max_batches = 1;
    settings.search_admission_wait = Duration::from_millis(750);
    let plugin = Arc::new(OutOfOrder(AtomicUsize::new(1)));
    let service = Service::with_plugins(settings, vec![plugin.clone()])?;
    let busy = service.owners.try_acquire()?;
    let search = async {
        let (first, second) = tokio::try_join!(service.search(query()), service.search(query()))?;
        assert_eq!(
            first.sources["plugin"].generation,
            second.sources["plugin"].generation
        );
        assert_eq!((first.total, second.total), (1, 1));
        Ok::<_, anyhow::Error>(())
    };
    let release = async {
        sleep(Duration::from_millis(100)).await;
        assert_eq!(service.resources()["admission_waiters"], 1);
        assert_eq!(plugin.0.load(Ordering::SeqCst), 1);
        drop(busy);
    };
    tokio::join!(search, release).0?;
    assert_eq!(plugin.0.load(Ordering::SeqCst), 2);
    assert_eq!(service.resources()["admission_waiters"], 0);
    service.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn admission_rejects_full_queue_and_respects_timeouts() -> Result<()> {
    let service = Service::with_plugins(
        Config {
            search_admission_wait: Duration::from_millis(750),
            search_admission_max_waiters: 3,
            ..config()
        },
        vec![Arc::new(OutOfOrder(AtomicUsize::new(1)))],
    )?;
    let busy = service
        .owners
        .try_acquire_many(service.config.budget.max_batches as u32)?;
    let queued = service.admission_waiters.try_acquire_many(3)?;
    assert_eq!(service.resources()["admission_max_waiters"], 3);
    assert_eq!(service.resources()["admission_waiters"], 3);
    let start = Instant::now();
    assert!(service.search(query()).await.is_err());
    assert_eq!(start.elapsed(), Duration::ZERO);
    drop(queued);
    let (first, second) = tokio::join!(service.search(query()), service.search(query()));
    assert!(first.is_err() && second.is_err());
    assert_eq!(start.elapsed(), Duration::from_millis(750));
    assert_eq!(service.resources()["admission_waiters"], 0);
    drop(busy);
    assert_eq!(service.search(query()).await?.total, 1);
    service.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn slow_tg_batches_leave_source_permits_for_plugins() -> Result<()> {
    let service = Service::with_plugins(
        Config {
            concurrency: 2,
            outbound: 2, // One request at a time to t.me, across all keywords.
            tg_backfill: true,
            ..config()
        },
        vec![Arc::new(OutOfOrder(AtomicUsize::new(1)))],
    )?;
    let channel = Arc::new(Script(AtomicUsize::new(0)));
    for word in ["first", "second"] {
        service
            .subscribe(
                "tg",
                std::iter::once((channel.name(), "1", None)),
                &SearchRequest {
                    kw: word.into(),
                    ..query()
                },
                &SearchAdmission::new(false),
                SearchCache::Shared,
                || vec![channel.clone()],
            )
            .await?;
    }
    sleep(Duration::from_millis(1)).await;
    assert_eq!(channel.0.load(Ordering::SeqCst), 1);
    let start = Instant::now();
    assert_eq!(service.search(query()).await?.total, 1);
    assert_eq!(start.elapsed(), Duration::ZERO);
    service.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn dispatch_only_starts_granted_work_and_large_conc_cannot_shorten_the_budget() -> Result<()>
{
    let plugins: Vec<_> = ["a", "b", "c", "d", "e"]
        .into_iter()
        .map(|name| {
            let plugin = Arc::new(ScriptedSource {
                fail_first: true,
                ..ScriptedSource::new(name)
            });
            plugin.calls.store(1, Ordering::SeqCst);
            plugin
        })
        .collect();
    let service = Service::with_plugins(
        Config {
            concurrency: 2,
            outbound: 4,
            plugin_timeout: Duration::from_secs(30),
            ..config()
        },
        plugins.iter().map(|p| p.clone() as Source).collect(),
    )?;
    let key = cache_key(
        "plugin",
        "movie",
        &service.plugin_names,
        &Default::default(),
    )?;
    let start = Instant::now();
    let handle = service.clone();
    let task = tokio::spawn(async move {
        handle
            .search(SearchRequest {
                conc: 100,
                ..query()
            })
            .await
    });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        plugins
            .iter()
            .map(|p| p.calls.load(Ordering::SeqCst))
            .collect::<Vec<_>>(),
        [2, 2, 1, 1, 1]
    );
    let deadline = service
        .active
        .get(&key)
        .lock()
        .await
        .as_ref()
        .map(|f| f.batch_deadline);
    assert_eq!(deadline, Some(start + Duration::from_secs(13)));
    for source in plugins {
        source.resume.notify_one();
    }
    assert_eq!(task.await??.total, 5);
    assert_eq!(service.logical.available_permits(), 2);
    service.shutdown().await
}

#[tokio::test]
async fn a_late_detail_timeout_preserves_verified_publications_only_when_opted_in() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = Arc::new(ScriptedSource {
        fail_first: true,
        independent: true,
        ..ScriptedSource::new("details")
    });
    let service = Service::with_plugins(
        Config {
            cache: Some(dir.path().into()),
            ..config()
        },
        vec![source.clone()],
    )?;
    let first = service.search(query()).await?;
    assert_eq!(first.sources["plugin"].state, "partial");
    let hit = service.search(query()).await?;
    assert_eq!(hit.sources["plugin"].state, "partial");
    assert_eq!(first.snapshot_revision, hit.snapshot_revision);
    assert_eq!(hit.merged_by_type["quark"][0].url, "details-0");
    assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    service.shutdown().await
}

#[tokio::test]
async fn readers_use_the_last_valid_snapshot_while_a_refresh_is_blocked() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = Config {
        cache: Some(dir.path().into()),
        ..config()
    };
    let source = Arc::new(ScriptedSource::new("catalog"));
    let service = Service::with_plugins(config.clone(), vec![source])?;
    let saved = service.search(query()).await?;
    service.shutdown().await?;

    // Start with L2 only. Block the refresh until every regular reader has
    // consumed the old version, then verify the new one survives a restart.
    let source = Arc::new(ScriptedSource {
        calls: AtomicUsize::new(1),
        fail_first: true,
        ..ScriptedSource::new("catalog")
    });
    let service = Service::with_plugins(config.clone(), vec![source.clone()])?;
    let writer = service.clone();
    let refresh = tokio::spawn(async move {
        writer
            .search(SearchRequest {
                refresh: true,
                ..query()
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while source.calls.load(Ordering::SeqCst) == 1 {
            tokio::task::yield_now().await;
        }
        for _ in 0..2 {
            let hit = service.search(query()).await?;
            assert_eq!(hit.sources["plugin"].state, "cached");
            assert_eq!(
                hit.sources["plugin"].generation,
                saved.sources["plugin"].generation
            );
            assert_eq!(hit.merged_by_type["quark"][0].url, "catalog-0");
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    source.resume.notify_one();
    let updated = refresh.await??;
    assert!(updated.sources["plugin"].generation > saved.sources["plugin"].generation);
    assert_eq!(updated.merged_by_type["quark"][0].url, "catalog-1");
    service.shutdown().await?;
    let service = Service::with_plugins(config, vec![source.clone()])?;
    let restored = service.search(query()).await?;
    assert_eq!(
        restored.sources["plugin"].generation,
        updated.sources["plugin"].generation
    );
    assert_eq!(restored.merged_by_type["quark"][0].url, "catalog-1");
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    service.shutdown().await
}
