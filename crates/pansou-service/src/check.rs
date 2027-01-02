use crate::magnet::{self, Magnets, Mode, Plan};
use aes::Aes128;
use base64::{Engine, engine::general_purpose::STANDARD};
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use futures_util::{StreamExt, stream};
use md5::{Digest, Md5};
use moka::future::Cache;
use pansou_cache::{CheckEntry, CheckStore};
use pansou_core::MagnetActivity;
use pansou_core::{Budget, LinkStatus, LinkValidity, fragment_password_115, null_default};
use pansou_net::{CheckClient, Limits, ProxyConfig};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

const CLASSIFICATION_VERSION: u8 = 1;
const UNKNOWN_SUMMARY: &str = "无法确认链接状态";

const CHECK_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";

#[derive(Debug, Default, Deserialize)]
pub struct CheckItem {
    pub disk_type: String,
    pub url: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub source: String,
    pub magnet_activity: Option<Mode>,
    pub activity_plan: Option<Plan>,
    #[serde(default)]
    pub magnet_details: bool,
}

#[derive(Debug, Deserialize)]
pub struct CheckRequest {
    #[serde(default)]
    pub items: Vec<CheckItem>,
    #[serde(default)]
    pub view_token: String,
    #[serde(default)]
    pub proxy: String,
    #[serde(default)]
    pub proxy_url: String,
}

#[derive(Serialize)]
pub struct StatusResponse {
    pub results: Vec<StatusItem>,
}
#[derive(Serialize)]
pub struct StatusItem {
    #[serde(flatten)]
    pub validity: LinkValidity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<MagnetActivity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_plan: Option<Plan>,
}
impl std::ops::Deref for StatusItem {
    type Target = LinkValidity;
    fn deref(&self) -> &Self::Target {
        &self.validity
    }
}

#[derive(Debug, Serialize)]
pub struct CheckResponse {
    pub results: Vec<CheckResult>,
}

#[derive(Debug, Serialize)]
pub struct CheckResult {
    pub disk_type: String,
    pub url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub normalized_url: String,
    pub state: &'static str,
    pub cache_hit: bool,
    pub checked_at: u128,
    pub expires_at: u128,
    pub validity: LinkValidity,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<MagnetActivity>,
}

#[derive(Debug, thiserror::Error)]
pub enum CheckRequestError {
    #[error("items must contain between 1 and 256 links")]
    ItemCount,
    #[error("each item requires disk_type and url")]
    MissingItemField,
    #[error("invalid magnet activity options")]
    Activity,
    #[error("invalid proxy URL")]
    Proxy,
}

impl CheckRequest {
    fn validated_proxy(&self) -> Result<&str, CheckRequestError> {
        if !(1..=256).contains(&self.items.len()) {
            return Err(CheckRequestError::ItemCount);
        }
        if self
            .items
            .iter()
            .any(|item| item.disk_type.trim().is_empty() || item.url.trim().is_empty())
        {
            return Err(CheckRequestError::MissingItemField);
        }
        if self.items.iter().any(|i| {
            (i.magnet_activity.is_some() && i.disk_type != "magnet")
                || (i.activity_plan.is_some() && i.magnet_activity.is_none())
        }) {
            return Err(CheckRequestError::Activity);
        }
        let proxy = if self.proxy_url.trim().is_empty() {
            self.proxy.trim()
        } else {
            self.proxy_url.trim()
        };
        if !proxy.is_empty() {
            ProxyConfig::parse_override(proxy).map_err(|_| CheckRequestError::Proxy)?;
        }
        Ok(proxy)
    }
}

#[derive(Clone)]
struct CachedResult {
    classification_version: u8,
    from_disk: bool,
    state: &'static str,
    summary: String,
    checked_at: u128,
    expires_at: u128,
}

#[derive(Clone, Hash, Eq, PartialEq)]
struct CheckKey {
    proxy: Arc<str>,
    disk_type: String,
    url: String,
    password: String,
}

impl CheckKey {
    fn new(proxy: &Arc<str>, disk_type: &str, url: String, password: &str) -> Self {
        Self {
            proxy: Arc::clone(proxy),
            disk_type: disk_type.to_owned(),
            url,
            password: password.to_owned(),
        }
    }
}

pub(crate) struct StatusLookup<'a> {
    service: &'a CheckService,
    proxy: Arc<str>,
    seen: HashMap<CheckKey, LinkValidity>,
    scans_left: usize,
    bytes_left: usize,
}

impl StatusLookup<'_> {
    pub(crate) async fn get(&mut self, disk_type: &str, url: &str, password: &str) -> LinkValidity {
        if self.scans_left == 0 {
            return LinkValidity::default();
        }
        self.scans_left -= 1;
        // URL serialization can percent-encode each input byte and may copy
        // the password into both the query and the separate key field.
        let bytes = 256 + disk_type.len() + 3 * url.len() + 4 * password.len();
        if bytes > self.bytes_left {
            return LinkValidity::default();
        }
        // Bound normalization work, including repeated raw URLs and expanded passwords.
        self.bytes_left -= bytes;
        let normalized = normalize_link(disk_type, url, password);
        let key = CheckKey::new(&self.proxy, disk_type, normalized, password);
        if let Some(status) = self.seen.get(&key) {
            return if status.expires_at.is_some_and(|end| end <= now_ms()) {
                LinkValidity::default()
            } else {
                *status
            };
        }
        if self.seen.len() == 4096 {
            return LinkValidity::default();
        }
        let status = self
            .service
            .results
            .get(&key)
            .await
            .map_or_else(LinkValidity::default, |entry| entry.validity());
        self.seen.insert(key, status);
        status
    }
}

impl CachedResult {
    fn validity(&self) -> LinkValidity {
        if self.classification_version != CLASSIFICATION_VERSION || self.expires_at <= now_ms() {
            return LinkValidity::default();
        }
        let status = match self.state {
            "ok" => LinkStatus::Valid,
            "bad" => LinkStatus::Invalid,
            _ => return LinkValidity::default(),
        };
        LinkValidity {
            status,
            checked_at: Some(self.checked_at),
            expires_at: Some(self.expires_at),
        }
    }

    fn restore(entry: CheckEntry) -> Option<Self> {
        let state = match entry.state.as_str() {
            "ok" => "ok",
            "bad" => "bad",
            "locked" => "locked",
            "unsupported" => "unsupported",
            _ => return None,
        };
        let now = now_ms();
        if entry.checked_at > now
            || entry.expires_at <= now
            || entry.expires_at - entry.checked_at != check_ttl(state).as_millis()
        {
            return None;
        }
        Some(Self {
            classification_version: entry.classification_version,
            from_disk: true,
            state,
            summary: entry.summary,
            checked_at: entry.checked_at,
            expires_at: entry.expires_at,
        })
    }
}

struct CheckExpiry;

impl moka::Expiry<CheckKey, CachedResult> for CheckExpiry {
    fn expire_after_create(
        &self,
        _key: &CheckKey,
        value: &CachedResult,
        _created_at: std::time::Instant,
    ) -> Option<Duration> {
        let remaining = value.expires_at.saturating_sub(now_ms());
        Some(Duration::from_millis(remaining as u64))
    }
}

pub struct CheckService {
    pub(super) magnets: Option<Magnets>,
    pub(super) disk: Option<CheckStore>,
    uc_api: CloudDriveApi<'static>,
    limits: Arc<Limits>,
    proxy: ProxyConfig,
    default_proxy_scope: String,
    idle_per_host: usize,
    idle_timeout: Duration,
    results: Cache<CheckKey, CachedResult>,
    clients: Cache<Arc<str>, CheckClient>,
}

impl Default for CheckService {
    fn default() -> Self {
        let budget = Budget::from_env(1, true);
        Self::with_limits(
            Arc::new(Limits::new(32, &budget)),
            &budget,
            ProxyConfig::from_env(),
        )
    }
}

impl CheckService {
    pub(super) fn usage(&self) -> (u64, u64) {
        (
            self.results.weighted_size() + self.magnets.as_ref().map_or(0, Magnets::usage),
            self.clients.entry_count(),
        )
    }
    pub(super) fn with_limits(limits: Arc<Limits>, budget: &Budget, proxy: ProxyConfig) -> Self {
        let default_proxy_scope = match proxy.scope("") {
            Some(scope) => format!("default-v2:{}", hex::encode(scope)),
            None => "direct-v2".to_owned(),
        };
        let reserved = (budget.check_cache_bytes / 8).min(1 << 20);
        let magnets = Magnets::configured(limits.clone(), reserved, &proxy);
        let ordinary_bytes =
            budget.check_cache_bytes - if magnets.is_some() { reserved } else { 0 };
        Self {
            magnets,
            disk: None,
            uc_api: UC_API,
            limits,
            proxy,
            default_proxy_scope,
            idle_per_host: budget.idle_per_host.min(2),
            idle_timeout: Duration::from_secs(budget.idle_timeout_seconds),
            results: Cache::builder()
                .max_capacity(ordinary_bytes as u64)
                .weigher(|key: &CheckKey, value: &CachedResult| {
                    let size = 256
                        + key.proxy.len()
                        + key.disk_type.len()
                        + key.url.len()
                        + key.password.len()
                        + value.summary.len();
                    u32::try_from(size).unwrap_or(u32::MAX)
                })
                .expire_after(CheckExpiry)
                .build(),
            clients: Cache::builder()
                .max_capacity(budget.proxy_clients as u64)
                .time_to_live(Duration::from_secs(10 * 60))
                .build(),
        }
    }
}

impl CheckService {
    fn proxy_scope<'a>(&'a self, proxy: &'a str) -> Cow<'a, str> {
        if proxy.is_empty() {
            // Legacy entries for an empty override may have used a system proxy.
            return Cow::Borrowed(&self.default_proxy_scope);
        }
        // Retain existing explicit-proxy keys when the routing policy is unchanged.
        if self.proxy.has_bypass()
            && let Some(scope) = self.proxy.scope(proxy)
        {
            return Cow::Owned(format!("override-v2:{}", hex::encode(scope)));
        }
        Cow::Borrowed(proxy)
    }

    pub async fn check_status(
        &self,
        request: CheckRequest,
    ) -> Result<StatusResponse, CheckRequestError> {
        self.check_status_for(request, None).await
    }
    pub(super) async fn check_status_for(
        &self,
        request: CheckRequest,
        user: Option<&str>,
    ) -> Result<StatusResponse, CheckRequestError> {
        let proxy = request.validated_proxy()?;
        let mut lookup = self.status_lookup(proxy);
        // The HTTP body limit already bounds a batch. Allow for URL encoding
        // without changing the result for large yet valid duplicate items.
        lookup.bytes_left = usize::MAX;
        let mut results = Vec::with_capacity(request.items.len());
        for item in &request.items {
            results.push(if item.magnet_activity.is_some() {
                magnet::status(self.magnets.as_ref(), user, item, proxy)
            } else {
                StatusItem {
                    validity: lookup.get(&item.disk_type, &item.url, &item.password).await,
                    activity: None,
                    activity_plan: None,
                }
            });
        }
        Ok(StatusResponse { results })
    }

    pub(crate) fn status_lookup(&self, proxy: &str) -> StatusLookup<'_> {
        StatusLookup {
            service: self,
            proxy: proxy.into(),
            seen: HashMap::new(),
            scans_left: 8192,
            bytes_left: 1 << 20,
        }
    }

    pub async fn check_links(
        &self,
        request: CheckRequest,
    ) -> Result<CheckResponse, CheckRequestError> {
        self.check_links_for(request, None).await
    }
    pub(super) async fn check_links_for(
        &self,
        request: CheckRequest,
        user: Option<&str>,
    ) -> Result<CheckResponse, CheckRequestError> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(3500);
        let proxy: Arc<str> = request.validated_proxy()?.into();
        let (magnets, ordinary): (Vec<_>, Vec<_>) = request
            .items
            .into_iter()
            .enumerate()
            .partition(|(_, item)| item.magnet_activity.is_some());
        if ordinary.is_empty() {
            return Ok(CheckResponse {
                results: magnet::check(self.magnets.as_ref(), user, &proxy, magnets, deadline)
                    .await
                    .into_iter()
                    .map(|(_, r)| r)
                    .collect(),
            });
        }
        // Validate and pin the entire batch to one route, including cache hits.
        let client = self.client(&proxy).await?;
        let scope = self.proxy_scope(&proxy);
        let checks = stream::iter(ordinary)
            .map(|(index, item)| {
                let proxy = &proxy;
                let client = &client;
                let scope = scope.as_ref();
                async move {
                    let normalized = normalize(&item);
                    let key =
                        CheckKey::new(proxy, &item.disk_type, normalized.clone(), &item.password);
                    // A caller joining a pending check hasn't read a cached result.
                    let cached = self.results.get(&key).await;
                    let (value, cache_hit) = match cached {
                        Some(value) => (value, true),
                        None => match self
                            .results
                            .try_get_with(key, self.load(client, scope, &item, &normalized))
                            .await
                        {
                            Ok(value) => {
                                let hit = value.from_disk;
                                (value, hit)
                            }
                            Err(uncertain) => (Arc::unwrap_or_clone(uncertain), false),
                        },
                    };
                    let validity = value.validity();
                    (
                        index,
                        CheckResult {
                            disk_type: item.disk_type,
                            url: item.url,
                            normalized_url: normalized,
                            state: value.state,
                            cache_hit,
                            checked_at: value.checked_at,
                            // Match the Go API's client-side lifetime for uncertain checks.
                            expires_at: if value.state == "uncertain" {
                                value.checked_at + Duration::from_secs(30 * 60).as_millis()
                            } else {
                                value.expires_at
                            },
                            summary: value.summary,
                            activity: None,
                            validity,
                        },
                    )
                }
            })
            .buffer_unordered(32)
            .collect::<Vec<_>>();
        let (mut results, activity) = tokio::join!(
            checks,
            magnet::check(self.magnets.as_ref(), user, &proxy, magnets, deadline)
        );
        results.extend(activity);
        results.sort_unstable_by_key(|(index, _)| *index);
        Ok(CheckResponse {
            results: results.into_iter().map(|(_, result)| result).collect(),
        })
    }
    async fn client(&self, proxy: &Arc<str>) -> Result<CheckClient, CheckRequestError> {
        self.clients
            .try_get_with(Arc::clone(proxy), async {
                let builder = reqwest::Client::builder()
                    .pool_max_idle_per_host(self.idle_per_host)
                    .pool_idle_timeout(self.idle_timeout)
                    .timeout(Duration::from_secs(8));
                let builder = self.proxy.apply_for_check(builder, proxy).await?;
                CheckClient::new(builder, self.limits.clone())
            })
            .await
            .map_err(|_| CheckRequestError::Proxy)
    }

    async fn load(
        &self,
        client: &CheckClient,
        scope: &str,
        item: &CheckItem,
        normalized: &str,
    ) -> Result<CachedResult, CachedResult> {
        let disk_key = self.disk.as_ref().map(|disk| {
            // Recheck only providers whose verification protocol has changed.
            let protocol = match item.disk_type.as_str() {
                "aliyun" => "aliyun/share-password",
                "tianyi" => "tianyi/access-code",
                "uc" => "uc/share-detail",
                "quark" => "quark/share-detail",
                "guangya" => "guangya/files",
                other => other,
            };
            let current = format!("{protocol}/classification-{CLASSIFICATION_VERSION}");
            (disk, disk.key(scope, &current, normalized, &item.password))
        });
        if let Some((disk, key)) = &disk_key
            && let Some(value) = disk.get(key).await.and_then(CachedResult::restore)
            && value.classification_version == CLASSIFICATION_VERSION
        {
            return Ok(value);
        }
        let value = self.run_check(client, item, normalized).await?;
        if let Some((disk, key)) = disk_key
            && let Err(error) = disk
                .put(
                    key,
                    value.state,
                    &value.summary,
                    value.checked_at,
                    value.expires_at,
                    value.classification_version,
                )
                .await
        {
            tracing::warn!(%error, "check cache write failed");
        }
        Ok(value)
    }

    async fn run_check(
        &self,
        client: &CheckClient,
        item: &CheckItem,
        normalized: &str,
    ) -> Result<CachedResult, CachedResult> {
        let (state, summary) = match item.disk_type.as_str() {
            "123" => check_123(client, normalized).await,
            "aliyun" => {
                check_aliyun_at(
                    client,
                    normalized,
                    &item.password,
                    "https://api.aliyundrive.com",
                )
                .await
            }
            "quark" => check_cloud_drive(client, normalized, &QUARK_API).await,
            "uc" => check_cloud_drive(client, normalized, &self.uc_api).await,
            "guangya" => {
                check_guangya_at(
                    client,
                    normalized,
                    "https://api.guangyapan.com/nd.bizuserres.s/v1",
                )
                .await
            }
            "baidu" => check_baidu(client, normalized).await,
            "tianyi" => check_tianyi(client, normalized, &item.password).await,
            "115" => check_115(client, normalized, &item.password).await,
            "xunlei" => check_xunlei(client, normalized, &item.password).await,
            "mobile" => check_mobile(client, normalized, &item.password).await,
            _ => ("unsupported", "当前平台暂不支持检测".to_owned()),
        };
        cache_result(state, summary, CLASSIFICATION_VERSION)
    }
}

