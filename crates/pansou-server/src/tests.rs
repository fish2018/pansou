use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use pansou_net::ProxyConfig;
use pansou_plugins::Aipan;
use std::time::Duration;
use tower::ServiceExt;

#[tokio::test]
async fn http_contract_and_single_permit() -> Result<()> {
    let upstream = Router::new()
        .route(
            "/api/movies/search",
            get(|| async {
                Json(json!({"movies":[{"id":"a","title":"Demo"},{"id":"a","title":"Demo"}]}))
            }),
        )
        .route(
            "/api/movies/detail/a",
            get(|| async {
                Json(json!({
                    "title":"Demo 4K", "year":null, "imdbRating":null,
                    "panLinks":[
                        {"url":"https://pan.baidu.com/s/test?pwd=Ab12"},
                        {"url":"https://pan.quark.cn/s/share"}
                    ]
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await });
    let dir = tempfile::tempdir()?;
    let config = Config {
        cache: Some(dir.path().to_owned()),
        concurrency: 1,
        outbound: 1,
        ..Config::from_env()
    };
    let service = Service::with_plugins_and_proxy(
        config,
        vec![Arc::new(Aipan { base })],
        ProxyConfig::new("http://127.0.0.1:1".into(), "127.0.0.1".into()),
    )?;
    let app = router(service.clone(), None);
    let checked = app
        .clone()
        .oneshot(
            Request::post("/api/check/links")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "items":[
                            {"disk_type":"quark","url":"https://pan.quark.cn/s/abc#fragment","password":"4321"},
                            {"disk_type":"unknown","url":"https://example.com/share"}
                        ]
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(checked.status(), StatusCode::OK);
    let checked: Value = serde_json::from_slice(&to_bytes(checked.into_body(), 1 << 20).await?)?;
    assert_eq!(checked["results"][0]["state"], "uncertain");
    assert_eq!(checked["results"][1]["state"], "unsupported");
    assert!(
        checked["results"][0]["normalized_url"]
            .as_str()
            .is_some_and(|url| url.contains("pwd=4321") && !url.contains("fragment"))
    );
    for endpoint in ["/api/check/links", "/api/check/status"] {
        for field in ["proxy_url", "proxy"] {
            let data = json!({
                "items":[{"disk_type":"quark","url":"https://pan.quark.cn/s/abc"}],
                (field): "http://127.0.0.1:8080"
            });
            let request = Request::post(endpoint)
                .header("content-type", "application/json")
                .body(Body::from(data.to_string()))?;
            assert_eq!(
                app.clone().oneshot(request).await?.status(),
                StatusCode::BAD_REQUEST
            );
        }
    }
    let too_many = json!({
        "items": (0..257)
            .map(|_| json!({"disk_type":"quark","url":"https://pan.quark.cn/s/x"}))
            .collect::<Vec<_>>()
    });
    for data in [
        json!({"items":[]}).to_string(),
        json!({"items":[{"disk_type":"quark","url":""}]}).to_string(),
        too_many.to_string(),
        json!({
            "items":[{"disk_type":"quark","url":"https://pan.quark.cn/s/x"}],
            "proxy_url":"ftp://localhost"
        })
        .to_string(),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(
                    Request::post("/api/check/links")
                        .header("content-type", "application/json")
                        .body(Body::from(data))?,
                )
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let health = app
        .clone()
        .oneshot(Request::get("/api/health").body(Body::empty())?)
        .await?;
    let health: Value = serde_json::from_slice(&to_bytes(health.into_body(), 1 << 20).await?)?;
    let resources = &health["resources"];
    assert_eq!(resources["budget"], json!(service.config.budget));
    assert_eq!(resources["cache"]["queue_bytes"], 0);
    assert_eq!(resources["cache"]["dropped_writes"], 0);
    assert_eq!(resources["response_reserved_bytes"], 0);
    assert_eq!(resources["parser_reserved_bytes"], 0);
    assert_eq!(resources["outbound_active"], 0);
    assert_eq!(resources["active_batches"], 0);
    let tg = &health["tg"];
    assert_eq!(tg["reachable"], true);
    assert_eq!(tg["fail_streak"], 0);
    assert_eq!(tg["required_failures"], 2);
    assert_eq!(tg.get("checked_seconds_ago"), Some(&Value::Null));
    assert!(tg["reason"].is_string());
    let response = app
        .clone()
        .oneshot(Request::get("/api/search?src=plugin&kw=demo").body(Body::empty())?)
        .await?;
    let json: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await?)?;
    assert_eq!(json["data"]["total"], 2, "{json}");
    let health_after = app
        .clone()
        .oneshot(Request::get("/api/health").body(Body::empty())?)
        .await?;
    let health_after: Value =
        serde_json::from_slice(&to_bytes(health_after.into_body(), 1 << 20).await?)?;
    assert_eq!(health_after["liveness"]["plugin_total"], 1);
    assert_eq!(
        health_after["liveness"]["plugin_status"]["insufficient_data"],
        1
    );
    assert_eq!(
        json["data"]["merged_by_type"]["baidu"][0]["password"],
        "Ab12"
    );
    assert!(json["data"].get("results").is_none());
    server.abort();
    let post = |data: String| Request::post("/api/search").body(Body::from(data));
    let filtered = json!({
        "src": "plugin", "kw": "DEMO", "res": "all", "cloud_types": ["quark"],
        "filter": {"include": ["4k"]}, "ext": {"referer": "https://web.example"}
    });
    let response = app.clone().oneshot(post(filtered.to_string())?).await?;
    let json: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await?)?;
    assert_eq!(json["data"]["total"], 1);
    assert_eq!(json["data"]["sources"]["plugin"]["state"], "cached");
    assert!(json["data"]["merged_by_type"].get("baidu").is_none());
    for request in [
        Request::get("/api/search?kw=x&ext=bad").body(Body::empty())?,
        post(json!({"kw":"x","channels":vec!["a";513]}).to_string())?,
    ] {
        assert_eq!(app.clone().oneshot(request).await?.status(), 400);
    }
    assert_eq!(
        app.oneshot(post("x".repeat((1 << 20) + 1))?)
            .await?
            .status(),
        413
    );
    service.shutdown().await
}

async fn request_json(app: &Router, request: Request<Body>, expected: u16) -> Result<Value> {
    let response = app.clone().oneshot(request).await?;
    assert_eq!(response.status(), expected);
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 1 << 20).await?,
    )?)
}

#[tokio::test]
async fn search_and_check_share_the_outbound_limit() -> Result<()> {
    for outbound in [1, 2] {
        search_while_checking(outbound).await?;
    }
    Ok(())
}

async fn search_while_checking(outbound: usize) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let check_started = Arc::new(tokio::sync::Notify::new());
    let release_check = Arc::new(tokio::sync::Notify::new());
    // Keep the HTTPS proxy tunnel pending while the search competes for a permit.
    let fixture = Router::new()
        .fallback({
            let started = check_started.clone();
            let release = release_check.clone();
            move |request: Request<Body>| async move {
                assert_eq!(request.method(), axum::http::Method::CONNECT);
                assert_eq!(request.uri().authority().map(|host| host.as_str()), Some("pc-api.uc.cn:443"));
                started.notify_one();
                release.notified().await;
                StatusCode::FORBIDDEN
            }
        })
        .route(
            "/api/movies/search",
            get(|| async { Json(json!({"movies":[{"id":"mixed","title":"Demo"}]})) }),
        )
        .route(
            "/api/movies/detail/mixed",
            get(|| async {
                Json(json!({"title":"Demo Warm","panLinks":[{"url":"https://pan.quark.cn/s/mixed"}]}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let upstream = tokio::spawn(async move { axum::serve(listener, fixture).await });
    let service = Service::with_plugins_and_proxy(
        Config {
            cache: Some(dir.path().into()),
            outbound,
            ..Config::with_workers(1)
        },
        vec![Arc::new(Aipan { base: base.clone() })],
        ProxyConfig::new(base, "127.0.0.1".into()),
    )?;
    let app = router(service.clone(), None);
    let warm = Request::get("/api/search?kw=warm&src=plugin").body(Body::empty())?;
    assert_eq!(request_json(&app, warm, 200).await?["data"]["total"], 1);
    let items = json!([{"disk_type":"uc","url":"http://drive.uc.cn/s/mixed"}]);
    let check = Request::post("/api/check/links")
        .header("content-type", "application/json")
        .body(Body::from(json!({"items":items}).to_string()))?;
    let search = Request::get("/api/search?kw=demo&src=plugin").body(Body::empty())?;
    let check_app = app.clone();
    let check = tokio::spawn(async move { request_json(&check_app, check, 200).await });
    tokio::time::timeout(Duration::from_secs(2), check_started.notified()).await?;
    let waiting = service.resources();
    assert_eq!(waiting["outbound_active"], 1);
    assert_eq!(waiting["response_reserved_bytes"], 0);
    assert_eq!(waiting["parser_reserved_bytes"], 0);
    let status = Request::post("/api/check/status")
        .header("content-type", "application/json")
        .body(Body::from(json!({"items":items}).to_string()))?;
    let filtered = Request::get("/api/search?kw=warm&src=plugin&validity=valid_or_unknown")
        .body(Body::empty())?;
    let (status, filtered) = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::try_join!(
            request_json(&app, status, 200),
            request_json(&app, filtered, 200)
        )
    })
    .await??;
    assert_eq!(status["results"], json!([{"status":"unknown"}]));
    assert_eq!(filtered["data"]["sources"]["plugin"]["state"], "cached");
    assert_eq!(filtered["data"]["total"], 1);
    assert_eq!(service.resources()["outbound_attempts"], 3);
    if outbound > 1 {
        let search =
            tokio::time::timeout(Duration::from_secs(2), request_json(&app, search, 200)).await??;
        assert_eq!(search["data"]["total"], 1);
        assert_eq!(service.resources()["outbound_attempts"], 5);
        assert_eq!(service.resources()["outbound_active"], 1);
        release_check.notify_one();
    } else {
        let search_app = app.clone();
        let search = tokio::spawn(async move { request_json(&search_app, search, 200).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while service.resources()["active_batches"] == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert_eq!(service.resources()["outbound_attempts"], 3);
        assert_eq!(service.resources()["outbound_active"], 1);
        release_check.notify_one();
        assert_eq!(search.await??["data"]["total"], 1);
    }
    assert_eq!(check.await??["results"][0]["state"], "uncertain");
    let resources = service.resources();
    assert_eq!(resources["outbound_attempts"], 5);
    assert_eq!(resources["outbound_active"], 0);
    assert_eq!(resources["response_reserved_bytes"], 0);
    assert_eq!(resources["parser_reserved_bytes"], 0);
    upstream.abort();
    drop(app);
    service.shutdown().await
}

#[tokio::test]
async fn account_routes_follow_the_plugin_registry() -> Result<()> {
    use pansou_plugins::ACCOUNT_PLUGINS;

    let root = tempfile::tempdir()?;
    let names: Vec<_> = ACCOUNT_PLUGINS.iter().map(|p| p.name).collect();
    let config = Config {
        cache: Some(root.path().to_owned()),
        plugins_enabled: true,
        plugins: names.iter().map(|name| name.to_string()).collect(),
        ..Config::with_workers(2)
    };
    let management = Arc::new(Management::new(&config)?);
    assert_eq!(management.names(), names);
    let service = Service::with_plugins(config, vec![])?;
    let limits = http::Limits::from_env(&service.config);
    let app = build_router(service.clone(), None, management.clone(), limits);
    let get = |path: &str| Request::get(path).body(Body::empty());
    let health = request_json(&app, get("/api/health")?, 200).await?;
    assert_eq!(health["management_plugins"], json!(names));
    assert_eq!(
        health["account_session_plugins"],
        json!(management.credential_names())
    );
    assert_eq!(health["plugins"], json!(names));
    assert_eq!(health["plugin_count"], names.len());
    assert_eq!(health["auth_enabled"], false);
    let statuses = request_json(&app, get("/api/accounts")?, 200).await?;
    let statuses = statuses
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing account statuses"))?;
    let plugins: Vec<_> = statuses
        .iter()
        .filter_map(|entry| entry["plugin"].as_str())
        .collect();
    assert_eq!(plugins, management.credential_names());
    for plugin in ACCOUNT_PLUGINS {
        let path = format!("/{}/fixture", plugin.name);
        let redirect = app.clone().oneshot(get(&path)?).await?;
        assert_eq!(redirect.status(), StatusCode::FOUND);
        assert_eq!(redirect.headers()[header::CACHE_CONTROL], "no-store");
        let location = redirect.headers()[header::LOCATION].to_str()?;
        let hash = location.rsplit('/').next().unwrap_or_default();
        assert_eq!(hash.len(), 64);
        let page = request_json(&app, get(location)?, 200).await?;
        assert_eq!(page["data"]["hash"], hash);
        let post = |body: String| {
            Request::post(location)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
        };
        let summary = json!({"action":"get_status", "summary_only":true});
        let reply = request_json(&app, post(summary.to_string())?, 200).await?;
        assert_eq!(reply["data"]["logged_in"], false);
        assert_eq!(reply["data"]["status"], "pending");
        assert!(reply["data"].get("qrcode_base64").is_none());
        let action = json!({"action":"test_search", "keyword":"fixture"});
        let reply = request_json(&app, post(action.to_string())?, 200).await?;
        assert_eq!(reply["success"], false);
        request_json(&app, post("x".repeat(plugin.body_limit + 1))?, 413).await?;
    }
    let missing = app.clone().oneshot(get("/unregistered/fixture")?).await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let update = |action: Value| {
        Request::post("/api/accounts/gying")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(action.to_string()))
    };
    let save = update(json!({"action":"save", "cookie":"sid=fixture"}))?;
    assert_eq!(request_json(&app, save, 200).await?["state"], "configured");
    let mut search = SearchRequest {
        src: "plugin".into(),
        plugins: vec!["gying".into()],
        ..Default::default()
    };
    let sessions = management.sessions(&search);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].name(), "gying");
    search.src = "tg".into();
    assert!(management.sessions(&search).is_empty());
    let logout = update(json!({"action":"logout"}))?;
    request_json(&app, logout, 200).await?;
    assert!(!sessions[0].session_valid());
    drop(app);
    service.shutdown().await
}

#[tokio::test]
async fn auth_routes_and_token_contract() -> Result<()> {
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode, get_current_timestamp};
    let service = Service::with_plugins(
        Config {
            cache: None,
            plugins_enabled: false,
            ..Config::from_env()
        },
        vec![],
    )?;
    let secret = b"local-fixture-only";
    let app = router(
        service.clone(),
        Some(Arc::new(auth::Auth::new(
            "bad, :ignored,demo:old, demo : a:b ",
            "2",
            secret,
        ))),
    );
    let post = |path: &str| Request::post(path).body(Body::empty());
    for path in ["/api/search", "/api/check/links", "/unknown"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri(path)
                    .header("origin", "https://example.org")
                    .header("access-control-request-method", "POST")
                    .header("access-control-request-headers", "authorization")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), 204);
        assert_eq!(response.headers()["access-control-allow-origin"], "*");
        assert_eq!(
            response.headers()["access-control-allow-methods"],
            "GET, POST, OPTIONS"
        );
        assert!(
            response.headers()["access-control-allow-headers"]
                .to_str()?
                .contains("Authorization")
        );
    }
    let login = |password: &str| {
        Request::post("/api/auth/login").body(Body::from(
            json!({"username":"demo","password":password}).to_string(),
        ))
    };
    let verify = |token: &str| {
        Request::post("/api/auth/verify")
            .header("authorization", token)
            .body(Body::empty())
    };
    let health = request_json(&app, Request::get("/api/health").body(Body::empty())?, 200).await?;
    assert_eq!(health["auth_enabled"], true);
    assert!(health.get("plugins").is_none() && health.get("plugin_count").is_none());
    for path in [
        "/api/auth/verify",
        "/api/search",
        "/api/check/links",
        "/api/check/status",
    ] {
        assert_eq!(
            request_json(&app, post(path)?, 401).await?["code"],
            "AUTH_TOKEN_MISSING"
        );
    }
    assert_eq!(
        request_json(
            &app,
            Request::get("/api/search?kw=a").body(Body::empty())?,
            401
        )
        .await?["code"],
        "AUTH_TOKEN_MISSING"
    );
    assert_eq!(
        request_json(&app, verify("Basic foo")?, 401).await?["code"],
        "AUTH_TOKEN_INVALID_FORMAT"
    );
    assert_eq!(
        request_json(&app, verify("Bearer invalid")?, 401).await?["code"],
        "AUTH_TOKEN_INVALID"
    );
    request_json(&app, login("")?, 400).await?;
    request_json(&app, login(&"x".repeat(1 << 20))?, 413).await?;
    request_json(&app, login("old")?, 401).await?;
    let now = get_current_timestamp();
    let issued = request_json(&app, login("a:b")?, 200).await?;
    assert!(
        issued["expires_at"]
            .as_u64()
            .is_some_and(|v| (now + 7200..=get_current_timestamp() + 7200).contains(&v))
    );
    let bearer = format!("Bearer {}", issued["token"].as_str().unwrap_or_default());
    assert_eq!(
        request_json(&app, verify(&bearer)?, 200).await?,
        json!({"username":"demo","valid":true})
    );
    request_json(
        &app,
        Request::get("/api/search?kw=demo&src=plugin")
            .header("Authorization", &bearer)
            .body(Body::empty())?,
        200,
    )
    .await?;
    request_json(
        &app,
        Request::post("/api/check/links")
            .header("Authorization", &bearer)
            .header("Content-Type", "application/json")
            .body(Body::from(
                r#"{"items":[{"url":"https://example.com/s/a","disk_type":"other"}]}"#,
            ))?,
        200,
    )
    .await?;
    for (alg, exp) in [
        (Algorithm::HS256, now - 1),
        (Algorithm::HS256, now),
        (Algorithm::HS384, now + 60),
        (Algorithm::HS512, now + 60),
    ] {
        let token = encode(
            &Header::new(alg),
            &json!({"username":"demo","iss":"pansou","iat":now-10,"exp":exp}),
            &EncodingKey::from_secret(secret),
        )?;
        assert_eq!(
            request_json(&app, verify(&format!("Bearer {token}"))?, 401).await?["code"],
            "AUTH_TOKEN_INVALID"
        );
    }
    assert_eq!(
        request_json(&app, post("/api/auth/logout")?, 200).await?["message"],
        "退出成功"
    );
    drop(app);
    let missing = router(
        service.clone(),
        Some(Arc::new(auth::Auth::new("empty:", "0", secret))),
    );
    request_json(&missing, login("a:b")?, 500).await?;
    drop(missing);
    let public = router(service.clone(), None);
    request_json(&public, login("a:b")?, 403).await?;
    assert_eq!(
        request_json(&public, post("/api/auth/verify")?, 200).await?,
        json!({"valid":true,"message":"认证功能未启用"})
    );
    drop(public);
    service.shutdown().await
}

