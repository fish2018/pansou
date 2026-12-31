use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME,
    html::{CHROME_124, clean, date_from_fields},
    management::{Host, Manager, Registration, Source, reject, success, valid_id},
    matches_keywords, query_password,
    state::{self as plugin_state, AccountDirectory, lock_directory, sync_directory},
};
use anyhow::{Result, ensure};
use async_trait::async_trait;
use dom_query::Document;
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record, SearchRequest, link_type};
use pansou_net::{Error, Http, SessionCookies};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::ErrorKind,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, LazyLock, PoisonError, RwLock},
    time::Duration,
};
use time::OffsetDateTime;
use tokio::{
    sync::{Mutex, Semaphore},
    time::{timeout, timeout_at},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use url::Url;

const MAX_BYTES: usize = 8 << 20;

pub struct Woniu {
    base: Url,
    login: Url,
    cookies: SessionCookies,
    scope: [u8; 16],
    revoked: CancellationToken,
    expires_at: i64,
}

impl Woniu {
    pub fn new(
        base: Url,
        cookies: SessionCookies,
        scope: [u8; 16],
        expires_at: i64,
    ) -> Result<Self, PluginError> {
        let login = base.join("user/login.html")?;
        Ok(Self {
            base,
            login,
            cookies,
            scope,
            revoked: CancellationToken::new(),
            expires_at,
        })
    }

    pub fn is_valid(&self) -> bool {
        !self.revoked.is_cancelled()
            && time::OffsetDateTime::now_utc().unix_timestamp() < self.expires_at
    }

    pub fn revoke(&self) {
        self.revoked.cancel();
    }

    pub async fn revoked(&self) {
        self.revoked.cancelled().await;
    }

    pub fn remaining_lifetime(&self) -> Duration {
        let seconds = self
            .expires_at
            .saturating_sub(time::OffsetDateTime::now_utc().unix_timestamp());
        Duration::from_secs(u64::try_from(seconds).unwrap_or_default())
    }

    pub async fn login(
        http: &Http,
        base: &Url,
        username: &str,
        password: &str,
    ) -> Result<SessionCookies, PluginError> {
        #[derive(Deserialize)]
        struct Login {
            code: i32,
        }

        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("user_name", username)
            .append_pair("user_pwd", password)
            .finish();
        let (body, cookies) = timeout(
            Duration::from_secs(30),
            http.login_form(
                base.join("user/login.html")?,
                &base.join("user/login/")?,
                CHROME_124,
                form,
            ),
        )
        .await
        .map_err(|_| PluginError::Timeout)??;
        if body.status != 200 {
            return Err(PluginError::Invalid);
        }
        let code = serde_json::from_slice::<Login>(&body.bytes)?.code;
        if code != 1 {
            return Err(PluginError::LoginRejected(code));
        }
        Ok(cookies)
    }

    async fn page(&self, http: &Http, url: Url) -> Result<pansou_net::Body, PluginError> {
        let result = timeout(
            Duration::from_secs(20),
            http.session_html(
                url,
                &self.base,
                &self.login,
                CHROME_124,
                &self.cookies,
                MAX_BYTES,
            ),
        )
        .await
        .map_err(|_| PluginError::Timeout)?;
        if matches!(result, Err(Error::SessionExpired)) {
            self.revoke();
        }
        let body = result?;
        if body.status != 200 {
            return Err(PluginError::Invalid);
        }
        Ok(body)
    }

    pub async fn verify(&self, http: &Http) -> Result<(), PluginError> {
        self.page(http, self.base.join("user/index.html")?).await?;
        Ok(())
    }

    pub async fn logout(&self, http: &Http) -> Result<(), PluginError> {
        self.page(http, self.base.join("user/logout.html")?).await?;
        Ok(())
    }

    async fn detail(
        &self,
        ctx: &SearchContext,
        url: Url,
        item: Record,
    ) -> Result<Record, PluginError> {
        let body = self.page(&ctx.http, url).await?;
        let doc =
            Document::from(std::str::from_utf8(&body.bytes).map_err(|_| PluginError::Invalid)?);
        if !doc.select_single(".pan-lock-box").is_empty() {
            self.revoke();
            return Err(Error::SessionExpired.into());
        }
        let row = detail(&doc, item, &self.base, ctx.tag_budget().as_deref_mut());
        if row.links.is_empty() {
            let text = doc.text();
            if text.contains("登录后可见") && text.contains("******") {
                self.revoke();
                return Err(Error::SessionExpired.into());
            }
            return Err(PluginError::Invalid);
        }
        Ok(row)
    }

    async fn run(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        if !self.is_valid() {
            return Err(Error::SessionExpired.into());
        }
        let mut target = self.base.join("vodsearch/-------------/")?;
        target.query_pairs_mut().append_pair("wd", keyword);
        let items = {
            let body = self.page(&ctx.http, target).await?;
            let doc =
                Document::from(std::str::from_utf8(&body.bytes).map_err(|_| PluginError::Invalid)?);
            cards(&doc, &self.base)
        };
        let lower = keyword.to_lowercase();
        let mut details = stream::iter(items)
            .map(|(url, row)| self.detail(ctx, url, row))
            .buffer_unordered(6);
        let mut failure = None;
        while let Some(result) = details.next().await {
            match result {
                Ok(row) if matches_keywords(&row, &lower) => ctx.publish(vec![row]).await?,
                Ok(_) => (),
                Err(err @ PluginError::Network(Error::SessionExpired)) => return Err(err),
                Err(err) => failure = Some(err),
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[async_trait]
impl AsyncPlugin for Woniu {
    fn name(&self) -> &str {
        MANAGEMENT.name
    }
    fn priority(&self) -> u8 {
        2
    }
    fn cache_scope(&self) -> Option<&[u8; 16]> {
        Some(&self.scope)
    }

    fn independent_session_batch(&self) -> bool {
        true
    }
    fn session_valid(&self) -> bool {
        self.is_valid()
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            _ = self.revoked() => Err(Error::SessionExpired.into()),
            result = timeout_at(ctx.background_deadline, self.run(ctx, keyword)) => result.map_err(|_| PluginError::Timeout)?,
        }
    }
}

fn cards(doc: &Document, base: &Url) -> Vec<(Url, Record)> {
    static ID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"/voddetail/([0-9]+)/?$").unwrap_or_else(|e| panic!("{e}")));
    let mut seen = HashSet::new();
    doc.select("a.video-card")
        .iter()
        .filter_map(|card| {
            let mut url = base.join(card.attr("href")?.trim()).ok()?;
            url.set_fragment(None);
            if url.origin() != base.origin()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return None;
            }
            let id = ID.captures(url.path())?;
            let title = card.attr_or("title", "");
            let title = if title.trim().is_empty() {
                card.select_single(".video-title").text()
            } else {
                title
            };
            if title.trim().is_empty() || !seen.insert(id[1].to_owned()) {
                return None;
            }
            let id = format!("woniu-{}", &id[1]);
            let note = card.select_single(".video-episode").text();
            let meta = clean(&card.select_single(".video-meta").text());
            let mut content = Vec::new();
            if !note.trim().is_empty() {
                content.push(format!("【{}】", note.trim()));
            }
            if !meta.is_empty() {
                content.push(meta);
            }
            let images = card
                .select_single(".video-poster img")
                .attr("src")
                .and_then(|src| image(base, &src))
                .into_iter()
                .collect();
            Some((
                url,
                Record {
                    message_id: id.clone(),
                    unique_id: id,
                    title: title.trim().into(),
                    content: content.join(" "),
                    images,
                    ..Default::default()
                },
            ))
        })
        .take(24)
        .collect()
}

fn image(base: &Url, value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let url = base.join(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.into())
}

fn share(raw: &str, title: &str) -> Option<Link> {
    static CODE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:提取码|访问码|密码)\s*[:：=]?\s*([0-9a-z]{3,12})")
            .unwrap_or_else(|e| panic!("{e}"))
    });
    let decoded = html_escape::decode_html_entities(raw);
    let raw = decoded.trim();
    let address = raw
        .split(|c: char| c.is_whitespace() || ['"', '\'', '<', '>'].contains(&c))
        .next()?
        .trim_end_matches(['.', ',', ';', '，', '。', '；']);
    if address.is_empty() || address.contains("******") {
        return None;
    }
    let url = Url::parse(address).ok()?;
    let kind = match url.scheme() {
        "http" | "https" if url.username().is_empty() && url.password().is_none() => {
            match url.host_str()? {
                "share.weiyun.com" => "weiyun",
                host if ["lanzou.com", "lanzoui.com", "lanzoux.com", "lanzoub.com"]
                    .iter()
                    .any(|domain| {
                        host == *domain
                            || host
                                .strip_suffix(domain)
                                .is_some_and(|prefix| prefix.ends_with('.'))
                    }) =>
                {
                    "lanzou"
                }
                _ => link_type(&url),
            }
        }
        "magnet" if url.query().is_some_and(|q| q.starts_with("xt=urn:btih:")) => "magnet",
        "ed2k" => "ed2k",
        _ => return None,
    };
    let mut password = query_password(&url, &["pwd", "password", "passcode", "code"]);
    if password.is_empty() {
        password = CODE
            .captures(raw)
            .map_or_else(String::new, |m| m[1].to_owned());
    }
    Some(Link {
        media_tags: Default::default(),
        kind: kind.into(),
        url: address.into(),
        password,
        datetime: ZERO_TIME.into(),
        work_title: title.into(),
    })
}