fn check_ttl(state: &str) -> Duration {
    match state {
        "ok" | "unsupported" => Duration::from_secs(24 * 60 * 60),
        "bad" => Duration::from_secs(6 * 60 * 60),
        "locked" => Duration::from_secs(12 * 60 * 60),
        _ => Duration::ZERO,
    }
}

fn cache_result(
    state: &'static str,
    summary: String,
    classification_version: u8,
) -> Result<CachedResult, CachedResult> {
    let ttl = check_ttl(state);
    let checked_at = now_ms();
    let value = CachedResult {
        classification_version,
        from_disk: false,
        state,
        summary,
        checked_at,
        expires_at: checked_at + ttl.as_millis(),
    };
    // Moka shares Err with current waiters but never inserts it into the cache.
    if ttl.is_zero() { Err(value) } else { Ok(value) }
}

async fn check_xunlei(
    client: &CheckClient,
    normalized: &str,
    fallback_password: &str,
) -> (&'static str, String) {
    let Some((share_id, password)) = xunlei_share_info(normalized, fallback_password) else {
        return ("uncertain", "无法解析分享地址".to_owned());
    };
    check_xunlei_at(
        client,
        &share_id,
        &password,
        "https://xluser-ssl.xunlei.com/v1/shield/captcha/init",
        "https://api-pan.xunlei.com/drive/v1/share",
    )
    .await
}

async fn check_xunlei_at(
    client: &CheckClient,
    share_id: &str,
    password: &str,
    captcha_endpoint: &str,
    share_endpoint: &str,
) -> (&'static str, String) {
    let captcha_token = fetch_xunlei_captcha_token(client, captcha_endpoint).await;
    let Ok(mut url) = Url::parse(share_endpoint) else {
        return ("uncertain", "请求地址构造失败".to_owned());
    };
    url.query_pairs_mut()
        .append_pair("share_id", share_id)
        .append_pair("pass_code", password)
        .append_pair("limit", "100")
        .append_pair("pass_code_token", "")
        .append_pair("page_token", "")
        .append_pair("thumbnail_size", "SIZE_SMALL");
    let mut request = client
        .get(url)
        .header("accept", "*/*")
        .header("content-type", "application/json")
        .header("origin", "https://pan.xunlei.com")
        .header("referer", "https://pan.xunlei.com/")
        .header("user-agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36")
        .header("x-client-id", "ZUBzD9J_XPXfn7f7")
        .header("x-device-id", "5505bd0cab8c9469b98e5891d9fb3e0d");
    if !captcha_token.is_empty() {
        request = request.header("x-captcha-token", captcha_token);
    }
    let response = match client.send(request).await {
        Ok(response) => response,
        Err(_) => return ("uncertain", "请求失败".to_owned()),
    };
    let status = response.status();
    if status.is_server_error() {
        return ("uncertain", "请求受限".to_owned());
    }
    let (_, body) = match read_limited(response).await {
        Ok(value) => value,
        Err(summary) => return ("uncertain", summary),
    };
    let result = classify_xunlei(&body.bytes);
    if !status.is_success()
        && (result.0 == "ok" || !body.bytes.trim_ascii_start().starts_with(b"{"))
    {
        return ("uncertain", "请求受限".to_owned());
    }
    result
}

async fn fetch_xunlei_captcha_token(client: &CheckClient, endpoint: &str) -> String {
    let client_id = "ZUBzD9J_XPXfn7f7";
    let device_id = "5505bd0cab8c9469b98e5891d9fb3e0d";
    let client_version = "1.10.0.2633";
    let package_name = "com.xunlei.browser";
    let timestamp = now_ms().to_string();
    let mut content = format!("{client_id}{client_version}{package_name}{device_id}{timestamp}");
    for part in [
        "uWRwO7gPfdPB/0NfPtfQO+71",
        "F93x+qPluYy6jdgNpq+lwdH1ap6WOM+nfz8/V",
        "0HbpxvpXFsBK5CoTKam",
        "dQhzbhzFRcawnsZqRETT9AuPAJ+wTQso82mRv",
        "SAH98AmLZLRa6DB2u68sGhyiDh15guJpXhBzI",
        "unqfo7Z64Rie9RNHMOB",
        "7yxUdFADp3DOBvXdz0DPuKNVT35wqa5z0DEyEvf",
        "RBG",
        "ThTWPG5eC0UBqlbQ+04nZAptqGCdpv9o55A",
    ] {
        let digest = Md5::digest(format!("{content}{part}"));
        content = hex::encode(digest);
    }
    let payload = serde_json::json!({
        "action": "get:/drive/v1/share",
        "captcha_token": "",
        "client_id": client_id,
        "device_id": device_id,
        "meta": {
            "timestamp": timestamp,
            "captcha_sign": format!("1.{content}"),
            "client_version": client_version,
            "package_name": package_name
        },
        "redirect_uri": "xlaccsdk01://xunlei.com/callback?state=harbor"
    });
    let response = match client
        .send(
            client
                .post(endpoint)
                .header("accept", "application/json;charset=UTF-8")
                .header("x-device-id", device_id)
                .header("x-client-id", client_id)
                .header("x-client-version", client_version)
                .json(&payload),
        )
        .await
    {
        Ok(response) => response,
        Err(_) => return String::new(),
    };
    let (_, body) = match read_limited(response).await {
        Ok(value) => value,
        Err(_) => return String::new(),
    };
    #[derive(Deserialize, Default)]
    struct CaptchaReply {
        #[serde(default, deserialize_with = "null_default")]
        captcha_token: String,
        #[serde(default, deserialize_with = "null_default")]
        url: String,
    }
    serde_json::from_slice::<CaptchaReply>(&body.bytes)
        .ok()
        .filter(|reply| reply.url.is_empty())
        .map_or_else(String::new, |reply| reply.captcha_token)
}

fn classify_xunlei(body: &[u8]) -> (&'static str, String) {
    #[derive(Deserialize, Default)]
    struct Reply {
        #[serde(default, deserialize_with = "null_default")]
        error_code: i64,
        #[serde(default, deserialize_with = "null_default")]
        error: String,
        #[serde(default, deserialize_with = "null_default")]
        error_description: String,
        #[serde(default, deserialize_with = "null_default")]
        share_status: String,
        #[serde(default, deserialize_with = "null_default")]
        share_status_text: String,
    }
    let Ok(reply) = serde_json::from_slice::<Reply>(body) else {
        return ("uncertain", "响应解析失败".to_owned());
    };
    let error = reply.error.to_ascii_lowercase();
    let description = reply.error_description.to_ascii_lowercase();
    let status_text = reply.share_status_text.to_ascii_lowercase();
    let is_locked = |text: &str| {
        ["pass_code", "提取码", "密码"]
            .iter()
            .any(|word| text.contains(word))
    };
    let terminated = |text: &str| {
        matches!(
            text.trim(),
            "分享包含敏感资源"
                | "分享已删除"
                | "分享已取消"
                | "分享已失效"
                | "分享已过期"
                | "分享不存在"
        )
    };
    if matches!(
        reply.share_status.as_str(),
        "DELETED" | "EXPIRED" | "CANCELED" | "CANCELLED" | "NOT_FOUND"
    ) || terminated(&status_text)
    {
        return (
            "bad",
            xunlei_status_summary(&reply.share_status, reply.share_status_text),
        );
    }
    if error == "get_share_user_banned" {
        return ("bad", "分享者已被封禁".to_owned());
    }
    if matches!(
        error.as_str(),
        "share_not_found" | "share_deleted" | "share_expired" | "share_canceled"
    ) || terminated(&description)
    {
        return (
            "bad",
            if description.is_empty() {
                "链接失效".to_owned()
            } else {
                reply.error_description
            },
        );
    }
    if is_locked(&error) || is_locked(&description) {
        return ("locked", xunlei_password_summary(reply.error_description));
    }
    if is_locked(&reply.share_status.to_ascii_lowercase()) || is_locked(&status_text) {
        return ("locked", xunlei_password_summary(reply.share_status_text));
    }
    if reply.error_code != 0 || !reply.error.is_empty() || !reply.error_description.is_empty() {
        let summary = if reply.error_description.is_empty() {
            reply.error
        } else {
            reply.error_description
        };
        return ("uncertain", summary);
    }
    if reply.share_status == "OK" {
        return ("ok", "链接有效".to_owned());
    }
    if !reply.share_status.is_empty() || !reply.share_status_text.is_empty() {
        return (
            "uncertain",
            xunlei_status_summary(&reply.share_status, reply.share_status_text),
        );
    }
    ("uncertain", "无法确认链接状态".to_owned())
}

fn xunlei_status_summary(status: &str, text: String) -> String {
    if text.is_empty() {
        format!("分享状态: {status}")
    } else {
        text
    }
}

fn xunlei_password_summary(text: String) -> String {
    if text.is_empty() {
        "需要提取码".to_owned()
    } else {
        text
    }
}

fn xunlei_share_info(raw: &str, fallback_password: &str) -> Option<(String, String)> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.host_str()?, "pan.xunlei.com" | "www.pan.xunlei.com") {
        return None;
    }
    let mut segments = url.path_segments()?;
    if segments.next()? != "s" {
        return None;
    }
    let share_id = segments.next().filter(|segment| !segment.is_empty())?;
    let password = url
        .query_pairs()
        .find_map(|(key, value)| (key == "pwd").then(|| value.into_owned()))
        .filter(|password| !password.is_empty())
        .unwrap_or_else(|| fallback_password.to_owned());
    Some((share_id.to_owned(), password))
}

pub async fn check_links(request: CheckRequest) -> Result<CheckResponse, CheckRequestError> {
    CheckService::default().check_links(request).await
}

async fn check_mobile(
    client: &CheckClient,
    normalized: &str,
    password: &str,
) -> (&'static str, String) {
    check_mobile_at(
        client,
        normalized,
        password,
        "https://share-kd-njs.yun.139.com/yun-share/richlifeApp/devapp/IOutLink/getOutLinkInfoV6",
    )
    .await
}

async fn check_mobile_at(
    client: &CheckClient,
    normalized: &str,
    password: &str,
    endpoint: &str,
) -> (&'static str, String) {
    let url = Url::parse(normalized).ok();
    let Some(share_id) = url.as_ref().and_then(mobile_share_id) else {
        return ("uncertain", "无法解析分享地址".to_owned());
    };
    let payload = serde_json::json!({
        "getOutLinkInfoReq": {
            "account": "",
            "linkID": share_id,
            "passwd": password,
            "caSrt": 1,
            "coSrt": 1,
            "srtDr": 0,
            "bNum": 1,
            "pCaID": "root",
            "eNum": 200
        },
        "commonAccountInfo": { "account": "", "accountType": 1 }
    });
    let encrypted = match encrypt_mobile_payload(&payload) {
        Ok(value) => value,
        Err(()) => return ("uncertain", "请求加密失败".to_owned()),
    };
    let response = match client.send(client
        .post(endpoint)
        .timeout(Duration::from_secs(10))
        .header("accept", "application/json, text/plain, */*")
        .header("content-type", "application/json")
        .header("hcy-cool-flag", "1")
        .header("x-deviceinfo", "||3|12.27.0|chrome|131.0.0.0|5c7c68368f048245e1ce47f1c0f8f2d0||windows 10|1536X695|zh-CN|||")
        .json(&encrypted)).await {
        Ok(response) => response,
        Err(_) => return ("uncertain", "请求失败".to_owned()),
    };
    let (_, body) = match read_limited(response).await {
        Ok(value) => value,
        Err(summary) => return ("uncertain", summary),
    };
    // Go's standard Base64 decoder accepts wrapped lines.
    let mut body = Vec::from(body.bytes);
    body.retain(|byte| !matches!(*byte, b'\n' | b'\r'));
    let Ok(mut encrypted) = STANDARD.decode(body) else {
        return ("uncertain", "响应解密失败".to_owned());
    };
    match decrypt_mobile_payload(&mut encrypted) {
        Ok(plaintext) => classify_mobile(plaintext),
        Err(()) => ("uncertain", "响应解密失败".to_owned()),
    }
}

const MOBILE_KEY: &[u8; 16] = b"PVGDwmcvfs1uV3d1";

fn encrypt_mobile_payload(payload: &serde_json::Value) -> Result<String, ()> {
    let mut iv = [0_u8; 16];
    getrandom::fill(&mut iv).map_err(|_| ())?;
    let plaintext = serde_json::to_vec(payload).map_err(|_| ())?;
    let ciphertext = cbc::Encryptor::<Aes128>::new(MOBILE_KEY.into(), &iv.into())
        .encrypt_padded_vec_mut::<Pkcs7>(&plaintext);
    let mut encrypted = Vec::with_capacity(iv.len() + ciphertext.len());
    encrypted.extend_from_slice(&iv);
    encrypted.extend_from_slice(&ciphertext);
    Ok(STANDARD.encode(encrypted))
}

fn decrypt_mobile_payload(encrypted: &mut [u8]) -> Result<&[u8], ()> {
    let (iv, ciphertext) = encrypted.split_at_mut_checked(16).ok_or(())?;
    cbc::Decryptor::<Aes128>::new_from_slices(MOBILE_KEY, iv)
        .map_err(|_| ())?
        .decrypt_padded_mut::<Pkcs7>(ciphertext)
        .map_err(|_| ())
}

fn classify_mobile(body: &[u8]) -> (&'static str, String) {
    #[derive(Deserialize)]
    struct Reply {
        #[serde(default, rename = "resultCode")]
        result_code: serde_json::Value,
        #[serde(default)]
        desc: serde_json::Value,
        data: Option<MobileShare>,
    }
    #[derive(Deserialize)]
    struct MobileShare {
        #[serde(default, rename = "caLst", deserialize_with = "null_default")]
        folders: Vec<serde::de::IgnoredAny>,
        #[serde(default, rename = "coLst", deserialize_with = "null_default")]
        files: Vec<serde::de::IgnoredAny>,
        #[serde(default, alias = "fileList", deserialize_with = "null_default")]
        list: Vec<serde::de::IgnoredAny>,
    }
    let Ok(reply) = serde_json::from_slice::<Reply>(body) else {
        return ("uncertain", "响应解析失败".to_owned());
    };
    let result_code = reply.result_code.as_str().unwrap_or_default();
    let description = reply.desc.as_str().unwrap_or_default();
    if ["提取码", "密码", "访问码"]
        .iter()
        .any(|word| description.contains(word))
    {
        return ("locked", description.to_owned());
    }
    if result_code == "200000727" || reply.result_code.as_i64() == Some(200000727) {
        return ("bad", "外链不存在或已取消".to_owned());
    }
    if matches!(
        description.trim(),
        "分享已失效" | "分享不存在" | "分享已过期" | "分享已取消" | "外链不存在/外链被分享者取消"
    ) {
        return ("bad", description.to_owned());
    }
    if !description.is_empty() {
        return ("uncertain", description.to_owned());
    }
    if result_code == "0" || reply.result_code.as_i64() == Some(0) {
        return if reply.data.is_some_and(|data| {
            !data.folders.is_empty() || !data.files.is_empty() || !data.list.is_empty()
        }) {
            ("ok", "链接有效".to_owned())
        } else {
            ("uncertain", UNKNOWN_SUMMARY.to_owned())
        };
    }
    if !result_code.is_empty() {
        return ("uncertain", format!("错误码: {result_code}"));
    }
    ("uncertain", "无法确认链接状态".to_owned())
}

fn mobile_share_id(url: &Url) -> Option<&str> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let rest = match (url.host_str()?, url.path()) {
        ("yun.139.com" | "www.yun.139.com", "/shareweb/") => {
            url.fragment()?.strip_prefix("/w/i/")?
        }
        ("caiyun.139.com" | "www.caiyun.139.com", "/m/i") => url.query()?,
        ("caiyun.139.com" | "www.caiyun.139.com", path) => path.strip_prefix("/w/i/")?,
        ("caiyun.feixin.10086.cn", path) => path.strip_prefix('/')?,
        _ => return None,
    };
    rest.split(['&', '/', '?', '#'])
        .next()
        .filter(|id| !id.is_empty())
}

async fn check_115(
    client: &CheckClient,
    normalized: &str,
    fallback_password: &str,
) -> (&'static str, String) {
    let Some((share_code, password)) = share_115(normalized, fallback_password) else {
        return ("uncertain", "无法解析分享地址".to_owned());
    };
    check_115_at(
        client,
        &share_code,
        &password,
        "https://115cdn.com/webapi/share/snap",
    )
    .await
}

async fn check_115_at(
    client: &CheckClient,
    share_code: &str,
    password: &str,
    endpoint: &str,
) -> (&'static str, String) {
    let Ok(mut url) = Url::parse(endpoint) else {
        return ("uncertain", "请求地址构造失败".to_owned());
    };
    url.query_pairs_mut()
        .append_pair("share_code", share_code)
        .append_pair("offset", "0")
        .append_pair("limit", "20")
        .append_pair("receive_code", password)
        .append_pair("cid", "");
    let referer = format!("https://115cdn.com/s/{share_code}?password={password}&");
    let response = match client
        .send(
            client
                .get(url)
                .header("priority", "u=1, i")
                .header("referer", referer)
                .header("x-requested-with", "XMLHttpRequest")
                .header(
                    "sec-ch-ua",
                    r#""Chromium";v="142", "Google Chrome";v="142", "Not_A Brand";v="99""#,
                )
                .header("sec-ch-ua-mobile", "?0")
                .header("sec-ch-ua-platform", "\"Windows\"")
                .header("sec-fetch-dest", "empty")
                .header("sec-fetch-mode", "cors")
                .header("sec-fetch-site", "same-origin"),
        )
        .await
    {
        Ok(response) => response,
        Err(_) => return ("uncertain", "请求失败".to_owned()),
    };
    let (_, body) = match read_limited(response).await {
        Ok(value) => value,
        Err(summary) => return ("uncertain", summary),
    };
    classify_115(&body.bytes)
}

