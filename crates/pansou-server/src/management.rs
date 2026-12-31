//! HTTP adapter for the account plugins enabled in this server.
use crate::{auth, fail};
use anyhow::Result;
use async_trait::async_trait;
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State, rejection::JsonRejection},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use pansou_core::{Config, SearchRequest, SearchResponse};
use pansou_net::Http;
use pansou_plugins::{
    ACCOUNT_PLUGINS, builtin_accounts,
    management::{
        AccountPage, AccountPlugin, CredentialStore, Credentials, Host, SaveError, Source,
    },
};
use pansou_service::Service;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashSet, sync::Arc};

#[derive(Default)]
pub(super) struct Management {
    admins: HashSet<String>,
    plugins: Vec<Arc<AccountPlugin>>,
}

impl Management {
    pub fn from_env(config: &Config, auth: Option<&Arc<auth::Auth>>) -> Result<Self> {
        let admins = auth::plugin_admins(auth);
        if admins.is_empty() {
            if ACCOUNT_PLUGINS.iter().any(|p| p.enabled(config)) {
                tracing::warn!(
                    "account plugins require AUTH_ENABLED and valid PANSOU_PLUGIN_ADMINS"
                );
            }
            return Ok(Self::default());
        }
        Ok(Self {
            admins: admins.into_iter().collect(),
            plugins: builtin_accounts(config)?,
        })
    }

    pub fn routes(&self) -> Router<Arc<Service>> {
        let mut router = Router::new();
        if self.plugins.is_empty() {
            return router;
        }
        for plugin in &self.plugins {
            router = router.merge(
                Router::new()
                    .route(
                        &format!("/{}/{{param}}", plugin.name),
                        get(show).post(manage),
                    )
                    .route_layer(DefaultBodyLimit::max(plugin.body_limit))
                    .route_layer(Extension(plugin.clone())),
            );
        }
        if self
            .plugins
            .iter()
            .any(|plugin| plugin.credentials().is_some())
        {
            router = router.merge(
                Router::new()
                    .route("/api/accounts", get(status))
                    .route("/api/accounts/{plugin}", post(update))
                    .route_layer(DefaultBodyLimit::max(CredentialStore::BODY_LIMIT)),
            );
        }
        router
            .route_layer(middleware::from_fn(require_admin))
            .route_layer(middleware::map_response(
                |mut response: Response| async move {
                    response.headers_mut().insert(
                        header::CACHE_CONTROL,
                        header::HeaderValue::from_static("no-store"),
                    );
                    response
                },
            ))
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.plugins.iter().map(|p| p.name).collect()
    }

    pub fn credential_names(&self) -> Vec<&'static str> {
        self.plugins
            .iter()
            .filter(|p| p.credentials().is_some())
            .map(|p| p.name)
            .collect()
    }

    pub fn sessions(&self, user: Option<&auth::User>, request: &SearchRequest) -> Vec<Source> {
        if request.src == "tg" || !user.is_some_and(|user| self.admins.contains(user.name())) {
            return Vec::new();
        }
        let explicit = request
            .plugins
            .iter()
            .filter(|name| !name.is_empty())
            .count();
        self.plugins
            .iter()
            .filter(|plugin| {
                explicit == 0
                    || request
                        .plugins
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(plugin.name))
            })
            .filter_map(|plugin| plugin.session())
            .filter(|source| source.session_valid() || explicit == 1)
            .collect()
    }

    pub fn start(&self, service: &Service) {
        for plugin in &self.plugins {
            plugin.start(service.http());
        }
    }
    pub async fn shutdown(&self) {
        for plugin in &self.plugins {
            plugin.shutdown().await;
        }
    }
}

async fn require_admin(
    Extension(store): Extension<Arc<Management>>,
    Extension(user): Extension<auth::User>,
    request: Request,
    next: Next,
) -> Response {
    if !store.admins.contains(user.name()) {
        return fail(StatusCode::FORBIDDEN, "需要插件管理权限");
    }
    next.run(request).await
}