fn detail(
    doc: &Document,
    mut row: Record,
    base: &Url,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Record {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([0-9]{4})-([0-9]{2})-([0-9]{2})(?: ([0-9]{2}):([0-9]{2})(?::([0-9]{2}))?)?$")
            .unwrap_or_else(|e| panic!("{e}"))
    });
    let mut seen = HashSet::new();
    let mut evidence = crate::common::media_tags::LinkEvidence::default();
    for entry in doc.select(".pan-link-item").iter() {
        let label = clean(&entry.select_single(".pan-link-title").text());
        let label = if label.is_empty() {
            clean(&entry.select_single(".pan-link-name").text())
        } else {
            label
        };
        let title = if label.is_empty() {
            row.title.clone()
        } else if label.contains(&row.title) {
            label.clone()
        } else {
            format!("{} {label}", row.title)
        };
        let candidates = [
            entry.attr("data-pan-item"),
            entry.select_single("a.pan-link-btn").attr("href"),
            entry.select_single("[data-copy]").attr("data-copy"),
        ];
        let metadata = entry.select(".pan-link-meta");
        let link = candidates
            .into_iter()
            .flatten()
            .chain(metadata.iter().map(|meta| meta.text()))
            .filter_map(|candidate| share(&candidate, &title))
            .find(|link| {
                if let Some(budget) = &mut budget {
                    evidence.observe(&link.url, "", budget.read(&label, 512));
                }
                seen.insert(link.url.clone())
            });
        if let Some(link) = link {
            row.links.push(link);
        }
        if row.links.len() == 200 {
            break;
        }
    }
    let title = doc.select_single("h1.premium-title").text();
    if !title.trim().is_empty() {
        row.title = title.trim().into();
    }
    if let Some(budget) = budget {
        let fallback = (row.links.len() == 1)
            .then(|| budget.read(&row.title, 512))
            .flatten();
        evidence.apply_by_url(&mut row.links, fallback);
    }
    let plot = clean(&doc.select_single("#detailDescText").text());
    let plot = if plot.is_empty() {
        clean(&doc.select_single(".detail-desc-text").text())
    } else {
        plot
    };
    if !plot.is_empty() && plot != "暂无简介" {
        if !row.content.is_empty() {
            row.content.push(' ');
        }
        let mut chars = plot.chars();
        row.content.extend(chars.by_ref().take(300));
        if chars.next().is_some() {
            row.content.push_str("...");
        }
    }
    if row.images.is_empty() {
        row.images.extend(
            doc.select_single(".premium-poster img")
                .attr("src")
                .and_then(|src| image(base, &src)),
        );
    }
    row.tags = doc
        .select(".premium-tags-top .p-tag")
        .iter()
        .map(|tag| clean(&tag.text()))
        .filter(|tag| !tag.is_empty() && !tag.starts_with('★'))
        .collect();
    row.datetime = doc
        .select(".premium-meta-grid .meta-item")
        .iter()
        .find_map(|item| {
            let label = item.select_single(".m-label").text();
            if !label.contains("时间") {
                return None;
            }
            date_from_fields(DATE.captures(item.select_single(".m-val").text().trim())?)
        })
        .unwrap_or_else(|| ZERO_TIME.into());
    row
}

