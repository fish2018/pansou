use anyhow::Result;
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, RawQuery, State,
        rejection::{BytesRejection, JsonRejection},
    },
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use pansou_core::{Config, SearchRequest, csv};
use pansou_service::{CheckRequest, CheckRequestError, Service};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{net::Ipv4Addr, sync::Arc};
use tower_http::compression::{CompressionLayer, CompressionLevel, predicate::SizeAbove};

mod auth;
mod http;
mod management;

use management::Management;

#[cfg(test)]
mod tests;

fn fail(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(json!({"code":status.as_u16(),"message":message})),
    )
        .into_response()
}
fn parse_query(query: &str) -> Result<SearchRequest> {
    let mut params = std::collections::HashMap::new();
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        // Gin returns the first occurrence of each query parameter.
        params.entry(name).or_insert(value);
    }
    let get = |name: &str| params.get(name).map_or("", |value| value.as_ref());
    let filter = get("filter");
    let ext = get("ext");
    Ok(SearchRequest {
        kw: get("kw").to_owned(),
        src: get("src").to_owned(),
        res: get("res").to_owned(),
        tags: params
            .get("tags")
            .map(|s| s.parse::<bool>())
            .transpose()?
            .unwrap_or_default(),
        validity: params
            .get("validity")
            .map(|value| {
                pansou_core::ValidityMode::deserialize(serde::de::value::StrDeserializer::<
                    serde::de::value::Error,
                >::new(value))
            })
            .transpose()?
            .unwrap_or_default(),
        channels: csv(get("channels")),
        plugins: csv(get("plugins")),
        cloud_types: csv(get("cloud_types")),
        refresh: get("refresh") == "true",
        conc: get("conc")
            .parse::<i64>()
            .ok()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or_default(),
        filter: if filter.trim().is_empty() {
            Default::default()
        } else {
            serde_json::from_str::<Option<_>>(filter)?.unwrap_or_default()
        },
        ext: if ext.trim().is_empty() {
            Default::default()
        } else {
            serde_json::from_str::<Option<_>>(ext)?.unwrap_or_default()
        },
    })
}
async fn search_get(
    State(service): State<Arc<Service>>,
    Extension(management): Extension<Arc<Management>>,
    user: Option<Extension<auth::User>>,
    RawQuery(query): RawQuery,
) -> Response {
    respond(
        service,
        &management,
        user.as_ref().map(|user| &user.0),
        parse_query(query.as_deref().unwrap_or_default()),
    )
    .await
}
async fn search_post(
    State(service): State<Arc<Service>>,
    Extension(management): Extension<Arc<Management>>,
    user: Option<Extension<auth::User>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    match body {
        Err(error) => fail(error.status(), "读取请求数据失败或请求体超过 1 MiB"),
        Ok(bytes) => {
            respond(
                service,
                &management,
                user.as_ref().map(|user| &user.0),
                serde_json::from_slice(&bytes).map_err(Into::into),
            )
            .await
        }
    }
}
async fn check_post(
    State(service): State<Arc<Service>>,
    user: Option<Extension<auth::User>>,
    body: Result<Json<CheckRequest>, JsonRejection>,
) -> Response {
    match check_request(body) {
        Ok(request) => check_response(
            service
                .check_links_for(request, user.as_ref().map(|u| u.name()))
                .await,
        ),
        Err(error) => error,
    }
}
async fn status_post(
    State(service): State<Arc<Service>>,
    user: Option<Extension<auth::User>>,
    body: Result<Json<CheckRequest>, JsonRejection>,
) -> Response {
    match check_request(body) {
        Ok(request) => check_response(
            service
                .check_status_for(request, user.as_ref().map(|u| u.name()))
                .await,
        ),
        Err(error) => error,
    }
}

fn check_request(
    body: Result<Json<CheckRequest>, JsonRejection>,
) -> Result<CheckRequest, Response> {
    match body {
        Ok(Json(request)) => Ok(request),
        Err(err) if err.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            Err(fail(err.status(), "请求体超过 1 MiB"))
        }
        Err(_) => Err(fail(StatusCode::BAD_REQUEST, "无效的检测请求")),
    }
}