struct Fixture(std::sync::Mutex<Vec<pansou_core::Ext>>);

#[async_trait::async_trait]
impl pansou_plugins::AsyncPlugin for Fixture {
    fn name(&self) -> &str {
        "aipan"
    }
    async fn search(
        &self,
        ctx: &pansou_plugins::SearchContext,
        _: &str,
    ) -> Result<(), pansou_plugins::PluginError> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((*ctx.ext).clone());
        let links = {
            let mut budget = ctx.media_tags.as_ref().map(|budget| budget.lock().unwrap());
            let mut link = |kind: &str, url: &str, title: &str| pansou_core::Link {
                media_tags: budget
                    .as_deref_mut()
                    .and_then(|budget| budget.read(title, 512))
                    .map(|evidence| evidence.tags())
                    .unwrap_or_default(),
                kind: kind.into(),
                url: url.into(),
                work_title: title.into(),
                datetime: "0001-01-01T00:00:00Z".into(),
                ..Default::default()
            };
            vec![
                link("baidu", "https://pan.baidu.com/s/x", "Demo 4K"),
                link("quark", "https://pan.quark.cn/s/a", "Demo HD"),
            ]
        };
        ctx.publish(vec![pansou_core::Record {
            message_id: "aipan-1".into(),
            unique_id: "aipan-1".into(),
            title: "Demo 4K".into(),
            datetime: "2023-11-14T22:13:20Z".into(),
            links,
            ..Default::default()
        }])
        .await
    }
}