const DEFAULT_URL: &str = "https://wn4k.com";
const SCHEMA_VERSION: u8 = 1;
const CONFIG_FILE: &str = "woniu_config.json";
const LEGACY_STATE_FILE: &str = "state.json";
const BODY_LIMIT: usize = 8 << 10;
const RECORD_LIMIT: u64 = 32 << 10;
const STATE_LIMIT: u64 = 32 << 20;
const DEFAULT_COOKIE_LIFETIME: i64 = 30 * 24 * 60 * 60;

struct Management {
    root: PathBuf,
    _directory: Arc<AccountDirectory>,
    writes: Arc<Mutex<()>>,
    state: RwLock<LocalState>,
    logins: Semaphore,
    stop: CancellationToken,
    tasks: TaskTracker,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Site {
    version: u8,
    base_url: String,
    #[serde(default)]
    generation: [u8; 16],
}

#[derive(Serialize, Deserialize)]
struct Account {
    version: u8,
    created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<StoredSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expired: Option<SessionStatus>,
}

#[derive(Serialize, Deserialize)]
struct SessionStatus {
    username: String,
    login_at: i64,
    expires_at: i64,
}

#[derive(Serialize, Deserialize)]
struct StoredSession {
    status: SessionStatus,
    site: [u8; 16],
    scope: [u8; 16],
    cookies: SessionCookies,
}

struct LocalState {
    site: Site,
    revision: u64,
    sessions: BTreeMap<String, Arc<Woniu>>,
}

#[derive(Deserialize)]
struct LegacyState {
    site: Site,
    accounts: BTreeMap<String, Account>,
}

impl StoredSession {
    fn plugin(&self, site: &Site) -> Result<Option<Arc<Woniu>>> {
        if self.site != site.generation || self.status.expires_at <= now() {
            return Ok(None);
        }
        Ok(Some(Arc::new(Woniu::new(
            site.url()?,
            self.cookies.clone(),
            self.scope,
            self.status.expires_at,
        )?)))
    }
}

#[derive(Deserialize)]
struct Action {
    action: String,
    #[serde(default)]
    summary_only: bool,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    keyword: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

pub(super) const MANAGEMENT: Registration = Registration {
    name: "woniu",
    default_salt: "pansou_woniu_secret_2026",
    body_limit: BODY_LIMIT,
    optional: true,
    open: |directory| Ok(Arc::new(Management::open(directory)?)),
};

#[async_trait]
impl Manager for Management {
    fn session(&self) -> Option<Source> {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .sessions
            .values()
            .find(|plugin| plugin.is_valid())
            .map(|plugin| plugin.clone() as Source)
    }