fn classify_115(body: &[u8]) -> (&'static str, String) {
    #[derive(Deserialize, Default)]
    struct Reply {
        #[serde(default, deserialize_with = "null_default")]
        state: bool,
        #[serde(default, deserialize_with = "null_default")]
        error: String,
        #[serde(default, deserialize_with = "null_default")]
        errno: i64,
        #[serde(default, deserialize_with = "null_default")]
        data: ReplyData,
    }
    #[derive(Deserialize, Default)]
    struct ReplyData {
        #[serde(default, deserialize_with = "null_default")]
        list: Vec<serde::de::IgnoredAny>,
        #[serde(default, deserialize_with = "null_default")]
        count: i64,
        #[serde(default, deserialize_with = "null_default")]
        share_state: i64,
        #[serde(default, deserialize_with = "null_default")]
        shareinfo: ShareInfo,
    }
    #[derive(Deserialize, Default)]
    struct ShareInfo {
        #[serde(default, deserialize_with = "null_default")]
        share_state: i64,
        #[serde(default, deserialize_with = "null_default")]
        forbid_reason: String,
    }
    let Ok(reply) = serde_json::from_slice::<Reply>(body) else {
        return ("uncertain", "响应解析失败".to_owned());
    };
    let terminated = |message: &str| {
        matches!(
            message.trim(),
            "分享已失效" | "分享已过期" | "链接已过期" | "分享不存在" | "分享已取消"
        )
    };
    let error = reply.error;
    let lower_error = error.to_ascii_lowercase();
    if reply.state && reply.errno == 0 {
        let share_state = if reply.data.share_state == 0 {
            reply.data.shareinfo.share_state
        } else {
            reply.data.share_state
        };
        let reason = reply.data.shareinfo.forbid_reason.trim();
        if reason.is_empty()
            && (share_state == 1
                || (share_state == 0 && (!reply.data.list.is_empty() || reply.data.count > 0)))
        {
            return ("ok", "链接有效".to_owned());
        }
        let reason = if reason.is_empty() {
            format!("链接状态异常(share_state={share_state})")
        } else {
            reason.to_owned()
        };
        if reason.contains("密码") || reason.contains("提取码") {
            return ("locked", reason);
        }
        if share_state == 2 || terminated(&reason) {
            return ("bad", reason);
        }
        return ("uncertain", reason);
    }
    if reply.errno == 4100009 {
        return ("bad", "分享已失效".to_owned());
    }
    if reply.errno == 4100010 {
        return ("bad", "分享已取消".to_owned());
    }
    if reply.errno == 4100012
        || ["密码", "提取码", "receive_code"]
            .iter()
            .any(|word| lower_error.contains(word))
    {
        return ("locked", error);
    }
    if error.is_empty() {
        return ("uncertain", UNKNOWN_SUMMARY.to_owned());
    }
    if terminated(&error) {
        return ("bad", error);
    }
    ("uncertain", error)
}

fn share_115(raw: &str, fallback_password: &str) -> Option<(String, String)> {
    let url = Url::parse(raw).ok()?;
    let share_code = url
        .path_segments()?
        .rfind(|part| !part.is_empty())?
        .to_owned();
    let query_password = url.query_pairs().find_map(|(key, value)| {
        (matches!(key.as_ref(), "password" | "pwd") && !value.is_empty())
            .then(|| value.into_owned())
    });
    let password = query_password
        .or_else(|| fragment_password_115(&url))
        .unwrap_or_else(|| fallback_password.to_owned());
    Some((share_code, password))
}

pub(super) fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

async fn check_123(client: &CheckClient, normalized: &str) -> (&'static str, String) {
    let Some(share_key) = share_key_123(normalized) else {
        return ("uncertain", "无法解析分享地址".to_owned());
    };
    let endpoint = format!("https://api.123pan.cn/api/share/info?shareKey={share_key}");
    check_123_at(client, &endpoint).await
}

async fn check_123_at(client: &CheckClient, endpoint: &str) -> (&'static str, String) {
    let response = match client.send(client.get(endpoint)).await {
        Ok(response) => response,
        Err(_) => return ("uncertain", "请求失败".to_owned()),
    };
    let (status, body) = match read_limited(response).await {
        Ok(value) => value,
        Err(summary) => return ("uncertain", summary),
    };
    classify_123(status, &body.bytes)
}

async fn check_aliyun_at(
    client: &CheckClient,
    normalized: &str,
    password: &str,
    base: &str,
) -> (&'static str, String) {
    let Some(share_id) = share_path_id(normalized) else {
        return ("uncertain", "无法解析分享地址".to_owned());
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let post = async |step: AliyunStep<'_>| {
        let request = match step {
            AliyunStep::Info => client
                .post(format!(
                    "{base}/adrive/v3/share_link/get_share_by_anonymous?share_id={share_id}"
                ))
                .json(&serde_json::json!({"share_id": share_id})),
            AliyunStep::Verify(password) => client
                .post(format!("{base}/v2/share_link/get_share_token"))
                .json(&serde_json::json!({"share_id": share_id, "share_pwd": password})),
        };
        let request = request
            .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .header("origin", "https://www.alipan.com")
            .header("referer", "https://www.alipan.com/")
            .header("x-canary", "client=web,app=share,version=v2.3.1");
        let response = match client.send(request).await {
            Ok(response) => response,
            Err(_) => return ("uncertain", "请求失败".to_owned()),
        };
        let (status, body) = match read_limited(response).await {
            Ok(value) => value,
            Err(summary) => return ("uncertain", summary),
        };
        classify_aliyun(step, status, &body.bytes)
    };
    // Finish reading and release the first request's permit before verifying.
    let info = post(AliyunStep::Info).await;
    if info.0 != "locked" {
        return info;
    }
    let password = password.trim();
    if !password.is_empty() {
        return post(AliyunStep::Verify(password)).await;
    }
    let Some(link) = pansou_core::parse_link(normalized, "") else {
        return info;
    };
    let password = link.password.trim();
    if password.is_empty() {
        return info;
    }
    post(AliyunStep::Verify(password)).await
}

struct CloudDriveApi<'a> {
    token: &'a str,
    detail: &'a str,
    origin: &'a str,
    product: &'a str,
}

const QUARK_API: CloudDriveApi<'static> = CloudDriveApi {
    token: "https://drive-h.quark.cn/1/clouddrive/share/sharepage/token",
    detail: "https://drive-pc.quark.cn/1/clouddrive/share/sharepage/detail",
    origin: "https://pan.quark.cn",
    product: "ucpro",
};

const UC_API: CloudDriveApi<'static> = CloudDriveApi {
    token: "https://pc-api.uc.cn/1/clouddrive/share/sharepage/token?pr=UCBrowser&fr=pc",
    detail: "https://pc-api.uc.cn/1/clouddrive/share/sharepage/detail?fr=pc",
    origin: "https://drive.uc.cn",
    product: "UCBrowser",
};

async fn check_baidu(client: &CheckClient, normalized: &str) -> (&'static str, String) {
    check_baidu_at(
        client,
        normalized,
        "https://pan.baidu.com/share/verify",
        "https://pan.baidu.com/share/list",
    )
    .await
}