fn check_response<T: serde::Serialize>(result: Result<T, CheckRequestError>) -> Response {
    match result {
        Ok(response) => Json(response).into_response(),
        Err(CheckRequestError::ItemCount) => {
            fail(StatusCode::BAD_REQUEST, "items 数量必须在 1 到 256 之间")
        }
        Err(CheckRequestError::MissingItemField) => fail(
            StatusCode::BAD_REQUEST,
            "每个 item 都必须包含 disk_type 和 url",
        ),
        Err(CheckRequestError::Activity) => fail(StatusCode::BAD_REQUEST, "无效的磁力检测参数"),
        Err(CheckRequestError::Proxy) => fail(StatusCode::BAD_REQUEST, "无效的代理参数"),
    }
}

async fn respond(
    service: Arc<Service>,
    management: &Management,
    user: Option<&auth::User>,
    request: Result<SearchRequest>,
) -> Response {
    let Ok(mut request) = request else {
        return fail(StatusCode::BAD_REQUEST, "无效的请求参数");
    };
    if request.channels.len() > 512 {
        return fail(StatusCode::BAD_REQUEST, "channels 数量超过上限 512");
    }
    let src = match request.src.trim() {
        "" => "all",
        value => value,
    };
    let res = match request.res.trim() {
        "" | "merge" => "merged_by_type",
        value => value,
    };
    if request.kw.trim().is_empty()
        || !matches!(src, "tg" | "plugin" | "all")
        || !matches!(res, "merged_by_type" | "results" | "all")
    {
        return fail(StatusCode::BAD_REQUEST, "无效的 kw、src 或 res");
    }
    request.src = src.to_owned();
    request.res = res.to_owned();
    let sessions = management.sessions(&request);
    let headers = [(header::CACHE_CONTROL, "private, no-store")];
    let session_error = || {
        sessions
            .iter()
            .any(|plugin| !plugin.session_valid())
            .then(|| {
                fail(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "上游登录态已失效，请更新会话",
                )
            })
    };
    if let Some(error) = session_error() {
        return (headers, error).into_response();
    }
    let view = match service
        .prepare_search_with_sessions(request, &sessions)
        .await
    {
        Ok(view) => view,
        Err(error) => {
            tracing::warn!(%error, "search failed");
            return fail(StatusCode::SERVICE_UNAVAILABLE, "搜索服务暂不可用");
        }
    };
    let data = service
        .render_search_for(view, user.map(auth::User::name))
        .await;
    let response = Json(Success {
        code: 0,
        message: "success",
        data,
    })
    .into_response();
    // A session may have been revoked while collecting or rendering the results.
    (headers, session_error().unwrap_or(response)).into_response()
}
#[derive(serde::Serialize)]
struct Success {
    code: u16,
    message: &'static str,
    data: pansou_core::SearchResponse,
}

async fn health(
    State(service): State<Arc<Service>>,
    Extension(limits): Extension<http::Limits>,
    Extension(auth): Extension<auth::Settings>,
    Extension(management): Extension<Arc<Management>>,
) -> Json<Value> {
    let config = &service.config;
    // Report registered plugins even before their upstream sessions are configured.
    let account_plugins = management.names();
    let mut data = json!({
        "status": "ok",
        "auth_enabled": auth.as_ref().is_some_and(|auth| !auth.is_local_test()),
        "plugins_enabled": config.plugins_enabled,
        "management_plugins": account_plugins,
        "account_session_plugins": management.credential_names(),
        "channels": config.channels,
        "channels_count": config.channels.len(),
        "tg": service.tg_health(),
        "resources": service.resources(),
        "liveness": service.liveness(),
    });
    if let Some(mode) = service.magnet_mode() {
        data["magnet_activity_version"] = json!(1);
        data["magnet_activity_mode"] = json!(mode);
    }
    data["resources"]["http"] = limits.report();
    data["resources"]["tokio_worker_threads"] =
        json!(tokio::runtime::Handle::current().metrics().num_workers());
    if config.plugins_enabled {
        let mut names = service.plugin_names();
        names.extend(account_plugins);
        data["plugin_count"] = json!(names.len());
        data["plugins"] = json!(names);
    }
    Json(data)
}
async fn cors(request: axum::extract::Request, next: Next) -> Response {
    let check = matches!(
        request.uri().path(),
        "/api/check/status" | "/api/check/links"
    );
    let mut response = if request.method() == Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    if check {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(
            "Origin, Content-Type, Content-Length, Accept-Encoding, X-CSRF-Token, Authorization",
        ),
    );
    response
}