    fn start(self: Arc<Self>, http: Arc<Http>) {
        let owner = self.clone();
        self.tasks.spawn(async move {
            owner
                .stop
                .run_until_cancelled(async {
                    let mut checks = tokio::time::interval_at(
                        tokio::time::Instant::now() + Duration::from_secs(120),
                        Duration::from_secs(3600),
                    );
                    checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        checks.tick().await;
                        let sessions = owner
                            .state
                            .read()
                            .unwrap_or_else(PoisonError::into_inner)
                            .sessions
                            .values()
                            .cloned()
                            .collect::<Vec<_>>();
                        for plugin in sessions {
                            if plugin.is_valid() {
                                let _ = plugin.verify(&http).await;
                            }
                        }
                    }
                })
                .await;
        });
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        for (id, plugin) in &state.sessions {
            self.watch(id.clone(), plugin.clone());
        }
    }

    async fn shutdown(&self) {
        self.stop.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }

    fn show(&self, id: &str) -> Value {
        json!({"success":true, "data":{"hash":id}})
    }

    fn invalid_id(&self) -> Value {
        reject("无效的hash参数")
    }

    async fn manage(
        self: Arc<Self>,
        host: &dyn Host,
        id: String,
        body: Option<Value>,
    ) -> Result<Value> {
        let Some(body) = body.and_then(|value| serde_json::from_value::<Action>(value).ok()) else {
            return Ok(reject("请求参数格式错误"));
        };
        match body.action.as_str() {
            "login" => self.login(host.http(), id, body).await,
            "logout" => self.logout(host.http(), id).await,
            "test_search" => self.test_search(host, &id, &body.keyword).await,
            _ => self.write(move |owner| owner.execute(&id, body)).await,
        }
    }
}

impl Management {
    fn open(directory: Arc<AccountDirectory>) -> Result<Self> {
        let root = directory.root.join(MANAGEMENT.name);
        plugin_state::private_directory(&root)?;
        let site = migrate_accounts(&directory.root, &root)?;
        let mut sessions = BTreeMap::new();
        for (id, path) in account_paths(&root, "")? {
            match Account::read(&path).and_then(|account| match account.and_then(|a| a.session) {
                Some(session) => session.plugin(&site),
                None => Ok(None),
            }) {
                Ok(Some(plugin)) => {
                    sessions.insert(id, plugin);
                }
                Ok(None) => (),
                Err(error) => tracing::warn!(%error, "Could not restore Woniu account"),
            }
        }
        Ok(Self {
            root,
            _directory: directory,
            writes: Arc::default(),
            state: RwLock::new(LocalState {
                site,
                revision: 0,
                sessions,
            }),
            logins: Semaphore::new(1),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        })
    }