struct PluginHost(Arc<Service>);

#[async_trait]
impl Host for PluginHost {
    fn http(&self) -> &Http {
        self.0.http()
    }
    async fn test_search(&self, request: SearchRequest, source: Source) -> Result<SearchResponse> {
        Ok(self.0.test_plugin_session(request, source).await?.render())
    }
}

async fn show(
    Extension(plugin): Extension<Arc<AccountPlugin>>,
    Path(param): Path<String>,
) -> Response {
    match plugin.show(&param) {
        AccountPage::Data(data) => Json(data).into_response(),
        AccountPage::Redirect(hash) => {
            let location = format!("/{}/{hash}", plugin.name);
            (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
        }
    }
}

async fn manage(
    State(service): State<Arc<Service>>,
    Extension(plugin): Extension<Arc<AccountPlugin>>,
    Path(id): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let body = match body {
        Ok(Json(value)) => Some(value),
        Err(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return fail(error.status(), "请求体过大");
        }
        Err(_) => None,
    };
    match plugin.manage(&PluginHost(service), id, body).await {
        Ok(data) => Json(data).into_response(),
        Err(_) => {
            tracing::warn!(plugin = plugin.name, "account management operation failed");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "管理操作未能完成")
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Save(Credentials),
    Logout,
    TestSearch { keyword: String },
}

#[derive(Serialize)]
struct Status {
    plugin: &'static str,
    state: &'static str,
}

impl Status {
    fn new(plugin: &'static str, source: Option<&Source>) -> Self {
        Self {
            plugin,
            state: match source {
                Some(source) if source.session_valid() => "configured",
                Some(_) => "expired",
                None => "unconfigured",
            },
        }
    }
}

async fn status(Extension(management): Extension<Arc<Management>>) -> Json<Vec<Status>> {
    Json(
        management
            .plugins
            .iter()
            .filter_map(|p| Some(Status::new(p.name, p.credentials()?.source().as_ref())))
            .collect(),
    )
}

async fn update(
    State(service): State<Arc<Service>>,
    Extension(management): Extension<Arc<Management>>,
    Path(plugin): Path<String>,
    body: Result<Json<Action>, JsonRejection>,
) -> Response {
    let Some((name, store)) = management
        .plugins
        .iter()
        .find(|p| p.name == plugin)
        .and_then(|p| Some((p.name, p.credentials()?)))
    else {
        return fail(StatusCode::NOT_FOUND, "插件未启用");
    };
    let credentials = match body {
        Ok(Json(Action::TestSearch { keyword })) => {
            return test_search(&service, name, store.source(), keyword).await;
        }
        Ok(Json(Action::Save(credentials))) => Some(credentials),
        Ok(Json(Action::Logout)) => None,
        Err(error) => return fail(error.status(), "无效的账号管理请求"),
    };
    match store.update(credentials).await {
        Ok(source) => Json(Status::new(name, source.as_ref())).into_response(),
        Err(SaveError::Invalid(message)) => fail(StatusCode::BAD_REQUEST, message),
        Err(SaveError::Write) => {
            tracing::warn!(plugin = name, "account state write failed");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "保存账号会话失败")
        }
    }
}

async fn test_search(
    service: &Arc<Service>,
    name: &str,
    source: Option<Source>,
    keyword: String,
) -> Response {
    let keyword = keyword.trim();
    if keyword.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "缺少搜索关键词");
    }
    let Some(source) = source.filter(|source| source.session_valid()) else {
        return fail(StatusCode::CONFLICT, "请先配置有效的会话");
    };
    let request = SearchRequest {
        kw: keyword.into(),
        src: "plugin".into(),
        res: "all".into(),
        plugins: vec![name.into()],
        refresh: true,
        ..Default::default()
    };
    let result = service.test_plugin_session(request, source.clone()).await;
    if !source.session_valid() {
        return fail(StatusCode::CONFLICT, "上游登录态已失效或已更新");
    }
    let Ok(view) = result else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "搜索服务暂不可用");
    };
    Json(view.render()).into_response()
}