#[cfg(test)]
fn router(service: Arc<Service>, auth: auth::Settings) -> Router {
    let limits = http::Limits::from_env(&service.config);
    build_router(service, auth, Arc::default(), limits)
}

fn build_router(
    service: Arc<Service>,
    auth: auth::Settings,
    management: Arc<Management>,
    limits: http::Limits,
) -> Router {
    let mut protected = Router::new()
        .route("/api/search", get(search_get).post(search_post))
        .route("/api/check/links", post(check_post))
        .route("/api/check/status", post(status_post))
        .route("/api/auth/verify", post(auth::verify))
        .merge(management.routes());
    if let Some(settings) = &auth {
        protected = protected.route_layer(middleware::from_fn_with_state(
            settings.clone(),
            auth::authorize,
        ));
    }
    let router = protected
        .route("/api/health", get(health).layer(Extension(limits)))
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/logout", post(auth::logout))
        .layer(Extension(auth))
        .layer(Extension(management))
        .layer(DefaultBodyLimit::max(1 << 20))
        .layer(middleware::from_fn(cors));
    let router = if service.config.http_compression {
        router.layer(
            CompressionLayer::new()
                .quality(CompressionLevel::Fastest)
                .compress_when(SizeAbove::new(service.config.compress_at as u64)),
        )
    } else {
        router
    };
    router.with_state(service)
}
async fn stop() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {_=term.recv()=>(),_=tokio::signal::ctrl_c()=>()}
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}
async fn load_rules(service: &Service, dir: &std::path::Path) {
    match service.reload_rules(dir).await {
        Ok(count) => tracing::info!(count, "rule batch activated"),
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "rule batch rejected, keeping active rules")
        }
    }
}

#[cfg(unix)]
async fn stop_or_reload(
    service: Arc<Service>,
    rules: Option<(std::path::PathBuf, tokio::signal::unix::Signal)>,
) {
    let Some((dir, mut signal)) = rules else {
        return stop().await;
    };
    let stop = stop();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => break,
            event = signal.recv() => {
                if event.is_none() {
                    return stop.await;
                }
                load_rules(&service, &dir).await;
            }
        }
    }
}

fn main() -> Result<()> {
    let workers = Config::worker_threads();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?
        .block_on(run(workers))
}

async fn run(workers: usize) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let local_test = std::env::var("PANSOU_LOCAL_TEST").as_deref() == Ok("1");
    let auth = if local_test {
        Some(auth::Auth::local_test())
    } else {
        auth::Auth::from_env()?
    };
    let config = Config::with_workers(workers);
    let limits = http::Limits::from_env(&config);
    let host = if local_test {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    let listener = limits.listen(std::net::SocketAddrV4::new(host, config.port))?;
    let service = Service::new(config)?;
    let management = Arc::new(Management::new(&service.config)?);
    tracing::info!(workers,cpus=?std::thread::available_parallelism(),budget=?service.config.budget,"resource plan");
    let rules = std::env::var_os("PANSOU_RULES_DIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from);
    #[cfg(unix)]
    let hup = if let Some(dir) = &rules {
        let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
        Some((dir.clone(), signal))
    } else {
        None
    };
    if let Some(dir) = &rules {
        load_rules(&service, dir).await;
    }
    #[cfg(unix)]
    let shutdown = stop_or_reload(service.clone(), hup);
    #[cfg(not(unix))]
    let shutdown = stop();
    tracing::info!(
        address = %listener.local_addr()?,
        plugins = ?service.plugin_names(),
        account_plugins = ?management.names(),
        ?limits,
        "PanSou started"
    );
    management.start(&service);
    let app = build_router(service.clone(), auth, management.clone(), limits);
    http::serve(listener, app, limits, shutdown).await;
    management.shutdown().await;
    service.shutdown().await?;
    Ok(())
}