    fn watch(self: &Arc<Self>, id: String, plugin: Arc<Woniu>) {
        let owner = self.clone();
        self.tasks.spawn(async move {
            tokio::select! {
                biased;
                _ = plugin.revoked() => (),
                _ = tokio::time::sleep(plugin.remaining_lifetime()) => plugin.revoke(),
                _ = owner.stop.cancelled() => return,
            }
            let expired = owner
                .write(move |owner| {
                    let state = owner.state.read().unwrap_or_else(PoisonError::into_inner);
                    if !state
                        .sessions
                        .get(&id)
                        .is_some_and(|current| Arc::ptr_eq(current, &plugin))
                    {
                        return Ok(());
                    }
                    drop(state);
                    if let Some(mut account) = Account::read(&account_path(&owner.root, &id))?
                        && let Some(saved) = account.session.take()
                    {
                        account.expired = Some(saved.status);
                        account.write(&owner.root, &id)?;
                    }
                    owner
                        .state
                        .write()
                        .unwrap_or_else(PoisonError::into_inner)
                        .sessions
                        .remove(&id);
                    Ok(())
                })
                .await;
            if expired.is_err() {
                tracing::warn!("Woniu expired session could not be persisted");
            }
        });
    }

    async fn write<T: Send + 'static>(
        self: &Arc<Self>,
        commit: impl FnOnce(&Arc<Self>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self.writes.clone().lock_owned().await;
        let owner = self.clone();
        // Retain the lock through the synchronous commit even on HTTP disconnect.
        self.tasks
            .spawn_blocking(move || {
                let _permit = permit;
                commit(&owner)
            })
            .await?
    }

    async fn login(self: &Arc<Self>, http: &Http, id: String, body: Action) -> Result<Value> {
        let username = body.username.trim().to_owned();
        if username.is_empty() || body.password.is_empty() {
            return Ok(reject("缺少用户名或密码"));
        }
        let Ok(_login) = self.logins.try_acquire() else {
            return Ok(reject("另一个登录正在进行"));
        };
        let (site, revision) = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            (state.site.clone(), state.revision)
        };
        let cookies = match Woniu::login(http, &site.url()?, &username, &body.password).await {
            Ok(cookies) => cookies,
            Err(error) => return Ok(upstream_error("登录失败", error)),
        };
        let login_at = now();
        let status = SessionStatus {
            username,
            login_at,
            expires_at: cookies
                .expires_at()
                .unwrap_or(login_at + DEFAULT_COOKIE_LIFETIME),
        };
        let saved = StoredSession {
            status,
            cookies,
            site: site.generation,
            scope: nonce()?,
        };
        let Some(plugin) = saved.plugin(&site)? else {
            return Ok(reject("站点返回的登录态已过期"));
        };
        if let Err(error) = plugin.verify(http).await {
            return Ok(upstream_error("登录态校验失败", error));
        }
        self.write(move |owner| {
            let state = owner.state.read().unwrap_or_else(PoisonError::into_inner);
            if state.revision != revision {
                return Ok(reject("站点或账号状态已变更，请重新登录"));
            }
            drop(state);
            let mut record =
                Account::read(&account_path(&owner.root, &id))?.unwrap_or_else(Account::pending);
            let response = success(
                "登录成功",
                json!({"hash":id, "username":saved.status.username,
                "status":"active", "login_time":format_time(saved.status.login_at)}),
            );
            record.session = Some(saved);
            record.expired = None;
            record.write(&owner.root, &id)?;
            let mut state = owner.state.write().unwrap_or_else(PoisonError::into_inner);
            state.revision = state.revision.wrapping_add(1);
            if let Some(old) = state.sessions.insert(id.clone(), plugin.clone()) {
                old.revoke();
            }
            drop(state);
            owner.watch(id, plugin);
            Ok(response)
        })
        .await
    }