#[tokio::test]
async fn search_get_post_views_and_cache_inputs() -> Result<()> {
    let fixture = Arc::new(Fixture(Default::default()));
    let dir = tempfile::tempdir()?;
    let service = Service::with_plugins(
        Config {
            cache: Some(dir.path().into()),
            channels: vec![],
            ..Config::from_env()
        },
        vec![fixture.clone()],
    )?;
    let app = router(service.clone(), None);
    let get =
        |params: &str| Request::get(format!("/api/search?kw=demo{params}")).body(Body::empty());
    let post = |body: Value| Request::post("/api/search").body(Body::from(body.to_string()));
    let cold = request_json(&app, post(json!({"kw":"demo"}))?, 200).await?;
    assert_eq!(
        cold["data"]["merged_by_type"]["quark"][0]["datetime"],
        "2023-11-14T22:13:20Z"
    );
    let generation = &cold["data"]["sources"]["plugin"]["generation"];
    for request in [
        get("")?,
        post(json!({"kw":"demo"}))?,
        get("&src=all&res=merged_by_type&refresh=false&ext=%7B%7D")?,
        post(json!({"kw":"demo","src":" all ","res":" merge ","refresh":false,"ext":{}}))?,
        post(json!({"kw":"demo","src":null,"res":null,"refresh":null}))?,
    ] {
        let response = request_json(&app, request, 200).await?;
        let status = &response["data"]["sources"]["plugin"];
        assert_eq!(&status["generation"], generation);
        assert_eq!(status["state"], "cached");
    }
    for (params, body, total, records, merged) in [
        ("", json!({"kw":"demo"}), 2, false, true),
        (
            "&%6Bw=ignored&res=merge&res=bad&ext=&ext=bad",
            json!({"kw":"demo"}),
            2,
            false,
            true,
        ),
        (
            "&src=plugin&plugins=AIPAN&res=merge&channels=ignored",
            json!({"kw":"demo","src":"plugin","plugins":["AIPAN"],"channels":["ignored"],"res":"merge"}),
            2,
            false,
            true,
        ),
        (
            "&src=tg&plugins=aipan",
            json!({"kw":"demo","src":"tg","plugins":["aipan"]}),
            0,
            false,
            false,
        ),
        (
            "&src=all&plugins=missing",
            json!({"kw":"demo","src":"all","plugins":["missing"]}),
            0,
            false,
            false,
        ),
        (
            "&res=merged_by_type&cloud_types=QUARK",
            json!({"kw":"demo","res":"merged_by_type","cloud_types":[" Quark "]}),
            1,
            false,
            true,
        ),
        (
            "&res=results&cloud_types=other",
            json!({"kw":"demo","res":"results","cloud_types":["other"]}),
            1,
            true,
            false,
        ),
        (
            "&channels=ignored,,&plugins=,AIPAN,&cloud_types=,quark,&conc=bad&src=plugin",
            json!({"kw":"demo","src":"plugin","plugins":["AIPAN"],"cloud_types":["quark"],"conc":-2}),
            1,
            false,
            true,
        ),
        (
            "&res=all&filter=%7B%22include%22:%5B%224k%22%5D%7D",
            json!({"kw":"demo","res":"all","filter":{"include":["4k"]}}),
            1,
            true,
            true,
        ),
        (
            "&res=all&filter=%7B%22exclude%22:%5B%224k%22%5D%7D",
            json!({"kw":"demo","res":"all","filter":{"exclude":["4k"]}}),
            0,
            false,
            true,
        ),
        (
            "&ext=null&filter=null",
            json!({"kw":"demo","ext":null,"filter":null,"plugins":null,"channels":null,"cloud_types":null,"conc":null}),
            2,
            false,
            true,
        ),
    ] {
        for request in [get(params)?, post(body)?] {
            let response = request_json(&app, request, 200).await?;
            let data = &response["data"];
            assert_eq!(data["total"], total, "{params}");
            assert_eq!(data.get("results").is_some(), records);
            assert_eq!(data.get("merged_by_type").is_some(), merged);
            if records {
                assert!(data["results"][0].get("images").is_none());
                assert_eq!(data["results"][0]["datetime"], "2023-11-14T22:13:20Z");
                assert!(data["results"][0]["links"][0].get("datetime").is_none());
                assert_eq!(
                    data["results"][0]["links"].as_array().map(Vec::len),
                    Some(if merged { 1 } else { 2 })
                );
            }
        }
    }
    for request in [
        get("&ext=%7B%22page%22:2%7D")?,
        post(json!({"kw":"demo","ext":{"page":2,"_depth":1,"title_en":"Other"}}))?,
        post(json!({"kw":"  DEMO  ","ext":{"referer":"client","request_id":1}}))?,
    ] {
        let data = request_json(&app, request, 200).await?;
        assert_eq!(&data["data"]["sources"]["plugin"]["generation"], generation);
        assert_eq!(data["data"]["sources"]["plugin"]["state"], "cached");
    }
    let force = post(json!({"kw":"demo","refresh":true,"ext":{"page":2,"referer":"client"}}))?;
    let refreshed = request_json(&app, force, 200).await?;
    assert_ne!(
        &refreshed["data"]["sources"]["plugin"]["generation"],
        generation
    );
    let observations = fixture
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(
        json!(observations),
        json!([{}, {"page":2,"referer":"client","refresh":true}])
    );
    let warm = request_json(&app, get("")?, 200).await?;
    let refresh = request_json(&app, get("&refresh=true")?, 200).await?;
    let after = request_json(&app, get("")?, 200).await?;
    let generation = |value: &Value| value["data"]["sources"]["plugin"]["generation"].clone();
    assert_ne!(generation(&warm), generation(&refresh));
    assert_eq!(generation(&after), generation(&refresh));
    assert_eq!(after["data"]["sources"]["plugin"]["state"], "cached");
    for invalid in ["&filter=bad", "&ext=[]", "&src=bad", "&res=bad"] {
        request_json(&app, get(invalid)?, 400).await?;
    }
    request_json(
        &app,
        post(json!({"kw":"demo","conc":9223372036854775808_u64}))?,
        400,
    )
    .await?;
    let mut at_limit = json!({"kw":"demo","src":"plugin","channels":vec!["x";512]}).to_string();
    at_limit.push_str(&" ".repeat((1 << 20) - at_limit.len()));
    request_json(
        &app,
        Request::post("/api/search").body(Body::from(at_limit))?,
        200,
    )
    .await?;
    drop(app);
    service.shutdown().await
}