async fn check_baidu_at(
    client: &CheckClient,
    referer: &str,
    verify_endpoint: &str,
    list_endpoint: &str,
) -> (&'static str, String) {
    let Some((short_url, password)) = baidu_share_info(referer) else {
        return ("uncertain", "无法解析分享地址".to_owned());
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let mut bdclnd = String::new();
    if !password.is_empty() {
        let mut verify_url = match Url::parse(verify_endpoint) {
            Ok(url) => url,
            Err(_) => return ("uncertain", "请求地址构造失败".to_owned()),
        };
        verify_url
            .query_pairs_mut()
            .append_pair("surl", &short_url)
            .append_pair("pwd", &password);
        let response = match client
            .send(
                client
                    .post(verify_url)
                    .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
                    .header("user-agent", CHECK_USER_AGENT)
                    .header("referer", referer)
                    .form(&[("pwd", password.as_str()), ("vcode", ""), ("vcode_str", "")]),
            )
            .await
        {
            Ok(response) => response,
            Err(_) => return ("uncertain", "验证失败".to_owned()),
        };
        let (status, body) = match read_limited(response).await {
            Ok(value) => value,
            Err(summary) => return ("uncertain", summary),
        };
        match classify_baidu_verify(&body.bytes) {
            Ok(cookie) if status.is_success() => bdclnd = cookie,
            Ok(_) => return ("uncertain", format!("HTTP状态码: {}", status.as_u16())),
            Err(result) => return result,
        }
    }
    let mut list_url = match Url::parse(list_endpoint) {
        Ok(url) => url,
        Err(_) => return ("uncertain", "请求地址构造失败".to_owned()),
    };
    list_url
        .query_pairs_mut()
        .append_pair("web", "1")
        .append_pair("page", "1")
        .append_pair("num", "20")
        .append_pair("order", "time")
        .append_pair("desc", "1")
        .append_pair("showempty", "0")
        .append_pair("shorturl", &short_url)
        .append_pair("root", "1")
        .append_pair("clienttype", "0");
    let mut request = client
        .get(list_url)
        .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
        .header("accept", "application/json, text/plain, */*")
        .header("referer", referer)
        .header("user-agent", CHECK_USER_AGENT);
    if !bdclnd.is_empty() {
        request = request.header("cookie", format!("BDCLND={bdclnd}"));
    }
    let response = match client.send(request).await {
        Ok(response) => response,
        Err(_) => return ("uncertain", "请求失败".to_owned()),
    };
    let (status, body) = match read_limited(response).await {
        Ok(value) => value,
        Err(summary) => return ("uncertain", summary),
    };
    let reply = match serde_json::from_slice::<BaiduListReply>(&body.bytes) {
        Ok(reply) => reply,
        Err(_) => return ("uncertain", "响应解析失败".to_owned()),
    };
    drop(body);
    // The list endpoint also returns -21 without a reason. Confirm with the
    // public page on the API origin before hiding the link.
    if status.is_success() && reply.errno == Some(-21) {
        let Ok(mut page) = Url::parse(list_endpoint) else {
            return ("uncertain", "请求地址构造失败".to_owned());
        };
        let Ok(mut path) = page.path_segments_mut() else {
            return ("uncertain", "请求地址构造失败".to_owned());
        };
        path.clear().push("s").push(&format!("1{short_url}"));
        drop(path);
        let request = client
            .get(page)
            .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .header("user-agent", CHECK_USER_AGENT);
        let Ok(response) = client.send(request).await else {
            return ("uncertain", "分享页请求失败".to_owned());
        };
        let (status, body) = match read_limited(response).await {
            Ok(value) => value,
            Err(summary) => return ("uncertain", summary),
        };
        if status.is_success()
            && std::str::from_utf8(&body.bytes)
                .is_ok_and(|html| html.contains("<title>百度网盘-链接不存在</title>"))
        {
            return ("bad", "链接不存在".to_owned());
        }
    }
    let result = classify_baidu_list(reply);
    if result.0 == "ok" && !status.is_success() {
        return ("uncertain", format!("HTTP状态码: {}", status.as_u16()));
    }
    result
}

fn classify_baidu_verify(body: &[u8]) -> Result<String, (&'static str, String)> {
    #[derive(Deserialize)]
    struct VerifyReply {
        errno: Option<i64>,
        #[serde(default, deserialize_with = "null_default")]
        errmsg: String,
        #[serde(default, deserialize_with = "null_default")]
        randsk: String,
    }
    let Ok(reply) = serde_json::from_slice::<VerifyReply>(body) else {
        return Err(("uncertain", "响应解析失败".to_owned()));
    };
    match reply.errno {
        Some(0) if !reply.randsk.trim().is_empty() => Ok(reply.randsk),
        Some(0) => Err(("uncertain", "验证凭据缺失".to_owned())),
        Some(-9 | -12) => Err(("locked", "提取码错误或缺失".to_owned())),
        Some(105) => Err(("bad", "链接失效".to_owned())),
        _ => Err(("uncertain", reply.errmsg)),
    }
}

#[derive(Deserialize)]
struct BaiduListReply {
    errno: Option<i64>,
    #[serde(default, deserialize_with = "null_default")]
    errmsg: String,
    list: Option<Vec<serde::de::IgnoredAny>>,
}

fn classify_baidu_list(reply: BaiduListReply) -> (&'static str, String) {
    match reply.errno {
        Some(0) if reply.list.is_some_and(|list| !list.is_empty()) => ("ok", "链接有效".to_owned()),
        Some(0) => ("uncertain", UNKNOWN_SUMMARY.to_owned()),
        Some(-9 | -12) => ("locked", "需要提取码".to_owned()),
        Some(-7 | 105 | 115 | 117 | 145) => ("bad", "链接失效".to_owned()),
        Some(code) if reply.errmsg.is_empty() => ("uncertain", format!("百度返回错误码 {code}")),
        _ => ("uncertain", reply.errmsg),
    }
}

fn baidu_share_info(raw: &str) -> Option<(String, String)> {
    let url = Url::parse(raw).ok()?;
    let password = url
        .query_pairs()
        .find_map(|(key, value)| (key == "pwd").then(|| value.into_owned()))
        .unwrap_or_default();
    let path = url.path();
    let share_id = if let Some(id) = path.strip_prefix("/s/") {
        Cow::Borrowed(id.strip_prefix('1').unwrap_or(id))
    } else if path.starts_with("/share/init") {
        url.query_pairs()
            .find_map(|(key, value)| (key == "surl").then_some(value))?
    } else {
        return None;
    };
    if share_id.is_empty() {
        return None;
    }
    Some((share_id.into_owned(), password))
}

async fn check_tianyi(
    client: &CheckClient,
    normalized: &str,
    fallback_password: &str,
) -> (&'static str, String) {
    let Some((share_code, password)) = tianyi_share_info(normalized, fallback_password) else {
        return ("uncertain", "无法解析分享地址".to_owned());
    };
    check_tianyi_at(
        client,
        &share_code,
        &password,
        normalized,
        "https://cloud.189.cn/api/open/share/getShareInfoByCodeV2.action",
    )
    .await
}

async fn check_tianyi_at(
    client: &CheckClient,
    share_code: &str,
    password: &str,
    referer: &str,
    endpoint: &str,
) -> (&'static str, String) {
    let Ok(mut url) = Url::parse(endpoint) else {
        return ("uncertain", "请求地址构造失败".to_owned());
    };
    let password = password.trim();
    let share_code = if password.is_empty() {
        share_code.to_owned()
    } else {
        format!("{share_code}（访问码：{password}）")
    };
    url.query_pairs_mut()
        .append_pair("noCache", &now_ms().to_string())
        .append_pair("shareCode", &share_code);
    let response = match client
        .send(
            client
                .get(url)
                .header("referer", referer)
                .header("sign-type", "1"),
        )
        .await
    {
        Ok(response) => response,
        Err(_) => return ("uncertain", "请求失败".to_owned()),
    };
    if response.status().is_server_error() {
        return ("uncertain", UNKNOWN_SUMMARY.to_owned());
    }
    let (status, body) = match read_limited(response).await {
        Ok(value) => value,
        Err(summary) => return ("uncertain", summary),
    };
    classify_tianyi(status, &body.bytes, password)
}

const TIANYI_ERROR_CODES: [&str; 6] = [
    "ShareInfoNotFound",
    "ShareNotFound",
    "FileNotFound",
    "ShareExpiredError",
    "ShareAuditNotPass",
    "FolderNotFound",
];

fn tianyi_error(code: &str, message: &str) -> (&'static str, String) {
    let state = if TIANYI_ERROR_CODES.contains(&code.trim()) {
        "bad"
    } else if matches!(
        code.trim(),
        "PASS_CODE" | "InvalidAccessCode" | "ErrorAccessCode"
    ) || (code.is_empty()
        && matches!(message.trim(), "请输入访问码" | "需要访问码" | "访问码错误"))
    {
        "locked"
    } else {
        "uncertain"
    };
    (state, tianyi_error_message(code, message))
}

fn classify_tianyi(
    status: reqwest::StatusCode,
    body: &[u8],
    password: &str,
) -> (&'static str, String) {
    #[derive(Default, Deserialize)]
    struct Reply {
        #[serde(default, deserialize_with = "null_default")]
        res_message: String,
        #[serde(default, deserialize_with = "null_default")]
        error_code: String,
        #[serde(default, rename = "fileName", deserialize_with = "null_default")]
        file_name: String,
        #[serde(default, rename = "needAccessCode", deserialize_with = "null_default")]
        need_access_code: i64,
        #[serde(default, rename = "accessCode", deserialize_with = "null_default")]
        access_code: String,
        #[serde(default, rename = "shareId", deserialize_with = "null_default")]
        share_id: i64,
    }

    let text = String::from_utf8_lossy(body);
    let reply = if text.trim_start().starts_with('<')
        && let Ok(xml) = roxmltree::Document::parse_with_options(
            &text,
            roxmltree::ParsingOptions {
                nodes_limit: 8192,
                ..Default::default()
            },
        ) {
        let root = xml.root_element();
        let child_text = |name| -> String {
            root.children()
                .rfind(|node| node.is_element() && node.tag_name().name() == name)
                .into_iter()
                .flat_map(|node| node.children())
                .filter(roxmltree::Node::is_text)
                .filter_map(|node| node.text())
                .collect()
        };
        match root.tag_name().name() {
            "shareVO" => {
                let number = |name| match child_text(name).trim() {
                    "" => 0,
                    value => value.parse::<i64>().unwrap_or(-1),
                };
                Reply {
                    share_id: number("shareId"),
                    file_name: child_text("fileName"),
                    need_access_code: number("needAccessCode"),
                    access_code: child_text("accessCode"),
                    ..Reply::default()
                }
            }
            "error" => return tianyi_error(&child_text("code"), &child_text("message")),
            _ => return ("uncertain", UNKNOWN_SUMMARY.to_owned()),
        }
    } else if let Ok(reply) = serde_json::from_slice::<Reply>(body) {
        reply
    } else {
        return ("uncertain", UNKNOWN_SUMMARY.to_owned());
    };
    if !reply.error_code.is_empty() || !reply.res_message.is_empty() {
        return tianyi_error(&reply.error_code, &reply.res_message);
    }
    if !status.is_success() {
        return ("uncertain", UNKNOWN_SUMMARY.to_owned());
    }
    // Tianyi keeps needAccessCode=1 after verification. A share ID alone
    // can also be present on the locked preview of a protected share.
    match reply.need_access_code {
        1 if !password.is_empty()
            && reply.share_id > 0
            && reply.access_code.trim().eq_ignore_ascii_case(password) =>
        {
            ("ok", "链接有效".to_owned())
        }
        1 => ("locked", "需要访问码".to_owned()),
        0 if reply.share_id > 0 || !reply.file_name.trim().is_empty() => {
            ("ok", "链接有效".to_owned())
        }
        _ => ("uncertain", UNKNOWN_SUMMARY.to_owned()),
    }
}

fn tianyi_error_message(code: &str, fallback: &str) -> String {
    match code.trim() {
        "ShareInfoNotFound" => "分享信息不存在".to_owned(),
        "ShareNotFound" => "分享链接不存在".to_owned(),
        "FileNotFound" => "分享文件不存在".to_owned(),
        "ShareExpiredError" => "分享链接已过期".to_owned(),
        "ShareAuditNotPass" => "分享因审核未通过已失效".to_owned(),
        "FolderNotFound" => "分享文件夹不存在".to_owned(),
        _ if !fallback.trim().is_empty() => fallback.to_owned(),
        _ if !code.trim().is_empty() => code.to_owned(),
        _ => String::new(),
    }
}

fn tianyi_share_info(raw: &str, fallback_password: &str) -> Option<(String, String)> {
    let url = Url::parse(raw).ok()?;
    let mut share_code = url
        .query_pairs()
        .find_map(|(key, value)| (key == "code" && !value.is_empty()).then(|| value.into_owned()))
        .unwrap_or_default();
    if share_code.is_empty() {
        share_code = url
            .path()
            .strip_prefix("/t/")
            .unwrap_or_default()
            .to_owned();
    }
    if share_code.is_empty() {
        share_code = url
            .fragment()
            .and_then(|fragment| fragment.strip_prefix("/t/"))
            .unwrap_or_default()
            .to_owned();
    }
    let share_code = share_code.split('/').next().unwrap_or_default();
    if share_code.is_empty() {
        return None;
    }
    let password = url
        .query_pairs()
        .find_map(|(key, value)| {
            (matches!(key.as_ref(), "accessCode" | "pwd" | "password" | "passcode")
                && !value.trim().is_empty())
            .then(|| value.into_owned())
        })
        .unwrap_or_else(|| fallback_password.to_owned());
    Some((share_code.to_owned(), password))
}

#[derive(Deserialize)]
struct GuangyaReply {
    #[serde(default, deserialize_with = "null_default")]
    msg: String,
    data: Option<GuangyaData>,
}

#[derive(Deserialize, Default)]
struct GuangyaData {
    #[serde(rename = "accessToken")]
    token: Option<String>,
    list: Option<Vec<serde::de::IgnoredAny>>,
}

fn guangya_data(
    status: reqwest::StatusCode,
    body: &[u8],
) -> Result<GuangyaData, (&'static str, String)> {
    let reply: GuangyaReply =
        serde_json::from_slice(body).map_err(|_| ("uncertain", "响应解析失败".to_owned()))?;
    let message = reply.msg.trim();
    if status.is_success() && message == "success" {
        return Ok(reply.data.unwrap_or_default());
    }
    let state = if ["提取码", "访问码", "密码"]
        .iter()
        .any(|word| message.contains(word))
    {
        "locked"
    } else if matches!(
        message,
        "分享链接错误"
            | "分享链接已失效"
            | "分享已失效"
            | "分享不存在"
            | "分享链接不存在"
            | "分享已取消"
            | "分享链接已取消"
            | "分享已删除"
            | "分享链接已删除"
            | "分享已过期"
            | "分享链接已过期"
    ) {
        "bad"
    } else {
        "uncertain"
    };
    Err((
        state,
        if message.is_empty() {
            UNKNOWN_SUMMARY.to_owned()
        } else {
            reply.msg
        },
    ))
}

async fn check_guangya_at(
    client: &CheckClient,
    normalized: &str,
    base: &str,
) -> (&'static str, String) {
    let Some(id) = share_path_id(normalized) else {
        return ("uncertain", "无法解析分享地址".to_owned());
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let post = async |method: &str, payload: serde_json::Value| {
        let request = client
            .post(format!("{base}/{method}"))
            .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .header("user-agent", CHECK_USER_AGENT)
            .header("origin", "https://www.guangyapan.com")
            .header("referer", "https://www.guangyapan.com/")
            .json(&payload);
        let response = client
            .send(request)
            .await
            .map_err(|_| ("uncertain", "请求失败".to_owned()))?;
        let (status, body) = read_limited(response)
            .await
            .map_err(|message| ("uncertain", message))?;
        guangya_data(status, &body.bytes)
    };
    let token = match post("get_share_access_token", serde_json::json!({"shareId": id})).await {
        Ok(data) => data.token,
        Err(result) => return result,
    };
    let Some(token) = token.filter(|token| !token.trim().is_empty()) else {
        return ("uncertain", "访问令牌缺失".to_owned());
    };
    let files = serde_json::json!({
        "accessToken": token, "parentId": "", "pageSize": 1, "orderBy": 0, "sortType": 0
    });
    match post("get_share_page_files_list", files).await {
        Ok(data) if data.list.as_ref().is_some_and(|files| !files.is_empty()) => {
            ("ok", "链接有效".to_owned())
        }
        Ok(_) => ("uncertain", UNKNOWN_SUMMARY.to_owned()),
        Err(result) => result,
    }
}

async fn check_cloud_drive(
    client: &CheckClient,
    normalized: &str,
    api: &CloudDriveApi<'_>,
) -> (&'static str, String) {
    let Some((resource_id, password)) = cloud_drive_share_info(normalized) else {
        return ("uncertain", "无法解析分享地址".to_owned());
    };
    let referer = format!("{}/", api.origin);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let token_response = match client
        .send(
            client
                .post(api.token)
                .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
                .header("user-agent", CHECK_USER_AGENT)
                .header("content-type", "application/json")
                .header("origin", api.origin)
                .header("referer", &referer)
                .json(&serde_json::json!({
                    "pwd_id": resource_id,
                    "passcode": password,
                    "support_visit_limit_private_share": true
                })),
        )
        .await
    {
        Ok(response) => response,
        Err(_) => return ("uncertain", "请求失败".to_owned()),
    };
    let (token_status, token_body) = match read_limited(token_response).await {
        Ok(value) => value,
        Err(summary) => return ("uncertain", summary),
    };
    #[derive(Deserialize)]
    struct TokenReply {
        #[serde(default, deserialize_with = "null_default")]
        status: i64,
        code: Option<i64>,
        #[serde(default, deserialize_with = "null_default")]
        message: String,
        data: Option<TokenData>,
    }
    #[derive(Deserialize)]
    struct TokenData {
        #[serde(default, deserialize_with = "null_default")]
        stoken: String,
    }
    let Ok(token) = serde_json::from_slice::<TokenReply>(&token_body.bytes) else {
        return ("uncertain", "响应解析失败".to_owned());
    };
    drop(token_body);
    match token.code {
        Some(41008) => return ("locked", "需要提取码".to_owned()),
        Some(41004) if matches!(token.message.trim(), "文件不存在" | "分享文件不存在") =>
        {
            return ("bad", token.message);
        }
        Some(41006 | 41011 | 41012 | 41031) => return ("bad", drive_error(token.message)),
        Some(0) if token_status.is_success() && matches!(token.status, 0 | 200) => {}
        _ => {
            return (
                "uncertain",
                if token.message.is_empty() {
                    UNKNOWN_SUMMARY.to_owned()
                } else {
                    token.message
                },
            );
        }
    }
    let Some(data) = token.data.filter(|data| !data.stoken.is_empty()) else {
        return ("uncertain", "访问令牌缺失".to_owned());
    };
    let mut detail_url = match Url::parse(api.detail) {
        Ok(url) => url,
        Err(_) => return ("uncertain", "请求地址构造失败".to_owned()),
    };
    detail_url
        .query_pairs_mut()
        .append_pair("pwd_id", &resource_id)
        .append_pair("stoken", &data.stoken)
        .append_pair("ver", "2")
        .append_pair("pr", api.product)
        // Without this flag an inaccessible share can return a successful empty list.
        .append_pair("_fetch_share", "1");
    let detail_response = match client
        .send(
            client
                .get(detail_url)
                .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
                .header("user-agent", CHECK_USER_AGENT)
                .header("accept", "application/json, text/plain, */*")
                .header("origin", api.origin)
                .header("referer", referer)
                .header("cache-control", "no-cache"),
        )
        .await
    {
        Ok(response) => response,
        Err(_) => return ("uncertain", "详情请求失败".to_owned()),
    };
    let (status, detail_body) = match read_limited(detail_response).await {
        Ok(value) => value,
        Err(summary) => return ("uncertain", summary),
    };
    let result = classify_drive_detail(&detail_body.bytes);
    if result.0 == "ok" && !status.is_success() {
        return ("uncertain", format!("HTTP状态码: {}", status.as_u16()));
    }
    result
}

async fn read_limited(
    response: pansou_net::CheckResponse<'_>,
) -> Result<(reqwest::StatusCode, pansou_net::Body), String> {
    let status = response.status();
    if matches!(status.as_u16(), 408 | 425 | 429) || status.is_server_error() {
        return Err(format!("HTTP状态码: {}", status.as_u16()));
    }
    let body = response.read().await.map_err(|err| match err {
        pansou_net::Error::TooLarge => "响应超过大小限制".to_owned(),
        _ => "响应读取失败".to_owned(),
    })?;
    Ok((status, body))
}

fn drive_error(message: String) -> String {
    if message.trim().is_empty() {
        "链接失效".to_owned()
    } else {
        message
    }
}

fn classify_drive_detail(body: &[u8]) -> (&'static str, String) {
    #[derive(Deserialize)]
    struct DetailReply {
        code: Option<i64>,
        #[serde(default, deserialize_with = "null_default")]
        message: String,
        data: Option<DetailData>,
    }
    #[derive(Default, Deserialize)]
    struct DetailData {
        list: Option<Vec<serde::de::IgnoredAny>>,
        share: Option<ShareData>,
        #[serde(default, deserialize_with = "null_default")]
        is_expire: bool,
    }
    #[derive(Default, Deserialize)]
    struct ShareData {
        #[serde(default, deserialize_with = "null_default")]
        status: i64,
        #[serde(default, deserialize_with = "null_default")]
        partial_violation: bool,
    }
    let Ok(reply) = serde_json::from_slice::<DetailReply>(body) else {
        return ("uncertain", "响应解析失败".to_owned());
    };
    if matches!(reply.code, Some(41004 | 41006 | 41011 | 41012 | 41031)) {
        return ("bad", drive_error(reply.message));
    }
    if reply.code != Some(0) {
        let message = if reply.message.trim().is_empty() {
            UNKNOWN_SUMMARY.to_owned()
        } else {
            reply.message
        };
        let lower = message.to_ascii_lowercase();
        return if message.contains("提取码")
            || message.contains("密码")
            || lower.contains("passcode")
        {
            ("locked", message)
        } else {
            ("uncertain", message)
        };
    }
    let data = reply.data.unwrap_or_default();
    let share_status = data.share.as_ref().map(|share| share.status);
    let partial_violation = data.share.is_some_and(|share| share.partial_violation);
    if data.is_expire {
        return ("bad", "分享链接已过期".to_owned());
    }
    if share_status == Some(3) {
        if partial_violation {
            return ("bad", "分享链接因违规已失效".to_owned());
        }
        if data.list.as_ref().is_some_and(Vec::is_empty) {
            return ("bad", "分享已失效，暂无可访问文件".to_owned());
        }
    }
    if matches!(share_status, None | Some(1 | 3)) && data.list.is_some_and(|list| !list.is_empty())
    {
        return (
            "ok",
            if partial_violation {
                "链接有效但部分文件违规"
            } else {
                "链接有效"
            }
            .to_owned(),
        );
    }
    ("uncertain", UNKNOWN_SUMMARY.to_owned())
}

fn cloud_drive_share_info(raw: &str) -> Option<(String, String)> {
    let url = Url::parse(raw).ok()?;
    let (_, rest) = url.path().split_once("/s/")?;
    let resource_id = rest.split(|c: char| !c.is_ascii_alphanumeric()).next()?;
    if resource_id.is_empty() {
        return None;
    }
    Some((
        resource_id.to_owned(),
        url.query_pairs()
            .find_map(|(key, value)| (key == "pwd").then(|| value.into_owned()))
            .unwrap_or_default(),
    ))
}

enum AliyunStep<'a> {
    Info,
    Verify(&'a str),
}

fn classify_aliyun(
    step: AliyunStep<'_>,
    status: reqwest::StatusCode,
    body: &[u8],
) -> (&'static str, String) {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return ("uncertain", "请求失败".to_owned());
    }
    #[derive(Default, Deserialize)]
    struct Reply {
        #[serde(default, deserialize_with = "null_default")]
        share_name: String,
        #[serde(default, deserialize_with = "null_default")]
        share_title: String,
        #[serde(default, deserialize_with = "null_default")]
        code: String,
        #[serde(default, deserialize_with = "null_default")]
        message: String,
        file_count: Option<i64>,
        #[serde(alias = "has_pwd")]
        need_pwd: Option<bool>,
        share_token: Option<String>,
        #[serde(default, deserialize_with = "null_default")]
        share_status: String,
    }

    let unexpected_status = || format!("HTTP状态码: {}", status.as_u16());
    let reply = serde_json::from_slice::<Option<Reply>>(body)
        .ok()
        .flatten()
        .unwrap_or_default();
    let code = reply.code.trim();
    if matches!(status.as_u16(), 200 | 400 | 404)
        && (code == "NotFound.ShareLink"
            || reply.message.trim().trim_end_matches('。') == "你打开的链接有误，请重试")
    {
        return ("bad", "分享链接不存在".to_owned());
    }
    if !code.is_empty() {
        let summary = if reply.message.trim().is_empty() {
            code.to_owned()
        } else {
            reply.message
        };
        return match code {
            "ShareLinkNotFound" => ("bad", summary),
            "ShareLink.Cancelled" if status == reqwest::StatusCode::BAD_REQUEST => {
                ("bad", "分享者已取消分享".to_owned())
            }
            "ShareLink.Forbidden" if status == reqwest::StatusCode::BAD_REQUEST => {
                ("bad", "文件违规，该文件已禁止访问".to_owned())
            }
            "ShareLinkPasswordRequired" => ("locked", "需要提取码".to_owned()),
            "ShareLinkPasswordInvalid" | "ShareLink.PwdError" | "InvalidParameter.SharePwd" => {
                ("locked", "提取码错误".to_owned())
            }
            _ => ("uncertain", summary),
        };
    }
    let share_status = reply.share_status.trim().to_ascii_lowercase();
    if matches!(
        share_status.as_str(),
        "expired" | "disabled" | "cancelled" | "canceled"
    ) {
        return (
            "bad",
            if reply.message.trim().is_empty() {
                "链接失效".to_owned()
            } else {
                reply.message
            },
        );
    }
    if matches!(step, AliyunStep::Verify(_)) {
        return if status == reqwest::StatusCode::OK
            && reply
                .share_token
                .is_some_and(|token| !token.trim().is_empty())
        {
            ("ok", "链接有效".to_owned())
        } else {
            ("uncertain", "提取码验证未确认".to_owned())
        };
    }
    if reply.need_pwd == Some(true) {
        return ("locked", "需要提取码".to_owned());
    }
    if reply.file_count == Some(0) {
        return ("uncertain", "分享内容为空(file_count=0)".to_owned());
    }
    if status == reqwest::StatusCode::OK
        && matches!(share_status.as_str(), "" | "enabled" | "normal")
        && (!reply.share_name.is_empty()
            || !reply.share_title.is_empty()
            || reply.file_count.is_some_and(|count| count > 0))
    {
        return ("ok", "链接有效".to_owned());
    }
    if status != reqwest::StatusCode::OK {
        return (
            "uncertain",
            if reply.message.trim().is_empty() {
                unexpected_status()
            } else {
                reply.message
            },
        );
    }
    ("uncertain", reply.message)
}

fn share_path_id(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    let id = url.path().strip_prefix("/s/")?.split('/').next()?;
    (!id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then(|| id.to_owned())
}

fn classify_123(status: reqwest::StatusCode, body: &[u8]) -> (&'static str, String) {
    #[derive(Deserialize)]
    struct Reply {
        code: i64,
        data: Option<ReplyData>,
        #[serde(default, deserialize_with = "null_default")]
        message: String,
    }
    #[derive(Deserialize)]
    struct ReplyData {
        #[serde(rename = "HasPwd")]
        has_pwd: Option<bool>,
        #[serde(
            rename = "ShareName",
            alias = "ShareTitle",
            default,
            deserialize_with = "null_default"
        )]
        share_name: String,
    }
    let reply = serde_json::from_slice::<Reply>(body);
    if let Ok(reply) = &reply {
        match reply.code {
            5104 => return ("bad", "分享链接已失效".to_owned()),
            5107 => return ("bad", "分享已被取消".to_owned()),
            _ => {}
        }
        if reply
            .data
            .as_ref()
            .is_some_and(|data| data.has_pwd == Some(true))
        {
            return ("locked", "需要提取码".to_owned());
        }
        if reply.code != 0
            && matches!(
                reply.message.trim(),
                "分享已失效" | "分享已过期" | "分享不存在" | "分享已取消"
            )
        {
            return ("bad", reply.message.clone());
        }
    }
    if !status.is_success() {
        return ("uncertain", format!("HTTP状态码: {}", status.as_u16()));
    }
    match reply {
        Ok(reply)
            if reply.code == 0
                && reply.data.as_ref().is_some_and(|data| {
                    data.has_pwd == Some(false) && !data.share_name.trim().is_empty()
                }) =>
        {
            ("ok", "链接有效".to_owned())
        }
        Ok(reply) if !reply.message.is_empty() => ("uncertain", reply.message),
        Ok(_) => ("uncertain", UNKNOWN_SUMMARY.to_owned()),
        Err(_) => ("uncertain", "响应解析失败".to_owned()),
    }
}