    async fn logout(self: &Arc<Self>, http: &Http, id: String) -> Result<Value> {
        // The upstream may issue the same cookie on re-login. Avoid revoking
        // a login that is already in progress, and block new ones during logout.
        let remote = self.logins.try_acquire().ok();
        let (removed, session) = self
            .write(move |owner| {
                let removed = remove_record(&account_path(&owner.root, &id))?;
                let mut state = owner.state.write().unwrap_or_else(PoisonError::into_inner);
                state.revision = state.revision.wrapping_add(1);
                let session = state.sessions.remove(&id);
                if let Some(plugin) = &session {
                    plugin.revoke();
                }
                drop(state);
                Ok((removed, session))
            })
            .await?;
        if let (Some(plugin), Some(_permit)) = (session, remote) {
            let _ = plugin.logout(http).await;
        }
        Ok(if removed {
            success("已退出登录", json!({"status":"pending"}))
        } else {
            reject("账号不存在")
        })
    }

    async fn test_search(&self, host: &dyn Host, id: &str, keyword: &str) -> Result<Value> {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            return Ok(reject("缺少搜索关键词"));
        }
        let plugin = self
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .sessions
            .get(id)
            .filter(|plugin| plugin.is_valid())
            .cloned();
        let Some(plugin) = plugin else {
            return Ok(reject("请先登录账号"));
        };
        let request = SearchRequest {
            kw: keyword.into(),
            src: "plugin".into(),
            res: "results".into(),
            plugins: vec![MANAGEMENT.name.into()],
            ..Default::default()
        };
        let data = host.test_search(request, plugin.clone()).await?;
        if !plugin.is_valid() {
            return Ok(reject("登录态已失效，请重新登录"));
        }
        if data.results.is_empty() {
            match data.sources.get("plugin").map(|source| source.state) {
                Some("running" | "timed_out") => return Ok(reject("蜗牛站点搜索超时，请稍后重试")),
                Some("failed" | "cancelled" | "budget_exhausted") => {
                    return Ok(reject("蜗牛搜索失败"));
                }
                _ => (),
            }
        }
        Ok(success(
            "搜索成功",
            json!({
                "keyword": keyword,
                "total_results": data.results.len(),
                "total_links": data.results.iter().map(|row| row.links.len()).sum::<usize>(),
                "results": data.management_results(),
                "sources": data.sources,
            }),
        ))
    }

    fn execute(&self, id: &str, body: Action) -> Result<Value> {
        let site = self
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .site
            .clone();
        Ok(match body.action.as_str() {
            "get_config" => success(
                "获取成功",
                json!({"base_url":site.base_url, "default_url":DEFAULT_URL}),
            ),
            "update_config" => {
                let base_url = match normalize_url(&body.base_url) {
                    Ok(url) => url,
                    Err(message) => return Ok(reject(message)),
                };
                if site.base_url != base_url {
                    let next = Site {
                        version: SCHEMA_VERSION,
                        base_url: base_url.clone(),
                        generation: nonce()?,
                    };
                    next.write(&self.root)?;
                    let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
                    state.revision = state.revision.wrapping_add(1);
                    state.site = next;
                    for plugin in state.sessions.values() {
                        plugin.revoke();
                    }
                }
                success("站点地址已更新", json!({"base_url":base_url}))
            }
            "get_status" => {
                let record = match Account::read(&account_path(&self.root, id))? {
                    Some(record) => record,
                    None if body.summary_only => Account::pending(),
                    None => {
                        let pending = Account::pending();
                        pending.write(&self.root, id)?;
                        pending
                    }
                };
                let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
                let logged_in = state
                    .sessions
                    .get(id)
                    .is_some_and(|plugin| plugin.is_valid());
                let status = record
                    .session
                    .as_ref()
                    .map(|saved| &saved.status)
                    .or(record.expired.as_ref());
                success(
                    "获取成功",
                    json!({"hash":id, "logged_in":logged_in,
                    "status": if logged_in { "active" } else if status.is_some() { "expired" } else { "pending" },
                    "username":status.map_or("", |status| &status.username),
                    "login_time":status.map_or_else(String::new, |status| format_time(status.login_at)),
                    "expire_time":status.map_or_else(String::new, |status| format_time(status.expires_at)),
                    "expires_in_days":status.map_or(0, |status| (status.expires_at.saturating_sub(now()) / 86400).max(0)),
                    "last_error":if !logged_in && status.is_some() { "登录态已失效，请重新登录" } else { "" },
                    "account_count": state.sessions.values().filter(|plugin| plugin.is_valid()).count()}),
                )
            }
            "" => reject("缺少action字段"),
            _ => reject("未知的操作类型"),
        })
    }
}

impl Account {
    fn pending() -> Self {
        Self {
            version: SCHEMA_VERSION,
            created_at: now(),
            session: None,
            expired: None,
        }
    }