#[tokio::test]
async fn tags_http_contract_reuses_source_snapshots() -> Result<()> {
    let fixture = Arc::new(Fixture(Default::default()));
    let dir = tempfile::tempdir()?;
    let service = Service::with_plugins(
        Config {
            cache: Some(dir.path().into()),
            channels: vec![],
            ..Config::with_workers(1)
        },
        vec![fixture.clone()],
    )?;
    let app = router(service.clone(), None);
    for (kw, first) in [("demo", false), ("Demo 4K", true)] {
        let mut generation = None;
        for tags in [first, !first, first, !first] {
            let request = if tags {
                Request::post("/api/search")
                    .body(Body::from(json!({"kw":kw,"tags":true}).to_string()))?
            } else {
                let query = url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("kw", kw)
                    .finish();
                Request::get(format!("/api/search?{query}&tags=false")).body(Body::empty())?
            };
            let body = request_json(&app, request, 200).await?;
            let data = &body["data"];
            let source_generation = &data["sources"]["plugin"]["generation"];
            assert_eq!(
                generation.get_or_insert_with(|| source_generation.clone()),
                source_generation
            );
            let link = &data["merged_by_type"]["baidu"][0];
            if tags {
                assert_eq!(data["tags_version"], 1);
                assert_eq!(link["tags"], json!(["4K"]));
            } else {
                assert!(data.get("tags_version").is_none());
                assert!(link.is_object() && link.get("tags").is_none());
            }
        }
    }
    assert_eq!(fixture.0.lock().unwrap().len(), 2);
    let request =
        Request::get("/api/search?kw=demo&tags=true&res=all&validity=all").body(Body::empty())?;
    let body = request_json(&app, request, 200).await?;
    let data = &body["data"];
    assert_eq!(data["results"][0]["links"][0]["tags"], json!(["4K"]));
    assert_eq!(data["merged_by_type"]["baidu"][0]["tags"], json!(["4K"]));
    for request in [
        Request::get("/api/search?kw=demo&tags=1").body(Body::empty())?,
        Request::post("/api/search").body(Body::from(r#"{"kw":"demo","tags":null}"#))?,
    ] {
        request_json(&app, request, 400).await?;
    }
    drop(app);
    service.shutdown().await
}

#[tokio::test]
async fn validity_http_contract() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = Service::with_plugins(
        Config {
            cache: Some(dir.path().into()),
            channels: vec![],
            ..Config::with_workers(1)
        },
        vec![Arc::new(Fixture(Default::default()))],
    )?;
    let app = router(service.clone(), None);
    let status_request = |body: Value| {
        Request::post("/api/check/status")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
    };
    let share = json!({"disk_type":"quark","url":"https://pan.quark.cn/s/a"});
    let response = app
        .clone()
        .oneshot(status_request(json!({"items":[share,share]}))?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await?)?;
    assert_eq!(
        body["results"],
        json!([{"status":"unknown"},{"status":"unknown"}])
    );
    for body in [
        json!({"items":[]}),
        json!({"items":[{}]}),
        json!({"items":[share],"proxy_url":"file:///proxy"}),
    ] {
        request_json(&app, status_request(body)?, 400).await?;
    }
    request_json(&app, status_request(json!({"items":vec![share;257]}))?, 400).await?;
    request_json(
        &app,
        status_request(json!({"items":[],"padding":"x".repeat(1 << 20)}))?,
        413,
    )
    .await?;
    // Public health advertises the configured mode. A URL outside search still has no plan.
    let health = request_json(&app, Request::get("/api/health").body(Body::empty())?, 200).await?;
    let mode = service.magnet_mode();
    assert_eq!(health["magnet_activity_mode"].as_str(), mode);
    assert_eq!(health["magnet_activity_version"].as_u64(), mode.map(|_| 1));
    let url = format!("magnet:?xt=urn:btih:{}", "a".repeat(40));
    let legacy = json!({"disk_type":"magnet", "url":url});
    let explicit = json!({"disk_type":"magnet", "url":url, "source":"plugin:dygang", "magnet_activity":"public"});
    for path in ["/api/check/status", "/api/check/links"] {
        let post = |items: Value| {
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(json!({"items":items}).to_string()))
        };
        let response = app
            .clone()
            .oneshot(post(json!([legacy, explicit]))?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await?)?;
        let results = &body["results"];
        assert_eq!(results.as_array().map(Vec::len), Some(2));
        assert!(results[0].get("activity").is_none());
        assert!(results[1].get("activity_plan").is_none());
        assert_eq!(results[1]["activity"]["status"], "unknown");
        assert_eq!(results[1]["activity"]["consulted"], 0);
        assert!(matches!(
            results[1]["activity"]["reason"].as_str(),
            Some("disabled" | "not_authorized")
        ));
        if path.ends_with("status") {
            assert_eq!(results[0], json!({"status":"unknown"}));
            assert_eq!(results[1]["status"], "unknown");
        } else {
            assert_eq!(results[0]["state"], "unsupported");
            assert_eq!(results[1]["state"], "uncertain");
            assert_eq!(results[1]["validity"], json!({"status":"unknown"}));
        }
        for invalid in [
            json!({"disk_type":"quark","url":url,"magnet_activity":"public"}),
            json!({"disk_type":"magnet","url":url,"magnet_activity":"auto"}),
        ] {
            let response = app.clone().oneshot(post(json!([invalid]))?).await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "private, no-store"
            );
        }
    }
    let ordinary = request_json(
        &app,
        Request::get("/api/search?kw=demo").body(Body::empty())?,
        200,
    )
    .await?;
    assert_eq!(
        ordinary["data"]["merged_by_type"]["baidu"][0]["validity"],
        json!({"status":"unknown"})
    );
    let generation = &ordinary["data"]["sources"]["plugin"]["generation"];
    let mut default_response = None;
    for (mode, total) in [
        (None, 1),
        (Some("all"), 1),
        (Some("valid_or_unknown"), 1),
        (Some("valid"), 0),
    ] {
        let mut query = "/api/search?kw=demo&res=all".to_owned();
        let mut params = json!({"kw":"demo","res":"all"});
        if let Some(mode) = mode {
            query.push_str(&format!("&validity={mode}"));
            params["validity"] = json!(mode);
        }
        for request in [
            Request::get(query).body(Body::empty())?,
            Request::post("/api/search").body(Body::from(params.to_string()))?,
        ] {
            let response = app.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "private, no-store"
            );
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await?)?;
            let data = &body["data"];
            assert_eq!(data["total"], total);
            assert_eq!(&data["sources"]["plugin"]["generation"], generation);
            if matches!(mode, None | Some("all")) {
                assert_eq!(default_response.get_or_insert_with(|| data.clone()), data);
            }
            if total == 0 {
                assert!(data.get("results").is_none() && data.get("merged_by_type").is_none());
            } else {
                assert_eq!(
                    data["results"][0]["links"][0]["validity"],
                    json!({"status":"unknown"})
                );
                assert_eq!(
                    data["merged_by_type"]["quark"][0]["validity"],
                    json!({"status":"unknown"})
                );
            }
        }
    }
    for request in [
        Request::get("/api/search?kw=demo&validity=").body(Body::empty())?,
        Request::get("/api/search?kw=demo&validity=bad").body(Body::empty())?,
        Request::post("/api/search").body(Body::from(r#"{"kw":"demo","validity":""}"#))?,
        Request::post("/api/search").body(Body::from(r#"{"kw":"demo","validity":null}"#))?,
        Request::post("/api/search").body(Body::from(r#"{"kw":"demo","validity":123}"#))?,
    ] {
        request_json(&app, request, 400).await?;
    }
    assert_eq!(service.resources()["outbound_attempts"], 0);
    drop(app);
    service.shutdown().await
}

#[tokio::test]
async fn gzip_negotiates_only_above_the_configured_threshold() -> Result<()> {
    use std::io::Read;
    for (enabled, min_size, accept, compressed) in [
        (true, 1, "gzip", true),
        (true, 1 << 20, "gzip", false),
        (false, 1, "gzip", false),
        (true, 1, "identity", false),
    ] {
        let config = Config {
            cache: None,
            http_compression: enabled,
            compress_at: min_size,
            ..Config::from_env()
        };
        let service = Service::with_plugins(config, vec![])?;
        let response = router(service.clone(), None)
            .oneshot(
                Request::get("/api/health")
                    .header("accept-encoding", accept)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(
            response
                .headers()
                .get("content-encoding")
                .is_some_and(|h| h == "gzip"),
            compressed
        );
        let bytes = to_bytes(response.into_body(), 1 << 20).await?;
        let mut decoded = Vec::new();
        let data = if compressed {
            flate2::read::GzDecoder::new(bytes.as_ref()).read_to_end(&mut decoded)?;
            decoded.as_slice()
        } else {
            bytes.as_ref()
        };
        assert_eq!(serde_json::from_slice::<Value>(data)?["status"], "ok");
        service.shutdown().await?;
    }
    Ok(())
}