fn share_key_123(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    let parts: Vec<&str> = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect();
    let key = match parts.as_slice() {
        ["s", id, ..] => *id,
        [] | ["s"] => return None,
        [.., id] => *id,
    };
    let key = key.strip_suffix(".html").unwrap_or(key);
    (!key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then(|| key.to_owned())
}

#[cfg(test)]
mod protocol_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    fn test_client() -> Result<CheckClient, pansou_net::Error> {
        let mut budget = Budget::from_env(1, false);
        budget.response_bytes = Budget::CHECK_BYTES;
        budget.parser_bytes = Budget::CHECK_BYTES;
        CheckClient::new(
            reqwest::Client::builder().no_proxy(),
            Arc::new(Limits::new(1, &budget)),
        )
    }

    async fn read_request(socket: &mut TcpStream) -> std::io::Result<(String, Vec<u8>)> {
        let mut reader = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut headers).await?, 0);
        }
        let length = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map_or(Ok(0), |(_, value)| value.trim().parse::<usize>())
            .map_err(std::io::Error::other)?;
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        Ok((headers, body))
    }

    async fn write_reply(socket: &mut TcpStream, body: &str) -> std::io::Result<()> {
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await
    }

    #[test]
    fn classifies_123_share_states_and_extracts_share_key() {
        assert_eq!(
            share_key_123("https://www.123pan.com/s/Ab-19?pwd=44").as_deref(),
            Some("Ab-19")
        );
        assert_eq!(
            classify_123(reqwest::StatusCode::OK, br#"{"code":0}"#).0,
            "uncertain"
        );
        for code in [5104, 5107] {
            let body = serde_json::json!({"code":code, "data":null});
            assert_eq!(
                classify_123(reqwest::StatusCode::OK, body.to_string().as_bytes()).0,
                "bad"
            );
        }
        assert_eq!(
            classify_123(
                reqwest::StatusCode::OK,
                br#"{"code":1,"data":{"HasPwd":true}}"#
            )
            .0,
            "locked"
        );
        assert_eq!(
            classify_123(
                reqwest::StatusCode::OK,
                br#"{"code":9,"message":"expired"}"#
            )
            .0,
            "uncertain"
        );
        assert_eq!(
            classify_123(reqwest::StatusCode::FORBIDDEN, b"").0,
            "uncertain"
        );
        assert_eq!(
            classify_123(reqwest::StatusCode::OK, b"not-json").0,
            "uncertain"
        );
    }

    #[test]
    fn classifies_aliyun_share_states_and_extracts_share_id() -> anyhow::Result<()> {
        assert_eq!(
            share_path_id("https://www.alipan.com/s/share-123?pwd=1234").as_deref(),
            Some("share-123")
        );
        assert_eq!(
            classify_aliyun(
                AliyunStep::Info,
                reqwest::StatusCode::OK,
                br#"{"share_name":"folder","file_count":1}"#
            )
            .0,
            "ok"
        );
        assert_eq!(
            classify_aliyun(
                AliyunStep::Info,
                reqwest::StatusCode::OK,
                br#"{"code":"ShareLinkNotFound","message":"expired"}"#
            )
            .0,
            "bad"
        );
        assert_eq!(
            classify_aliyun(
                AliyunStep::Info,
                reqwest::StatusCode::OK,
                br#"{"file_count":0}"#
            )
            .0,
            "uncertain"
        );
        assert_eq!(
            classify_aliyun(AliyunStep::Info,
                reqwest::StatusCode::BAD_REQUEST,
                br#"{"code":"ShareLink.Cancelled","message":"share_link is cancelled by the creator"}"#
            ),
            ("bad", "分享者已取消分享".to_owned())
        );
        assert_eq!(
            classify_aliyun(
                AliyunStep::Info,
                reqwest::StatusCode::BAD_REQUEST,
                br#"{"code":"ShareLink.Forbidden","message":"share_link is forbidden"}"#
            )
            .0,
            "bad"
        );
        assert_eq!(
            classify_aliyun(
                AliyunStep::Info,
                reqwest::StatusCode::OK,
                br#"{"share_status":"disabled","file_count":0,"need_pwd":true}"#
            )
            .0,
            "bad"
        );
        assert_eq!(
            classify_aliyun(AliyunStep::Info, reqwest::StatusCode::OK, b"not-json").0,
            "uncertain"
        );
        for (status, body, state) in [
            (404, r#"{"code":"NotFound.ShareLink"}"#, "bad"),
            (400, r#"{"message":"你打开的链接有误，请重试"}"#, "bad"),
            (404, "<html>Not Found</html>", "uncertain"),
            (200, r#"{"has_pwd":true,"file_count":1}"#, "locked"),
        ] {
            let status = reqwest::StatusCode::from_u16(status)?;
            assert_eq!(
                classify_aliyun(AliyunStep::Info, status, body.as_bytes()).0,
                state
            );
        }
        for (status, body, state) in [
            (200, r#"{"share_token":"verified"}"#, "ok"),
            (
                200,
                r#"{"share_token":"","share_name":"folder"}"#,
                "uncertain",
            ),
            (400, r#"{"code":"ShareLink.PwdError"}"#, "locked"),
            (404, r#"{"code":"NotFound.ShareLink"}"#, "bad"),
            (429, r#"{"code":"AccessLimit"}"#, "uncertain"),
        ] {
            let status = reqwest::StatusCode::from_u16(status)?;
            assert_eq!(
                classify_aliyun(AliyunStep::Verify("fixture"), status, body.as_bytes()).0,
                state
            );
        }
        Ok(())
    }

    #[test]
    fn classifies_quark_details_and_extracts_password() {
        use serde_json::json;

        assert_eq!(
            cloud_drive_share_info("https://pan.quark.cn/share/folder"),
            None
        );
        assert_eq!(
            cloud_drive_share_info("https://pan.quark.cn/s/abc123?pwd=2468"),
            Some(("abc123".to_owned(), "2468".to_owned()))
        );
        assert_eq!(
            classify_drive_detail(br#"{"code":0,"data":{"list":[{}],"share":{"status":1}}}"#).0,
            "ok"
        );
        assert_eq!(
            classify_drive_detail(
                br#"{"code":0,"data":{"list":[{}],"share":{"status":1},"is_expire":true}}"#
            )
            .0,
            "bad"
        );
        assert_eq!(classify_drive_detail(br#"{"code":41008}"#).0, "uncertain");
        assert_eq!(
            classify_drive_detail(br#"{"code":0,"data":{"is_owner":false,"list":[]}}"#).0,
            "uncertain"
        );
        for (status, violation, list, expected) in [
            (3, true, json!([]), "bad"),
            (3, false, json!([]), "bad"),
            (3, false, json!(null), "uncertain"),
            (3, false, json!([{}]), "ok"),
            (1, true, json!([{}]), "ok"),
            (1, false, json!([]), "uncertain"),
        ] {
            let body = json!({"code":0, "data":{
                "share":{"status":status, "partial_violation":violation},
                "list":list
            }});
            assert_eq!(
                classify_drive_detail(body.to_string().as_bytes()).0,
                expected
            );
        }
        assert_eq!(
            classify_drive_detail(br#"{"code":1,"message":"expired","data":null}"#),
            ("uncertain", "expired".into())
        );
        assert_eq!(
            classify_drive_detail(br#"{"code":1,"message":"PASSCODE","data":null}"#).0,
            "locked"
        );
        assert_eq!(
            classify_drive_detail(br#"{"data":{"list":null,"is_expire":true}}"#),
            ("uncertain", UNKNOWN_SUMMARY.into())
        );
    }

    #[test]
    fn classifies_drive_errors_without_guessing_from_html() {
        for code in [41004, 41006, 41011, 41012, 41031] {
            let body = serde_json::json!({"code":code, "data":null});
            assert_eq!(classify_drive_detail(body.to_string().as_bytes()).0, "bad");
        }
        assert_eq!(
            classify_drive_detail(b"<title>drive.uc.cn</title>").0,
            "uncertain"
        );
    }

    #[test]
    fn classifies_baidu_verify_and_list_responses() -> anyhow::Result<()> {
        assert_eq!(baidu_share_info("https://pan.baidu.com/s/"), None);
        assert_eq!(
            baidu_share_info("https://pan.baidu.com/share/init?surl="),
            None
        );
        assert_eq!(
            baidu_share_info("https://pan.baidu.com/s/1AbCd?pwd=1234"),
            Some(("AbCd".to_owned(), "1234".to_owned()))
        );
        assert_eq!(
            baidu_share_info("https://pan.baidu.com/share/init?surl=AbCd"),
            Some(("AbCd".to_owned(), String::new()))
        );
        assert_eq!(
            classify_baidu_verify(br#"{"errno":0,"randsk":"cookie"}"#),
            Ok("cookie".to_owned())
        );
        assert!(matches!(
            classify_baidu_verify(br#"{"errno":-9}"#),
            Err(("locked", _))
        ));
        assert!(matches!(
            classify_baidu_verify(br#"{"errno":105}"#),
            Err(("bad", _))
        ));
        for (body, expected) in [
            (r#"{"errno":0,"list":[{}]}"#, "ok"),
            (r#"{"errno":-7}"#, "bad"),
            (r#"{"errno":-21}"#, "uncertain"),
            (r#"{"errno":0,"list":null}"#, "uncertain"),
            (r#"{"errno":-12,"list":null}"#, "locked"),
        ] {
            let reply = serde_json::from_str(body)?;
            assert_eq!(classify_baidu_list(reply).0, expected);
        }
        assert!(serde_json::from_slice::<BaiduListReply>(b"not-json").is_err());
        Ok(())
    }

    #[test]
    fn replays_go_check_protocol_responses() -> anyhow::Result<()> {
        #[derive(Deserialize)]
        struct Fixture {
            cases: Vec<Case>,
        }
        #[derive(Deserialize)]
        struct Case {
            name: String,
            disk: String,
            status: u16,
            body: String,
            #[serde(flatten)]
            go: Expected,
            rust: Option<Expected>,
        }
        #[derive(Deserialize)]
        struct Expected {
            state: String,
            summary: String,
        }
        let fixture: Fixture = serde_json::from_str(include_str!(
            "../../../tests/fixtures/check_protocols_go.json"
        ))?;
        let mut mismatches = Vec::new();
        for case in fixture.cases {
            let status = reqwest::StatusCode::from_u16(case.status)?;
            let body = case.body.as_bytes();
            let actual = match case.disk.as_str() {
                "115" => classify_115(body),
                "tianyi" => classify_tianyi(status, body, ""),
                "123" => classify_123(status, body),
                "aliyun" => classify_aliyun(AliyunStep::Info, status, body),
                disk => anyhow::bail!("unknown fixture disk {disk}"),
            };
            let expected = case.rust.unwrap_or(case.go);
            if (actual.0, actual.1.as_str()) != (expected.state.as_str(), expected.summary.as_str())
            {
                mismatches.push(format!(
                    "{}: got {actual:?}, expected {:?}",
                    case.name,
                    (expected.state, expected.summary)
                ));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        Ok(())
    }

    #[test]
    fn extracts_and_classifies_tianyi_share_states() {
        assert_eq!(
            tianyi_share_info("https://cloud.189.cn/t/AbCd?accessCode=2468", "fallback"),
            Some(("AbCd".to_owned(), "2468".to_owned()))
        );
        assert_eq!(
            tianyi_share_info("https://cloud.189.cn/web/share?code=ZyXw", "fallback"),
            Some(("ZyXw".to_owned(), "fallback".to_owned()))
        );
        assert_eq!(
            tianyi_share_info("https://cloud.189.cn/#/t/HashCode", ""),
            Some(("HashCode".to_owned(), String::new()))
        );
        assert_eq!(
            tianyi_share_info("https://cloud.189.cn/t/AbCd?pwd=&password=2%2B68", ""),
            Some(("AbCd".to_owned(), "2+68".to_owned()))
        );
        let protected = b"<shareVO><needAccessCode>1</needAccessCode><shareId>42</shareId><accessCode/></shareVO>";
        assert_eq!(
            classify_tianyi(reqwest::StatusCode::OK, protected, "").0,
            "locked"
        );
        let verified = br#"{"needAccessCode":1,"shareId":42,"accessCode":"2468"}"#;
        assert_eq!(
            classify_tianyi(reqwest::StatusCode::OK, verified, "2468").0,
            "ok"
        );
        for password in ["", "wrong"] {
            assert_ne!(
                classify_tianyi(reqwest::StatusCode::OK, verified, password).0,
                "ok"
            );
        }
        assert_ne!(
            classify_tianyi(reqwest::StatusCode::BAD_REQUEST, verified, "2468").0,
            "ok"
        );
        assert_eq!(
            classify_tianyi(
                reqwest::StatusCode::OK,
                b"<shareVO><shareId>42</shareId></shareVO>",
                "",
            )
            .0,
            "ok"
        );
        assert_eq!(
            classify_tianyi(
                reqwest::StatusCode::OK,
                br#"{"error_code":"ShareExpiredError"}"#,
                "2468",
            )
            .0,
            "bad"
        );
        assert_eq!(
            classify_tianyi(
                reqwest::StatusCode::OK,
                r#"{"res_message":"请输入访问码"}"#.as_bytes(),
                "",
            )
            .0,
            "locked"
        );
        assert_eq!(
            classify_tianyi(reqwest::StatusCode::OK, b"not-json", ""),
            ("uncertain", "无法确认链接状态".to_owned())
        );
    }

    #[test]
    fn extracts_and_classifies_115_share_states() {
        assert_eq!(
            share_115("https://115cdn.com/s/AbCd?password=2468", "fallback"),
            Some(("AbCd".to_owned(), "2468".to_owned()))
        );
        assert_eq!(
            share_115("https://115cdn.com/s/AbCd#/share?password=1357", "fallback"),
            Some(("AbCd".to_owned(), "1357".to_owned()))
        );
        assert_eq!(
            share_115("https://115cdn.com/s/AbCd", "fallback"),
            Some(("AbCd".to_owned(), "fallback".to_owned()))
        );
        assert_eq!(
            classify_115(br#"{"state":true,"errno":0,"data":{"share_state":1}}"#),
            ("ok", "链接有效".to_owned())
        );
        assert_eq!(
            classify_115(br#"{"error":"receive_code invalid"}"#).0,
            "locked"
        );
        assert_eq!(
            classify_115(br#"{"state":true,"errno":0,"data":{"share_state":2}}"#).0,
            "bad"
        );
        assert_eq!(classify_115(br#"{"errno":4100010}"#).0, "bad");
        assert_eq!(classify_115(br#"{"errno":4100012}"#).0, "locked");
        assert_eq!(classify_115(br#"{"errno":990002}"#).0, "uncertain");
        assert_eq!(classify_115(b"not-json").0, "uncertain");
    }

    #[test]
    fn recognizes_expired_115_links_without_treating_other_expirations_as_invalid() {
        for body in [
            r#"{"state":true,"errno":0,"data":{"share_state":7,"shareinfo":{"share_state":7,"forbid_reason":"链接已过期"}}}"#,
            r#"{"state":true,"data":{"shareinfo":{"share_state":7,"forbid_reason":"链接已过期"}}}"#,
            r#"{"state":false,"error":"链接已过期"}"#,
        ] {
            assert_eq!(classify_115(body.as_bytes()), ("bad", "链接已过期".into()));
        }
        for body in [
            r#"{"state":true,"data":{"shareinfo":{"forbid_reason":"登录已过期"}}}"#,
            r#"{"state":false,"error":"验证码已过期"}"#,
        ] {
            assert_eq!(classify_115(body.as_bytes()).0, "uncertain");
        }
    }

    #[test]
    fn extracts_and_classifies_xunlei_share_states() {
        assert_eq!(
            xunlei_share_info("https://pan.xunlei.com/s/AbCd?pwd=2468", "other"),
            Some(("AbCd".to_owned(), "2468".to_owned()))
        );
        assert_eq!(xunlei_share_info("https://example.com/s/AbCd", ""), None);
        assert_eq!(
            classify_xunlei(br#"{"share_status":"OK"}"#),
            ("ok", "链接有效".to_owned())
        );
        assert_eq!(
            classify_xunlei(br#"{"error":"pass_code required"}"#).0,
            "locked"
        );
        assert_eq!(
            classify_xunlei(
                r#"{"share_status":"DELETED","share_status_text":"分享已失效"}"#.as_bytes()
            ),
            ("bad", "分享已失效".to_owned())
        );
        for field in ["error_description", "share_status_text"] {
            let body = serde_json::json!({field:"分享包含敏感资源"});
            assert_eq!(classify_xunlei(body.to_string().as_bytes()).0, "bad");
        }
        let banned =
            r#"{"error":"get_share_user_banned","error_code":7,"error_description":"暂无文件"}"#;
        assert_eq!(classify_xunlei(banned.as_bytes()).0, "bad");
        assert_eq!(
            classify_xunlei(r#"{"error_description":"暂无文件"}"#.as_bytes()).0,
            "uncertain"
        );
        assert_eq!(
            classify_xunlei(r#"{"error_description":"验证码无效"}"#.as_bytes()).0,
            "uncertain"
        );
        assert_eq!(classify_xunlei(b"not-json").0, "uncertain");
    }

    #[test]
    fn normalizes_mobile_links_without_losing_share_ids() -> Result<(), url::ParseError> {
        for (raw, id) in [
            ("https://yun.139.com/shareweb/#/w/i/AbCd?from=web", "AbCd"),
            (
                "https://www.yun.139.com/shareweb/#/w/i/EfGh&from=web",
                "EfGh",
            ),
            ("https://caiyun.139.com/w/i/ZyXw#fragment", "ZyXw"),
            ("https://www.caiyun.139.com/m/i?QqRr&from=web", "QqRr"),
            ("https://caiyun.feixin.10086.cn/MnOp", "MnOp"),
        ] {
            let normalized = normalize(&CheckItem {
                disk_type: "mobile".into(),
                url: raw.into(),
                password: String::new(),
                ..Default::default()
            });
            assert_eq!(mobile_share_id(&Url::parse(&normalized)?), Some(id));
            if raw.contains("/shareweb/") {
                assert!(normalized.ends_with(&format!("#/w/i/{id}")));
            }
        }
        for invalid in [
            "https://example.com/w/i/AbCd",
            "https://yun.139.com/#/w/i/AbCd",
            "https://yun.139.com/shareweb/#/w/i/?from=web",
            "https://caiyun.139.com/w/i/",
            "https://caiyun.139.com/m/i?&from=web",
        ] {
            assert_eq!(mobile_share_id(&Url::parse(invalid)?), None);
        }
        Ok(())
    }

    #[test]
    fn classifies_mobile_share_states() {
        for (body, state, summary) in [
            (
                r#"{"resultCode":"0","data":{}}"#,
                "uncertain",
                UNKNOWN_SUMMARY,
            ),
            (
                r#"{"resultCode":"0","data":{"caLst":[{}],"coLst":null}}"#,
                "ok",
                "链接有效",
            ),
            (
                r#"{"resultCode":"0","data":{"caLst":null,"coLst":[{}]}}"#,
                "ok",
                "链接有效",
            ),
            (
                r#"{"resultCode":0,"data":{"caLst":[],"coLst":null}}"#,
                "uncertain",
                UNKNOWN_SUMMARY,
            ),
            (
                r#"{"resultCode":0,"data":{"fileList":[{}]}}"#,
                "ok",
                "链接有效",
            ),
            (
                r#"{"resultCode":"0","data":{"list":[{}]}}"#,
                "ok",
                "链接有效",
            ),
            (
                r#"{"resultCode":"0","data":null,"desc":"请输入访问码"}"#,
                "locked",
                "请输入访问码",
            ),
            (r#"{"desc":"分享已过期"}"#, "bad", "分享已过期"),
            (r#"{"resultCode":200000727}"#, "bad", "外链不存在或已取消"),
            (
                r#"{"desc":"外链不存在/外链被分享者取消"}"#,
                "bad",
                "外链不存在/外链被分享者取消",
            ),
            (r#"{"resultCode":"42"}"#, "uncertain", "错误码: 42"),
            (
                r#"{"resultCode":"42","desc":"系统繁忙"}"#,
                "uncertain",
                "系统繁忙",
            ),
            (r#"{}"#, "uncertain", "无法确认链接状态"),
            ("not-json", "uncertain", "响应解析失败"),
        ] {
            assert_eq!(
                classify_mobile(body.as_bytes()),
                (state, summary.to_owned())
            );
        }
    }

    #[test]
    fn rejects_malformed_mobile_responses() {
        for size in [0, 15, 16, 17, 31, 32] {
            assert!(decrypt_mobile_payload(&mut vec![0; size]).is_err());
        }
    }

    #[tokio::test]
    async fn requests_123_api_and_bounds_response_body() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = vec![0; 2048];
            let _ = socket.read(&mut request).await?;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 10\r\nconnection: close\r\n\r\n{\"code\":0}")
                .await?;
            Ok::<(), std::io::Error>(())
        });
        let client = test_client()?;
        let endpoint = format!("http://{address}/api/share/info?shareKey=demo");
        assert_eq!(check_123_at(&client, &endpoint).await.0, "uncertain");
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn posts_aliyun_share_id_and_classifies_response() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            for (info, verify) in [
                (r#"{"share_name":"folder","file_count":1}"#, false),
                (r#"{"has_pwd":true}"#, false),
                (r#"{"has_pwd":true}"#, true),
                (r#"{"need_pwd":true}"#, true),
            ] {
                let (headers, payload) = read_request(&mut socket).await?;
                assert!(headers.starts_with(
                    "POST /adrive/v3/share_link/get_share_by_anonymous?share_id=share-123 "
                ));
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&payload)?,
                    serde_json::json!({"share_id":"share-123"})
                );
                write_reply(&mut socket, info).await?;
                if verify {
                    let (headers, payload) = read_request(&mut socket).await?;
                    assert!(headers.starts_with("POST /v2/share_link/get_share_token "));
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&payload)?,
                        serde_json::json!({"share_id":"share-123", "share_pwd":"2+68"})
                    );
                    write_reply(&mut socket, r#"{"share_token":"fixture"}"#).await?;
                }
            }
            Ok::<(), anyhow::Error>(())
        });
        let client = test_client()?;
        let url = "https://www.aliyundrive.com/s/share-123";
        for (suffix, password, expected) in [
            ("", "2+68", "ok"),
            ("", "", "locked"),
            ("", "2+68", "ok"),
            ("?pwd=2%2B68", "", "ok"),
        ] {
            let result = check_aliyun_at(&client, &format!("{url}{suffix}"), password, &base).await;
            assert_eq!(result.0, expected);
        }
        server.await??;
        Ok(())
    }

    // Exercise the complete cache path through a loopback HTTP proxy.
    const FIXTURE_UC: CloudDriveApi<'static> = CloudDriveApi {
        token: "http://pc-api.uc.cn/token?pr=UCBrowser&fr=pc",
        detail: "http://pc-api.uc.cn/detail?fr=pc",
        ..UC_API
    };
    const UC_TOKEN: &str = r#"{"code":0,"data":{"stoken":"token"}}"#;
    const UC_FILES: &str = r#"{"code":0,"data":{"list":[{}]}}"#;
    const UC_LOCKED: &str = r#"{"code":41008}"#;

    fn uc_checker(proxy: String) -> CheckService {
        let budget = Budget::from_env(1, true);
        let mut service = CheckService::with_limits(
            Arc::new(Limits::new(32, &budget)),
            &budget,
            ProxyConfig::new(proxy, String::new()),
        );
        service.uc_api = FIXTURE_UC;
        service
    }

    fn uc_service(config: pansou_core::Config, proxy: &str) -> anyhow::Result<Arc<crate::Service>> {
        let mut service = crate::Service::with_plugins_and_proxy(
            config,
            vec![],
            ProxyConfig::new(proxy.to_owned(), String::new()),
        )?;
        Arc::get_mut(&mut service)
            .ok_or_else(|| anyhow::anyhow!("shared service"))?
            .check
            .uc_api = FIXTURE_UC;
        Ok(service)
    }

    fn uc_batch(count: usize) -> CheckRequest {
        CheckRequest {
            items: (0..count)
                .map(|i| CheckItem {
                    disk_type: "uc".into(),
                    url: format!("http://drive.uc.cn/s/demo#view{i}"),
                    password: String::new(),
                    ..Default::default()
                })
                .collect(),
            proxy: String::new(),
            proxy_url: String::new(),
            view_token: String::new(),
        }
    }

    #[tokio::test]
    async fn coalesces_concurrent_checks_and_retries_uncertain_results() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = format!("http://{}", listener.local_addr()?);
        let service = uc_checker(proxy);
        let server = tokio::spawn(async move {
            for body in ["loading", UC_TOKEN, UC_FILES] {
                let (mut socket, _) = listener.accept().await?;
                let (headers, payload) = read_request(&mut socket).await?;
                if body == UC_FILES {
                    assert!(headers.starts_with("GET http://pc-api.uc.cn/detail?fr=pc&pwd_id=demo&stoken=token&ver=2&pr=UCBrowser&_fetch_share=1 "));
                } else {
                    assert!(
                        headers.starts_with("POST http://pc-api.uc.cn/token?pr=UCBrowser&fr=pc ")
                    );
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&payload)?["pwd_id"],
                        "demo"
                    );
                }
                write_reply(&mut socket, body).await?;
            }
            Ok::<(), std::io::Error>(())
        });
        for (state, lifetime) in [
            ("uncertain", Duration::from_secs(1800)),
            ("ok", check_ttl("ok")),
        ] {
            let (left, right) = tokio::try_join!(
                service.check_links(uc_batch(16)),
                service.check_links(uc_batch(16))
            )?;
            let checked_at = left.results[0].checked_at;
            for response in [left, right] {
                assert_eq!(response.results.len(), 16);
                for (i, result) in response.results.iter().enumerate() {
                    assert_eq!(result.url, format!("http://drive.uc.cn/s/demo#view{i}"));
                    assert_eq!(result.state, state);
                    assert!(!result.cache_hit);
                    assert_eq!(result.checked_at, checked_at);
                    assert_eq!(result.expires_at, checked_at + lifetime.as_millis());
                }
            }
        }
        server.await??;
        let cached = service.check_links(uc_batch(1)).await?;
        assert!(cached.results[0].cache_hit);
        assert_eq!(cached.results[0].state, "ok");
        Ok(())
    }

    #[tokio::test]
    async fn restart_keeps_stable_checks_private_and_preserves_deadlines() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = pansou_core::Config {
            cache: Some(dir.path().into()),
            outbound: 1,
            ..pansou_core::Config::with_workers(1)
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = format!(
            "http://user:private-proxy-secret@{}",
            listener.local_addr()?
        );
        let batch = |password: &str| {
            let mut batch = uc_batch(8);
            for item in &mut batch.items {
                item.password = password.into();
            }
            batch
        };
        let server = tokio::spawn(async move {
            for body in [UC_TOKEN, UC_FILES, "loading", UC_LOCKED, "loading"] {
                let (mut socket, _) = listener.accept().await?;
                read_request(&mut socket).await?;
                write_reply(&mut socket, body).await?;
            }
            Ok::<(), std::io::Error>(())
        });
        let first = uc_service(config.clone(), &proxy)?;
        let before = first.check_links(batch("private-share-code")).await?;
        assert!(
            before
                .results
                .iter()
                .all(|r| !r.cache_hit && r.state == "ok")
        );
        let uncertain = first.check_links(batch("another-code")).await?;
        assert_eq!(uncertain.results[0].state, "uncertain");
        assert_eq!(first.resources()["outbound_attempts"], 3);
        first.shutdown().await?;
        for entry in std::fs::read_dir(dir.path().join("checks"))? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "redb")
            {
                let file = std::fs::read(path)?;
                for secret in [
                    "private-proxy-secret",
                    "private-share-code",
                    "drive.uc.cn/s/demo",
                    "链接有效",
                ] {
                    assert!(
                        !file
                            .windows(secret.len())
                            .any(|part| part == secret.as_bytes())
                    );
                }
            }
        }
        let second = uc_service(config.clone(), &proxy)?;
        let after = second.check_links(batch("private-share-code")).await?;
        assert_eq!(second.resources()["outbound_attempts"], 0);
        assert!(after.results.iter().all(|r| r.cache_hit
            && r.state == "ok"
            && r.checked_at == before.results[0].checked_at
            && r.expires_at == before.results[0].expires_at));
        let retry = second.check_links(batch("another-code")).await?;
        assert_eq!(retry.results[0].state, "locked");
        assert_eq!(second.resources()["outbound_attempts"], 1);
        second.shutdown().await?;
        let third = uc_service(config.clone(), &proxy)?;
        let locked = third.check_links(batch("another-code")).await?;
        assert!(locked.results[0].cache_hit);
        assert_eq!(locked.results[0].expires_at, retry.results[0].expires_at);
        assert_eq!(third.resources()["outbound_attempts"], 0);
        let effective = third.config.clone();
        third.shutdown().await?;
        let changed = uc_service(config, &proxy.replace("private-proxy-secret", "different"))?;
        let different = changed.check_links(batch("private-share-code")).await?;
        assert!(!different.results[0].cache_hit);
        assert_eq!(different.results[0].state, "uncertain");
        assert_eq!(changed.resources()["outbound_attempts"], 1);
        server.await??;
        changed.shutdown().await?;

        // A damaged key file disables only the optional check database.
        std::fs::write(dir.path().join("checks/keys"), b"truncated")?;
        let fourth = crate::Service::with_plugins(effective.clone(), vec![])?;
        assert!(fourth.resources()["check_disk"].is_null());
        assert_eq!(fourth.config.budget.l1_bytes, effective.budget.l1_bytes);
        for hit in [false, true] {
            let mut unsupported = uc_batch(1);
            unsupported.items[0].disk_type = "unknown".into();
            assert_eq!(
                fourth.check_links(unsupported).await?.results[0].cache_hit,
                hit
            );
        }
        fourth.shutdown().await
    }

    #[test]
    fn refuses_expired_future_or_malformed_disk_checks() {
        let now = now_ms();
        let ttl = 6 * 3_600_000;
        for (state, checked_at, expires_at) in [
            ("bad", now - ttl, now),
            ("bad", now + ttl, now + 2 * ttl),
            ("bad", now, now + 1),
            ("uncertain", now, now + ttl),
            ("unknown", now, now + ttl),
        ] {
            assert!(
                CachedResult::restore(CheckEntry {
                    state: state.into(),
                    summary: String::new(),
                    checked_at,
                    expires_at,
                    classification_version: 0,
                })
                .is_none()
            );
        }
    }

    #[tokio::test]
    async fn refreshes_an_expired_persisted_check_after_restart() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = pansou_core::Config {
            cache: Some(dir.path().into()),
            cache_shards: 1,
            ..pansou_core::Config::with_workers(1)
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = format!("http://{}", listener.local_addr()?);
        let first = uc_service(config.clone(), &proxy)?;
        let disk = first
            .check
            .disk
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing check disk"))?;
        let item = uc_batch(1).items.remove(0);
        let key = disk.key(
            &first.check.proxy_scope(""),
            &format!("uc/share-detail/classification-{CLASSIFICATION_VERSION}"),
            &normalize(&item),
            &item.password,
        );
        let expires_at = now_ms() + 5000;
        let checked_at = expires_at - 6 * 3_600_000;
        let pansou_cache::Write::Queued(commit) = disk
            .put(
                key,
                "bad",
                "链接失效",
                checked_at,
                expires_at,
                CLASSIFICATION_VERSION,
            )
            .await?
        else {
            anyhow::bail!("check did not enter the writer queue");
        };
        assert!(matches!(commit.await?, pansou_cache::Commit::Committed));
        first.shutdown().await?;

        let second = uc_service(config.clone(), &proxy)?;
        let cached = second.check_links(uc_batch(1)).await?;
        assert!(cached.results[0].cache_hit);
        assert_eq!(cached.results[0].expires_at, expires_at);
        assert_eq!(second.resources()["outbound_attempts"], 0);
        second.shutdown().await?;
        tokio::time::sleep(Duration::from_millis(
            u64::try_from(expires_at.saturating_sub(now_ms()))? + 1,
        ))
        .await;

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            read_request(&mut socket).await?;
            write_reply(&mut socket, UC_LOCKED).await
        });
        let third = uc_service(config, &proxy)?;
        let refreshed = third.check_links(uc_batch(1)).await?;
        assert!(!refreshed.results[0].cache_hit);
        assert_eq!(refreshed.results[0].state, "locked");
        assert_eq!(third.resources()["outbound_attempts"], 1);
        assert_eq!(third.resources()["outbound_active"], 0);
        server.await??;
        third.shutdown().await
    }

    #[tokio::test]
    async fn status_reads_completed_memory_without_loading_disk_or_waiting() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = pansou_core::Config {
            cache: Some(dir.path().into()),
            ..pansou_core::Config::with_workers(1)
        };
        let service = crate::Service::with_plugins(config.clone(), vec![])?;
        let disk = service
            .check
            .disk
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing check disk"))?;
        let item = |url: &str, password: &str| CheckItem {
            disk_type: "baidu".into(),
            url: url.into(),
            password: password.into(),
            ..Default::default()
        };
        let valid = "https://pan.baidu.com/s/1cached";
        // A share URL without an ID returns uncertain without making an HTTP request.
        let legacy = "https://pan.baidu.com/";
        let batch = |proxy: &str, items| CheckRequest {
            proxy: String::new(),
            proxy_url: proxy.into(),
            view_token: String::new(),
            items,
        };
        let timestamp = now_ms();
        for (disk_type, url, password, version) in [
            (
                "baidu/classification-1",
                valid,
                "1234",
                CLASSIFICATION_VERSION,
            ),
            ("baidu/v2", legacy, "1234", 0),
        ] {
            let key = disk.key(
                &service.check.proxy_scope(""),
                disk_type,
                &normalize(&item(url, password)),
                password,
            );
            let pansou_cache::Write::Queued(commit) = disk
                .put(
                    key,
                    "ok",
                    "链接有效",
                    timestamp,
                    timestamp + check_ttl("ok").as_millis(),
                    version,
                )
                .await?
            else {
                anyhow::bail!("cache write was not queued");
            };
            assert!(matches!(commit.await?, pansou_cache::Commit::Committed));
        }
        service.shutdown().await?;
        let service = crate::Service::with_plugins(config, vec![])?;
        let lookup = || {
            batch(
                "",
                vec![
                    item(legacy, "1234"),
                    item(valid, "1234"),
                    item(valid, "different"),
                    item(valid, "1234"),
                ],
            )
        };
        assert!(
            service
                .check_status(lookup())
                .await?
                .results
                .iter()
                .all(|entry| entry.status == LinkStatus::Unknown)
        );
        let active = service
            .check_links(batch("", vec![item(valid, "1234"), item(legacy, "1234")]))
            .await?;
        assert!(active.results[0].cache_hit);
        assert_eq!(active.results[0].checked_at, timestamp);
        assert_eq!(active.results[0].validity.status, LinkStatus::Valid);
        assert_eq!(active.results[0].validity.checked_at, Some(timestamp));
        assert!(!active.results[1].cache_hit);
        assert_eq!(active.results[1].state, "uncertain");
        assert_eq!(active.results[1].validity.status, LinkStatus::Unknown);
        let statuses = service.check_status(lookup()).await?.results;
        assert_eq!(
            statuses
                .iter()
                .map(|entry| entry.status)
                .collect::<Vec<_>>(),
            [
                LinkStatus::Unknown,
                LinkStatus::Valid,
                LinkStatus::Unknown,
                LinkStatus::Valid
            ]
        );
        assert_eq!(statuses[1].checked_at, Some(timestamp));
        assert_eq!(
            statuses[1].expires_at,
            Some(timestamp + check_ttl("ok").as_millis())
        );
        assert_eq!(
            service
                .check_status(batch("http://8.8.8.8:8080", vec![item(valid, "1234")]))
                .await?
                .results[0]
                .status,
            LinkStatus::Unknown
        );

        let proxy: Arc<str> = "".into();
        let pending_url = "https://pan.baidu.com/s/pending";
        let pending_item = item(pending_url, "");
        let pending_key = CheckKey::new(&proxy, "baidu", normalize(&pending_item), "");
        {
            let inserting = service.check.results.try_get_with(
                pending_key,
                std::future::pending::<Result<CachedResult, CachedResult>>(),
            );
            tokio::pin!(inserting);
            assert!(futures_util::poll!(&mut inserting).is_pending());
            let results = tokio::time::timeout(
                Duration::from_millis(250),
                service.check_status(batch("", vec![pending_item])),
            )
            .await??;
            assert_eq!(results.results[0].status, LinkStatus::Unknown);
        }
        assert_eq!(service.resources()["outbound_attempts"], 0);
        service.shutdown().await
    }

    #[tokio::test]
    async fn validity_filters_both_search_views() -> anyhow::Result<()> {
        use pansou_core::{Link, Record, SearchRequest, ValidityMode};
        let service = crate::Service::with_plugins(
            pansou_core::Config {
                cache: None,
                ..pansou_core::Config::with_workers(1)
            },
            vec![],
        )?;
        let valid = "https://pan.quark.cn/s/valid";
        let invalid = "https://pan.baidu.com/s/1invalid";
        let unknown = "https://www.alipan.com/s/unknown";
        for (kind, url, state) in [("quark", valid, "ok"), ("baidu", invalid, "bad")] {
            let key = CheckKey::new(&"".into(), kind, normalize_link(kind, url, ""), "");
            service
                .check
                .results
                .insert(
                    key,
                    cache_result(state, String::new(), CLASSIFICATION_VERSION)
                        .map_err(|_| anyhow::anyhow!("expected cached state {state}"))?,
                )
                .await;
        }
        let row = |id: &str, datetime: &str, kind: &str, url: &str| Record {
            unique_id: id.into(),
            datetime: datetime.into(),
            title: "Demo".into(),
            links: vec![Link {
                kind: kind.into(),
                url: url.into(),
                datetime: if id == "winner" {
                    "2026-12-27T12:01:00Z".into()
                } else {
                    String::new()
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        let invalid_row = row("invalid", "2026-12-27T12:00:00Z", "baidu", invalid);
        let mut winner = row("winner", "2026-12-27T12:00:00Z", "quark", valid);
        winner.links.insert(0, invalid_row.links[0].clone());
        let snapshot = Arc::new(pansou_cache::Snapshot {
            records: vec![
                row("first", "2026-12-27T12:00:00Z", "other", valid),
                winner,
                invalid_row,
                row("unknown", "2026-12-27T12:00:00Z", "aliyun", unknown),
            ],
            ..Default::default()
        });
        for (mode, records, links) in [
            (ValidityMode::default(), 4, 3),
            (ValidityMode::ValidOrUnknown, 3, 2),
            (ValidityMode::Valid, 1, 1),
        ] {
            for (res, total) in [("all", records), ("merge", links), ("results", records)] {
                let response = service
                    .render_search(crate::SearchView {
                        req: SearchRequest {
                            kw: "demo".into(),
                            res: res.into(),
                            validity: mode,
                            ..Default::default()
                        },
                        plugins: vec![],
                        tg: None,
                        plugin_progress: vec![crate::Progress::cached(snapshot.clone())],
                        combination: None,
                        supplements: Vec::new(),
                    })
                    .await;
                assert_eq!(response.total, total, "{res}");
                let keep_invalid = matches!(mode, ValidityMode::All);
                if res != "results" {
                    assert_eq!(response.merged_by_type["other"][0].kind, "quark");
                    assert_eq!(
                        response.merged_by_type["other"][0]
                            .validity
                            .map(|validity| validity.status),
                        Some(LinkStatus::Valid)
                    );
                    assert_eq!(response.merged_by_type.contains_key("baidu"), keep_invalid);
                }
                assert_eq!(response.results.len(), response.result_validity.len());
                for (row, states) in response.results.iter().zip(&response.result_validity) {
                    assert_eq!(row.links.len(), states.len());
                    if row.unique_id == "winner" {
                        assert_eq!(states.len(), if keep_invalid { 2 } else { 1 });
                    }
                    for (link, state) in row.links.iter().zip(states) {
                        let status = match link.kind.as_str() {
                            "quark" => LinkStatus::Valid,
                            "baidu" => LinkStatus::Invalid,
                            _ => LinkStatus::Unknown,
                        };
                        assert_eq!(state.status, status);
                    }
                }
            }
        }
        assert_eq!(service.resources()["outbound_attempts"], 0);
        service.shutdown().await
    }

    #[tokio::test]
    async fn counts_redirect_hops_and_shares_the_retry_after_window() -> anyhow::Result<()> {
        let limits = Arc::new(Limits::new(1, &Budget::from_env(1, false)));
        let client = CheckClient::new(reqwest::Client::builder().no_proxy(), limits.clone())?;
        let first = TcpListener::bind("127.0.0.1:0").await?;
        let second = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/start", first.local_addr()?);
        let target = format!("http://{}/finish", second.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = first.accept().await?;
            read_request(&mut socket).await?;
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await?;
            let (mut socket, _) = second.accept().await?;
            let (headers, _) = read_request(&mut socket).await?;
            assert!(headers.starts_with("GET /finish HTTP/1.1"));
            assert!(!headers.contains("private-header"));
            socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 30\r\nContent-Length: 0\r\n\r\n").await?;
            Ok::<(), std::io::Error>(())
        });
        let request = client
            .post(&url)
            .header("cookie", "private-header")
            .body("payload");
        assert!(matches!(
            client.send(request).await,
            Err(pansou_net::Error::RateLimited)
        ));
        server.await??;
        assert!(matches!(
            client.send(client.get(&url)).await,
            Err(pansou_net::Error::RateLimited)
        ));
        assert_eq!(limits.started_attempts(), 2);
        assert_eq!(limits.available_attempts(), 1);
        assert_eq!(limits.reserved_bytes(), (0, 0));
        Ok(())
    }

    #[tokio::test]
    async fn refreshes_expired_results_with_the_new_state_ttl() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = format!("http://{}", listener.local_addr()?);
        let service = uc_checker(proxy);
        let key = CheckKey {
            proxy: "".into(),
            disk_type: "uc".into(),
            url: "http://drive.uc.cn/s/demo".into(),
            password: String::new(),
        };
        let expires_at = now_ms() + 30;
        service
            .results
            .insert(
                key,
                CachedResult {
                    classification_version: CLASSIFICATION_VERSION,
                    from_disk: false,
                    state: "bad",
                    summary: "链接失效".into(),
                    checked_at: expires_at - 6 * 3_600_000,
                    expires_at,
                },
            )
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            service.check_status(uc_batch(1)).await?.results[0].status,
            LinkStatus::Unknown
        );
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            read_request(&mut socket).await?;
            write_reply(&mut socket, UC_LOCKED).await
        });
        let refreshed = service.check_links(uc_batch(1)).await?;
        let result = &refreshed.results[0];
        assert!(!result.cache_hit);
        assert_eq!(result.state, "locked");
        assert_eq!(result.expires_at - result.checked_at, 12 * 3_600_000);
        server.await??;
        let repeated = service.check_links(uc_batch(1)).await?;
        assert!(repeated.results[0].cache_hit);
        assert_eq!(repeated.results[0].state, "locked");
        Ok(())
    }

    #[tokio::test]
    async fn checks_quark_token_then_detail() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let (first, body) = read_request(&mut socket).await?;
            assert!(first.starts_with("POST /token HTTP/1.1"));
            assert!(first.contains(CHECK_USER_AGENT));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body)?,
                serde_json::json!({
                    "pwd_id":"abc123", "passcode":"2468", "support_visit_limit_private_share":true
                })
            );
            write_reply(&mut socket, r#"{"code":0,"data":{"stoken":"s+&="}}"#).await?;
            let (second, _) = read_request(&mut socket).await?;
            assert!(second.starts_with(
                "GET /detail?pwd_id=abc123&stoken=s%2B%26%3D&ver=2&pr=ucpro&_fetch_share=1 HTTP/1.1"
            ));
            write_reply(
                &mut socket,
                r#"{"status":200,"code":0,"data":{"is_owner":false,"list":[{}]}}"#,
            )
            .await?;
            Ok::<(), std::io::Error>(())
        });
        let client = test_client()?;
        let token = format!("http://{address}/token");
        let detail = format!("http://{address}/detail");
        assert_eq!(
            check_cloud_drive(
                &client,
                "https://pan.quark.cn/s/abc123/folder?pwd=2468",
                &CloudDriveApi {
                    token: &token,
                    detail: &detail,
                    ..QUARK_API
                },
            )
            .await
            .0,
            "ok"
        );
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn quark_token_error_with_null_data_skips_detail()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/token", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            read_request(&mut socket).await?;
            write_reply(&mut socket, r#"{"code":41008,"data":null}"#).await
        });
        let client = test_client()?;
        let result = check_cloud_drive(
            &client,
            "https://pan.quark.cn/s/abc",
            &CloudDriveApi {
                token: &endpoint,
                detail: "",
                ..QUARK_API
            },
        )
        .await;
        server.await??;
        assert_eq!(result, ("locked", "需要提取码".into()));
        Ok(())
    }

    #[tokio::test]
    async fn drive_recognizes_terminated_shares_on_http_errors() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = format!("http://{}", listener.local_addr()?);
        let service = uc_checker(proxy);
        let cases = [
            (404, 41004, "文件不存在"),
            (404, 41006, ""),
            (404, 41011, ""),
            (404, 41012, ""),
            (403, 41031, "分享者用户封禁链接查看受限"),
        ];
        let server = tokio::spawn(async move {
            for (status, code, message) in cases {
                let (mut socket, _) = listener.accept().await?;
                read_request(&mut socket).await?;
                let body = serde_json::json!({"code":code, "status":status, "message":message})
                    .to_string();
                let response = format!(
                    "HTTP/1.1 {status} Error\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await?;
            }
            Ok::<(), std::io::Error>(())
        });
        for i in 0..cases.len() {
            let mut req = uc_batch(1);
            req.items[0].url = format!("https://drive.uc.cn/s/demo{i}");
            let response = service.check_links(req).await?;
            assert_eq!(response.results[0].validity.status, LinkStatus::Invalid);
        }
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn guangya_requires_files_and_preserves_the_full_share_id() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let (headers, body) = read_request(&mut socket).await?;
            assert!(headers.starts_with("POST /get_share_access_token "));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body)?["shareId"],
                "1234_ab-c"
            );
            write_reply(
                &mut socket,
                r#"{"msg":"success","data":{"accessToken":"ticket"}}"#,
            )
            .await?;
            let (headers, body) = read_request(&mut socket).await?;
            assert!(headers.starts_with("POST /get_share_page_files_list "));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body)?["accessToken"],
                "ticket"
            );
            write_reply(&mut socket, r#"{"msg":"success","data":{"list":[{}]}}"#).await
        });
        let result = check_guangya_at(
            &test_client()?,
            "https://www.guangyapan.com/s/1234_ab-c",
            &base,
        )
        .await;
        assert_eq!(result.0, "ok");
        server.await??;
        for (message, state) in [
            ("分享链接错误", "bad"),
            ("提取码错误", "locked"),
            ("验证码错误", "uncertain"),
        ] {
            let body = serde_json::json!({"msg":message,"code":200});
            assert!(
                matches!(guangya_data(reqwest::StatusCode::OK, body.to_string().as_bytes()), Err((actual, _)) if actual == state)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn baidu_list_minus_21_requires_an_explicit_missing_page() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            for page in [
                "<title>百度网盘-链接不存在</title>",
                "<title>安全验证</title>",
            ] {
                let (mut socket, _) = listener.accept().await?;
                let (list, _) = read_request(&mut socket).await?;
                assert!(list.starts_with("GET /share/list?"));
                write_reply(&mut socket, r#"{"errno":-21}"#).await?;
                let (request, _) = read_request(&mut socket).await?;
                assert!(request.starts_with("GET /s/1Ab-C_d HTTP/1.1"));
                assert!(!request.contains("cookie:"));
                write_reply(&mut socket, page).await?;
            }
            Ok::<_, std::io::Error>(())
        });
        for expected in ["bad", "uncertain"] {
            let result = check_baidu_at(
                &test_client()?,
                "https://pan.baidu.com/share/init?surl=Ab-C_d",
                &format!("http://{address}/share/verify"),
                &format!("http://{address}/share/list"),
            )
            .await;
            assert_eq!(result.0, expected);
        }
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn verifies_baidu_password_before_listing() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let (verify, body) = read_request(&mut socket).await?;
            assert!(verify.starts_with("POST /verify?surl=1AbCd&pwd=2%2B68 HTTP/1.1"));
            assert!(verify.contains(CHECK_USER_AGENT));
            assert!(
                verify.contains("referer: https://pan.baidu.com/share/init?pwd=2%2B68&surl=1AbCd")
            );
            assert_eq!(body, b"pwd=2%2B68&vcode=&vcode_str=");
            write_reply(&mut socket, r#"{"errno":0,"randsk":"test-value"}"#).await?;
            let (list, _) = read_request(&mut socket).await?;
            assert!(list.starts_with("GET /list?web=1&page=1&num=20&order=time&desc=1&showempty=0&shorturl=1AbCd&root=1&clienttype=0 HTTP/1.1"));
            assert!(list.contains("cookie: BDCLND=test-value"));
            write_reply(&mut socket, r#"{"errno":0,"list":null}"#).await
        });
        let client = test_client()?;
        let item = CheckItem {
            disk_type: "baidu".into(),
            url: "https://pan.baidu.com/share/init?surl=1AbCd&pwd=".into(),
            password: "2+68".into(),
            ..Default::default()
        };
        let result = check_baidu_at(
            &client,
            &normalize(&item),
            &format!("http://{address}/verify"),
            &format!("http://{address}/list"),
        )
        .await;
        server.await??;
        assert_eq!(result, ("uncertain", UNKNOWN_SUMMARY.into()));
        Ok(())
    }

    #[tokio::test]
    async fn baidu_does_not_list_after_incomplete_or_unavailable_verification() -> anyhow::Result<()>
    {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let limits = Arc::new(Limits::new(1, &Budget::from_env(1, false)));
        let client = CheckClient::new(reqwest::Client::builder().no_proxy(), limits.clone())?;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let (request, _) = read_request(&mut socket).await?;
            assert!(request.starts_with("POST /verify?"));
            write_reply(&mut socket, r#"{"errno":0}"#).await?;
            drop(socket);
            let (mut socket, _) = listener.accept().await?;
            let (request, _) = read_request(&mut socket).await?;
            assert!(request.starts_with("POST /verify?"));
            socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"errno\":-9}").await
        });
        for summary in ["验证凭据缺失", "HTTP状态码: 503"] {
            let result = check_baidu_at(
                &client,
                "https://pan.baidu.com/s/1AbCd?pwd=1234",
                &format!("http://{address}/verify"),
                &format!("http://{address}/list"),
            )
            .await;
            assert_eq!(result, ("uncertain", summary.to_owned()));
        }
        server.await??;
        assert_eq!(limits.started_attempts(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn requests_baidu_share_list() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = vec![0; 4096];
            let size = socket.read(&mut request).await?;
            let request = String::from_utf8_lossy(&request[..size]);
            assert!(request.starts_with("GET /list?"));
            assert!(request.contains("shorturl=AbCd"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 23\r\nconnection: close\r\n\r\n{\"errno\":0,\"list\":[{}]}")
                .await?;
            Ok::<(), std::io::Error>(())
        });
        let client = test_client()?;
        let endpoint = format!("http://{address}/list");
        assert_eq!(
            check_baidu_at(
                &client,
                "https://pan.baidu.com/s/1AbCd",
                "http://127.0.0.1/verify",
                &endpoint
            )
            .await
            .0,
            "ok"
        );
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn requests_tianyi_share_info_with_access_code() -> Result<(), Box<dyn std::error::Error>>
    {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = vec![0; 4096];
            let size = socket.read(&mut request).await?;
            let request = String::from_utf8_lossy(&request[..size]);
            assert!(request.starts_with("GET /share?"));
            assert!(request.contains(
                "shareCode=AbCd%EF%BC%88%E8%AE%BF%E9%97%AE%E7%A0%81%EF%BC%9A2468%EF%BC%89"
            ));
            assert!(request.to_ascii_lowercase().contains("sign-type: 1"));
            write_reply(
                &mut socket,
                "<shareVO><shareId>42</shareId><needAccessCode>1</needAccessCode><accessCode>2468</accessCode></shareVO>",
            )
            .await?;
            Ok::<(), std::io::Error>(())
        });
        let client = test_client()?;
        let endpoint = format!("http://{address}/share");
        assert_eq!(
            check_tianyi_at(
                &client,
                "AbCd",
                "2468",
                "https://cloud.189.cn/t/AbCd",
                &endpoint
            )
            .await
            .0,
            "ok"
        );
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn requests_115_share_snapshot_with_password() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = vec![0; 4096];
            let size = socket.read(&mut request).await?;
            let request = String::from_utf8_lossy(&request[..size]);
            assert!(request.starts_with("GET /snap?"));
            assert!(request.contains("share_code=AbCd"));
            assert!(request.contains("receive_code=2468"));
            assert!(request.contains("x-requested-with: XMLHttpRequest"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 49\r\nconnection: close\r\n\r\n{\"state\":true,\"errno\":0,\"data\":{\"share_state\":1}}")
                .await?;
            Ok::<(), std::io::Error>(())
        });
        let client = test_client()?;
        let endpoint = format!("http://{address}/snap");
        assert_eq!(
            check_115_at(&client, "AbCd", "2468", &endpoint).await.0,
            "ok"
        );
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn requests_xunlei_captcha_then_share_info() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut captcha_socket, _) = listener.accept().await?;
            let mut request = vec![0; 8192];
            let size = captcha_socket.read(&mut request).await?;
            let captcha_request = String::from_utf8_lossy(&request[..size]);
            assert!(captcha_request.starts_with("POST /captcha HTTP/1.1"));
            assert!(captcha_request.contains("get:/drive/v1/share"));
            captcha_socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 25\r\nconnection: close\r\n\r\n{\"captcha_token\":\"cap-1\"}")
                .await?;
            let (mut share_socket, _) = listener.accept().await?;
            let size = share_socket.read(&mut request).await?;
            let share_request = String::from_utf8_lossy(&request[..size]);
            assert!(share_request.starts_with("GET /share?"));
            assert!(share_request.contains("share_id=AbCd"));
            assert!(share_request.contains("pass_code=2468"));
            assert!(share_request.contains("x-captcha-token: cap-1"));
            share_socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 21\r\nconnection: close\r\n\r\n{\"share_status\":\"OK\"}")
                .await?;
            Ok::<(), std::io::Error>(())
        });
        let client = test_client()?;
        let captcha = format!("http://{address}/captcha");
        let share = format!("http://{address}/share");
        assert_eq!(
            check_xunlei_at(&client, "AbCd", "2468", &captcha, &share)
                .await
                .0,
            "ok"
        );
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn requests_encrypted_mobile_share_info() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        // Independent OpenSSL AES-128-CBC fixture with IV 00..0f and a non-null data object.
        let response_body = "AAECAwQFBgcICQoLDA0OD2C3SY9fSMHh8PXNDE6Cu8ZyBeuNHT7aYe33u0CKC3EIGFUcqWIBc/qQuLDhmcmMkQ==";
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let (headers, body) = read_request(&mut socket).await?;
            let headers = headers.to_ascii_lowercase();
            assert!(headers.starts_with("post /mobile http/1.1"));
            assert!(headers.contains("hcy-cool-flag: 1"));
            assert!(headers.contains("x-deviceinfo: ||3|12.27.0|chrome|"));
            assert!(headers.contains("content-type: application/json"));
            let encoded: String = serde_json::from_slice(&body).map_err(std::io::Error::other)?;
            let mut encrypted = STANDARD.decode(encoded).map_err(std::io::Error::other)?;
            let decrypted = decrypt_mobile_payload(&mut encrypted)
                .map_err(|_| std::io::Error::other("request decrypt failed"))?;
            let payload: serde_json::Value =
                serde_json::from_slice(decrypted).map_err(std::io::Error::other)?;
            assert_eq!(payload["getOutLinkInfoReq"]["linkID"], "AbCd");
            assert_eq!(payload["getOutLinkInfoReq"]["passwd"], "2468");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            socket.write_all(response.as_bytes()).await?;
            Ok::<(), std::io::Error>(())
        });
        let client = test_client()?;
        let endpoint = format!("http://{address}/mobile");
        let item = CheckItem {
            disk_type: "mobile".into(),
            url: "https://yun.139.com/shareweb/#/w/i/AbCd?from=web".into(),
            password: "2468".into(),
            ..Default::default()
        };
        let result = check_mobile_at(&client, &normalize(&item), &item.password, &endpoint).await;
        assert_eq!(result.0, "uncertain");
        server.await??;
        Ok(())
    }
}

fn normalize(item: &CheckItem) -> String {
    normalize_link(&item.disk_type, &item.url, &item.password)
}

fn normalize_link(disk_type: &str, raw: &str, password: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let Ok(mut url) = Url::parse(raw) else {
        return raw.to_owned();
    };
    // Keep only the fragment fields that affect the request and its cache key.
    let fragment = match disk_type {
        "mobile" if matches!(url.host_str(), Some("yun.139.com" | "www.yun.139.com")) => {
            mobile_share_id(&url).map(|id| format!("/w/i/{id}"))
        }
        "tianyi"
            if url.path().strip_prefix("/t/").is_none_or(str::is_empty)
                && !url.query_pairs().any(|(k, v)| k == "code" && !v.is_empty()) =>
        {
            url.fragment()
                .and_then(|fragment| fragment.strip_prefix("/t/"))
                .and_then(|rest| rest.split(['/', '?', '#', '&']).next())
                .filter(|code| !code.is_empty())
                .map(|code| format!("/t/{code}"))
        }
        "115"
            if !url
                .query_pairs()
                .any(|(k, v)| matches!(k.as_ref(), "password" | "pwd") && !v.is_empty()) =>
        {
            fragment_password_115(&url).map(|password| {
                url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("password", &password)
                    .finish()
            })
        }
        _ => None,
    };
    url.set_fragment(fragment.as_deref());
    if matches!(disk_type, "baidu" | "quark" | "uc") {
        normalize_query(&mut url, password);
    }
    url.to_string()
}

fn normalize_query(url: &mut Url, password: &str) {
    if url.query().is_none() && password.is_empty() {
        return;
    }
    let mut pairs = url.query_pairs().collect::<Vec<_>>();
    if !password.is_empty()
        && pairs
            .iter()
            .find(|(k, _)| k == "pwd")
            .is_none_or(|(_, v)| v.is_empty())
    {
        pairs.retain(|(k, _)| k != "pwd");
        pairs.push(("pwd".into(), password.into()));
    }
    // Go's url.Values.Encode sorts keys but preserves the order of repeated values.
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    url.set_query((!query.is_empty()).then_some(&query));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_password_and_query_order_like_go() {
        for disk_type in ["quark", "uc", "baidu"] {
            let mut item = CheckItem {
                disk_type: disk_type.into(),
                url: "https://EXAMPLE.com/s/ab?z=1&pwd=&a=3&a=2#discard".into(),
                password: "2+68".into(),
                ..Default::default()
            };
            assert_eq!(
                normalize(&item),
                "https://example.com/s/ab?a=3&a=2&pwd=2%2B68&z=1"
            );
            item.url = "https://example.com/s/ab?pwd=original".into();
            assert_eq!(normalize(&item), item.url);
        }
    }

    #[test]
    fn preserves_only_relevant_tianyi_and_115_fragment_fields() {
        let mut item = CheckItem {
            disk_type: "tianyi".into(),
            url: "https://cloud.189.cn/#/t/AbCd?from=web".into(),
            password: "fallback".into(),
            ..Default::default()
        };
        let first = normalize(&item);
        assert_eq!(first, "https://cloud.189.cn/#/t/AbCd");
        assert_eq!(
            tianyi_share_info(&first, &item.password),
            Some(("AbCd".into(), "fallback".into()))
        );
        item.url = "https://cloud.189.cn/#/t/Other".into();
        assert_ne!(normalize(&item), first);
        item.url = "https://cloud.189.cn/t/Path#/t/Other".into();
        assert_eq!(normalize(&item), "https://cloud.189.cn/t/Path");

        item.disk_type = "115".into();
        item.url = "https://115cdn.com/s/AbCd#/share?password=1%2B57&from=web".into();
        let first = normalize(&item);
        assert_eq!(first, "https://115cdn.com/s/AbCd#password=1%2B57");
        assert_eq!(
            share_115(&first, &item.password),
            Some(("AbCd".into(), "1+57".into()))
        );
        item.url = "https://115cdn.com/s/AbCd#password=2468".into();
        assert_ne!(normalize(&item), first);
        item.url = "https://115cdn.com/s/AbCd?password=2468#password=1234".into();
        assert_eq!(normalize(&item), "https://115cdn.com/s/AbCd?password=2468");
        item.url = "https://115cdn.com/s/AbCd#password=".into();
        assert_eq!(
            share_115(&normalize(&item), &item.password),
            Some(("AbCd".into(), "fallback".into()))
        );
    }

    fn request(proxy: &str) -> CheckRequest {
        CheckRequest {
            items: vec![CheckItem {
                disk_type: "unknown".into(),
                url: "https://example.com/share".into(),
                password: String::new(),
                ..Default::default()
            }],
            proxy: proxy.into(),
            proxy_url: String::new(),
            view_token: String::new(),
        }
    }

    #[tokio::test]
    async fn unsupported_links_do_not_wait_for_network_capacity()
    -> Result<(), Box<dyn std::error::Error>> {
        let budget = Budget::from_env(1, false);
        let limits = Arc::new(Limits::new(1, &budget));
        let service = CheckService::with_limits(limits.clone(), &budget, ProxyConfig::from_env());
        let _busy = limits.check_permit().await?;
        let result = tokio::time::timeout(Duration::from_secs(1), service.check_links(request("")))
            .await??;
        assert_eq!(result.results[0].state, "unsupported");
        Ok(())
    }

    #[tokio::test]
    async fn caches_stable_results_and_scopes_them_to_proxy() -> Result<(), CheckRequestError> {
        let service = CheckService::default();
        let first = service.check_links(request("")).await?;
        let repeated = service.check_links(request("")).await?;
        let through_proxy = service.check_links(request("http://8.8.8.8:8080")).await?;

        assert!(!first.results[0].cache_hit);
        assert!(repeated.results[0].cache_hit);
        assert!(!through_proxy.results[0].cache_hit);
        assert_eq!(first.results[0].checked_at, repeated.results[0].checked_at);
        Ok(())
    }

    #[tokio::test]
    async fn separates_cache_key_fields_even_with_embedded_delimiters()
    -> Result<(), CheckRequestError> {
        let service = CheckService::default();
        for (disk, path, password) in [
            ("unknown", "share|a", "b"),
            ("unknown", "share", "a|b"),
            ("unknown", "share", "b"),
            ("another", "share", "b"),
        ] {
            let mut input = request("");
            input.items[0] = CheckItem {
                disk_type: disk.into(),
                url: format!("https://example.com/{path}"),
                password: password.into(),
                ..Default::default()
            };
            let response = service.check_links(input).await?;
            let result = &response.results[0];
            assert!(!result.cache_hit);
            assert_eq!(result.expires_at - result.checked_at, 24 * 3_600_000);
        }
        Ok(())
    }

    #[tokio::test]
    async fn does_not_cache_uncertain_results() -> Result<(), CheckRequestError> {
        let service = CheckService::default();
        let first = service.check_links(uncertain_request()).await?;
        let second = service.check_links(uncertain_request()).await?;

        assert!(!first.results[0].cache_hit);
        assert!(!second.results[0].cache_hit);
        assert_eq!(
            first.results[0].expires_at - first.results[0].checked_at,
            30 * 60 * 1000
        );
        Ok(())
    }

    fn uncertain_request() -> CheckRequest {
        CheckRequest {
            items: vec![CheckItem {
                disk_type: "quark".into(),
                url: "not-a-valid-url".into(),
                password: String::new(),
                ..Default::default()
            }],
            proxy: String::new(),
            proxy_url: String::new(),
            view_token: String::new(),
        }
    }

    #[tokio::test]
    async fn preserves_order_normalizes_password_and_validates_proxy_precedence()
    -> Result<(), CheckRequestError> {
        let result = check_links(CheckRequest {
            items: vec![
                CheckItem {
                    disk_type: "quark".into(),
                    url: "https://pan.quark.cn/#fragment".into(),
                    password: "1234".into(),
                    ..Default::default()
                },
                CheckItem {
                    disk_type: "unknown".into(),
                    url: "https://example.com/share".into(),
                    password: String::new(),
                    ..Default::default()
                },
            ],
            proxy_url: "http://8.8.8.8:8080".into(),
            proxy: "invalid".into(),
            view_token: String::new(),
        })
        .await?;
        assert_eq!(result.results[0].state, "uncertain");
        assert_eq!(result.results[1].state, "unsupported");
        assert!(result.results[0].normalized_url.contains("pwd=1234"));
        assert!(!result.results[0].normalized_url.contains("fragment"));
        assert_eq!(result.results[1].url, "https://example.com/share");
        Ok(())
    }

    #[tokio::test]
    async fn bounds_items_and_rejects_invalid_proxy() {
        let empty = CheckRequest {
            items: Vec::new(),
            proxy: String::new(),
            proxy_url: String::new(),
            view_token: String::new(),
        };
        assert!(matches!(
            check_links(empty).await,
            Err(CheckRequestError::ItemCount)
        ));
        let invalid_proxy = CheckRequest {
            items: vec![CheckItem {
                disk_type: "unknown".into(),
                url: "https://example.com/share".into(),
                password: String::new(),
                ..Default::default()
            }],
            proxy: String::new(),
            proxy_url: "ftp://localhost".into(),
            view_token: String::new(),
        };
        assert!(matches!(
            check_links(invalid_proxy).await,
            Err(CheckRequestError::Proxy)
        ));
        let missing_url = CheckRequest {
            items: vec![CheckItem {
                disk_type: "quark".into(),
                url: String::new(),
                password: String::new(),
                ..Default::default()
            }],
            proxy: String::new(),
            proxy_url: String::new(),
            view_token: String::new(),
        };
        assert!(matches!(
            check_links(missing_url).await,
            Err(CheckRequestError::MissingItemField)
        ));
    }
}