    fn read(path: &FsPath) -> Result<Option<Self>> {
        let account: Option<Self> = read_record(path)?;
        if let Some(account) = &account {
            ensure!(
                account.version == SCHEMA_VERSION,
                "unknown Woniu account version"
            );
        }
        Ok(account)
    }
    fn write(&self, root: &FsPath, id: &str) -> Result<()> {
        plugin_state::write_record(root, &format!("{id}.json"), self, RECORD_LIMIT)
    }
}

impl Site {
    fn write(&self, root: &FsPath) -> Result<()> {
        plugin_state::write_record(root, CONFIG_FILE, self, RECORD_LIMIT)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == SCHEMA_VERSION,
            "unknown Woniu configuration version"
        );
        ensure!(
            normalize_url(&self.base_url).is_ok(),
            "invalid Woniu site configuration"
        );
        Ok(())
    }

    fn load(primary: &FsPath, backup: &FsPath) -> Result<(Option<Self>, bool)> {
        let read = |path| -> Result<Option<Self>> {
            let site: Option<Self> = read_record(path)?;
            if let Some(site) = &site
                && site.version == SCHEMA_VERSION
            {
                ensure!(
                    normalize_url(&site.base_url).is_ok(),
                    "invalid Woniu site configuration"
                );
            }
            Ok(site)
        };
        let (site, recovered) = match read(primary) {
            Ok(Some(site)) => (Some(site), false),
            current => match read(backup)? {
                Some(previous) => (Some(previous), true),
                None => (current?, false),
            },
        };
        if let Some(site) = &site {
            site.validate()?;
        }
        if recovered {
            tracing::warn!("restoring previous Woniu site configuration");
        }
        Ok((site, recovered))
    }

    fn url(&self) -> Result<Url> {
        Ok(Url::parse(&format!(
            "{}/",
            self.base_url.trim_end_matches('/')
        ))?)
    }
}

fn nonce() -> Result<[u8; 16]> {
    let mut id = [0; 16];
    getrandom::fill(&mut id)
        .map_err(|_| anyhow::anyhow!("Woniu session random generation failed"))?;
    Ok(id)
}

fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

fn format_time(unix: i64) -> String {
    let Ok(date) = OffsetDateTime::from_unix_timestamp(unix) else {
        return String::new();
    };
    format!(
        "{} {:02}:{:02}:{:02}",
        date.date(),
        date.hour(),
        date.minute(),
        date.second()
    )
}

fn upstream_error(stage: &str, error: PluginError) -> Value {
    let reason = match error {
        PluginError::Timeout | PluginError::Network(pansou_net::Error::Timeout) => {
            "站点响应超时".into()
        }
        PluginError::RateLimited => "站点限流".into(),
        PluginError::LoginRejected(1003) => {
            "站点未能验证账号，请核对蜗牛站点的用户名和密码（1003）".into()
        }
        PluginError::LoginRejected(1004) => "蜗牛站点限制了该账号访问（1004）".into(),
        PluginError::LoginRejected(code) => format!("站点拒绝登录（{code}）"),
        PluginError::Network(pansou_net::Error::Http(ref err)) if err.is_timeout() => {
            "站点响应超时".into()
        }
        PluginError::Network(pansou_net::Error::Http(ref err)) => err.status().map_or_else(
            || "站点连接失败".into(),
            |status| format!("站点返回 HTTP {status}"),
        ),
        PluginError::Network(pansou_net::Error::SessionExpired) => "站点未提供有效会话".into(),
        PluginError::Json(_) => "站点返回了非预期的登录响应".into(),
        _ => "站点拒绝请求或响应无效".into(),
    };
    tracing::warn!(stage, reason = %reason, "Woniu upstream request failed");
    reject(&format!("{stage}：{reason}"))
}

fn normalize_url(raw: &str) -> std::result::Result<String, &'static str> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("站点地址不能为空");
    }
    let candidate = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    const INVALID: &str = "站点地址格式不正确，请填写完整地址，例如 https://wn4k.com";
    let url = Url::parse(&candidate).map_err(|_| INVALID)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.as_str().len() > 2048
    {
        return Err(INVALID);
    }
    Ok(url.as_str().trim_end_matches('/').into())
}

fn read_record<T: serde::de::DeserializeOwned>(path: &FsPath) -> Result<Option<T>> {
    plugin_state::read_record(path, RECORD_LIMIT)
}

fn account_path(root: &FsPath, id: &str) -> PathBuf {
    root.join(format!("{id}.json"))
}

fn account_paths(root: &FsPath, prefix: &str) -> Result<Vec<(String, PathBuf)>> {
    let mut records = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(prefix))
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| valid_id(id))
        else {
            continue;
        };
        ensure!(entry.file_type()?.is_file(), "Invalid Woniu account record");
        records.push((id.to_owned(), entry.path()));
    }
    Ok(records)
}

fn remove_record(path: &FsPath) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                sync_directory(parent)?;
            }
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn migrate_accounts(parent: &FsPath, root: &FsPath) -> Result<Site> {
    let state_path = root.join(LEGACY_STATE_FILE);
    let aggregate = plugin_state::read_record::<LegacyState>(&state_path, STATE_LIMIT)?;
    let current: Option<Site> = read_record(&root.join(CONFIG_FILE))?;
    if let Some(site) = &current {
        site.validate()?;
    }
    let legacy = parent.with_file_name("woniu-rust-v1");
    let legacy_lock = match fs::symlink_metadata(&legacy) {
        Ok(_) => Some(lock_directory(&legacy)?),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let mut records = Vec::new();
    let mut configs = Vec::new();
    for (directory, prefix) in std::iter::once((parent, "woniu-"))
        .chain(legacy_lock.iter().map(|_| (legacy.as_path(), "")))
    {
        records.extend(account_paths(directory, prefix)?);
        configs.push((
            directory.join(format!("{prefix}config.json")),
            directory.join(format!("{prefix}config.previous.json")),
        ));
    }

    let (legacy_site, accounts) = if let Some(state) = aggregate {
        // The aggregate was authoritative while its old files were being removed.
        for (id, account) in &state.accounts {
            ensure!(valid_id(id), "Invalid Woniu account identifier");
            ensure!(
                account.version == SCHEMA_VERSION,
                "unknown Woniu account version"
            );
        }
        state.site.validate()?;
        (Some(state.site), state.accounts)
    } else {
        let mut site: Option<Site> = None;
        let mut recovered = false;
        for (primary, backup) in &configs {
            if let (Some(candidate), from_backup) = Site::load(primary, backup)? {
                if let Some(existing) = &site {
                    ensure!(
                        existing == &candidate,
                        "Conflicting legacy Woniu site settings"
                    );
                }
                site = Some(candidate);
                recovered |= from_backup;
            }
        }
        if let Some(site) = &mut site
            && (recovered || site.generation == [0; 16])
        {
            site.generation = match &current {
                Some(current) => current.generation,
                None => nonce()?,
            };
        }
        let mut accounts = BTreeMap::new();
        for (id, path) in &records {
            if let Some(account) = Account::read(path)?
                && let Some(existing) = accounts.insert(id.clone(), account)
            {
                ensure!(
                    serde_json::to_value(existing)? == serde_json::to_value(&accounts[id])?,
                    "Conflicting legacy Woniu accounts"
                );
            }
        }
        (site, accounts)
    };

    if let (Some(current), Some(legacy)) = (&current, &legacy_site) {
        ensure!(
            current == legacy,
            "Conflicting Woniu site settings during migration"
        );
    }
    for (id, account) in &accounts {
        match Account::read(&account_path(root, id))? {
            Some(existing) => ensure!(
                serde_json::to_value(existing)? == serde_json::to_value(account)?,
                "Conflicting Woniu account during migration"
            ),
            None => account.write(root, id)?,
        }
    }
    if current.is_none()
        && let Some(site) = &legacy_site
    {
        site.write(root)?;
    }
    for path in records
        .into_iter()
        .map(|(_, path)| path)
        .chain(configs.into_iter().flat_map(|(a, b)| [b, a]))
    {
        remove_record(&path)?;
    }
    if legacy_lock.is_some() {
        let mut entries = fs::read_dir(&legacy)?;
        if entries
            .next()
            .transpose()?
            .is_some_and(|entry| entry.file_name() == "state.lock")
            && entries.next().transpose()?.is_none()
        {
            remove_record(&legacy.join("state.lock"))?;
            fs::remove_dir(&legacy)?;
            if let Some(path) = legacy.parent() {
                sync_directory(path)?;
            }
        }
    }
    remove_record(&state_path)?;
    Ok(current.or(legacy_site).unwrap_or(Site {
        version: SCHEMA_VERSION,
        base_url: DEFAULT_URL.into(),
        generation: [0; 16],
    }))
}
