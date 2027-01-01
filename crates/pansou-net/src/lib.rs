mod check;
mod proxy;
pub mod scrape;
mod session;
use bytes::BytesMut;
pub use check::{CheckClient, CheckResponse};
use futures_util::StreamExt;
use pansou_core::Budget;
use reqwest::{Client, NoProxy, Proxy, header};
pub use session::{LoginSession, SessionCookies, SessionHeader, SessionPost};
use std::{collections::HashMap, env, sync::Arc, time::Duration};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    time::{Instant, sleep_until},
};
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", http_failure(.0))]
    Http(#[from] reqwest::Error),
    #[error("request timed out")]
    Timeout,
    #[error("upstream rate limited")]
    RateLimited,
    #[error("response body exceeds limit")]
    TooLarge,
    #[error("unsupported response encoding")]
    Encoding,
    #[error("invalid upstream address")]
    Address,
    #[error("upstream session expired")]
    SessionExpired,
    #[error("client shut down")]
    Closed(#[from] tokio::sync::AcquireError),
}

fn http_failure(error: &reqwest::Error) -> std::borrow::Cow<'static, str> {
    // Liveness exposes this message through /api/health. Report the stage
    // and status without formatting the URL or the underlying error chain.
    if let Some(status) = error.status() {
        format!("upstream returned HTTP {}", status.as_u16()).into()
    } else if error.is_timeout() {
        "upstream HTTP request timed out".into()
    } else if error.is_dns() {
        "upstream DNS lookup failed".into()
    } else if error.is_connect() {
        "upstream connection failed".into()
    } else {
        "upstream HTTP request failed".into()
    }
}

struct Host {
    active: Arc<Semaphore>,
    next: Mutex<Instant>,
    // Independent of next: a queued request can hold next while waiting for
    // the permit owned by the request that just received a 429.
    retry_at: std::sync::Mutex<Option<Instant>>,
}

fn retry_delay(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value.parse().ok().map(Duration::from_secs);
    }
    httpdate::parse_http_date(value)
        .ok()?
        .duration_since(now)
        .ok()
}

impl Host {
    fn limited(&self) -> bool {
        self.retry_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|until| until > Instant::now())
    }

    fn observe_limit(&self, headers: &header::HeaderMap) {
        let Some(until) = headers
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| retry_delay(value, SystemTime::now()))
            .and_then(|delay| Instant::now().checked_add(delay))
        else {
            return;
        };
        let mut retry_at = self
            .retry_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *retry_at = (*retry_at).max(Some(until));
    }
}

const HOST_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    Response(u16),
    Timeout,
    TransportError,
    Deferred,
}

/// One observation per batch. A response from any channel proves connectivity.
#[derive(Default)]
pub struct BatchReachability(std::sync::Mutex<Option<(Instant, Probe)>>);

impl BatchReachability {
    fn observe(&self, outcome: Probe) {
        let mut last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_none() || matches!(outcome, Probe::Response(_)) {
            *last = Some((Instant::now(), outcome));
        }
    }

    pub fn observation(&self) -> Option<(Instant, Probe)> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Body {
    pub status: u16,
    pub bytes: BytesMut,
    _memory: OwnedSemaphorePermit,
    _parser: OwnedSemaphorePermit,
    _check_slot: Option<OwnedSemaphorePermit>,
}

enum ResponseBody {
    Complete(Body),
    Redirect(Url),
}

pub struct Limits {
    global: Semaphore,
    hosts: Mutex<HashMap<String, Arc<Host>>>,
    per_host: usize,
    started: AtomicU64,
    memory: Arc<Semaphore>,
    parser: Arc<Semaphore>,
    response_bytes: usize,
    parser_bytes: usize,
    check_slots: Option<Arc<Semaphore>>,
}

impl Limits {
    pub fn new(outbound: usize, budget: &Budget) -> Self {
        // Checks borrow at most half of each shared budget. Very small plans
        // retain the shared path so a single check can still run.
        let checks = (outbound / 2)
            .min(budget.response_bytes.min(budget.parser_bytes) / (2 * Budget::CHECK_BYTES));
        Self {
            global: Semaphore::new(outbound.max(1)),
            hosts: Mutex::default(),
            per_host: outbound.div_ceil(2).clamp(1, 12),
            started: AtomicU64::new(0),
            memory: Arc::new(Semaphore::new(budget.response_bytes)),
            parser: Arc::new(Semaphore::new(budget.parser_bytes)),
            response_bytes: budget.response_bytes,
            parser_bytes: budget.parser_bytes,
            check_slots: (checks > 0).then(|| Arc::new(Semaphore::new(checks))),
        }
    }
    pub fn reserved_bytes(&self) -> (usize, usize) {
        (
            self.response_bytes - self.memory.available_permits(),
            self.parser_bytes - self.parser.available_permits(),
        )
    }
    pub fn available_attempts(&self) -> usize {
        self.global.available_permits()
    }
    pub fn per_host(&self) -> usize {
        self.per_host
    }
    // Acquire in the same order for search and checks. Bodies retain reservations through parsing.
    async fn reserve(
        &self,
        bytes: usize,
        parser: usize,
    ) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), Error> {
        if bytes > self.response_bytes || parser > self.parser_bytes {
            return Err(Error::TooLarge);
        }
        let memory = self.memory.clone().acquire_many_owned(bytes as u32).await?;
        let parser = self
            .parser
            .clone()
            .acquire_many_owned(parser as u32)
            .await?;
        Ok((memory, parser))
    }
    pub fn started_attempts(&self) -> u64 {
        self.started.load(Ordering::Relaxed)
    }
    async fn attempt(&self, host: &Host, limit: usize) -> Result<Attempt<'_>, Error> {
        if limit > self.response_bytes {
            return Err(Error::TooLarge);
        }
        if host.limited() {
            return Err(Error::RateLimited);
        }
        let slot = host.active.clone().acquire_owned().await?;
        let mut next = host.next.lock().await;
        if *next > Instant::now() {
            sleep_until(*next).await;
        }
        let attempt = self.global.acquire().await?;
        // A concurrent response may have extended the cooldown while we queued.
        if host.limited() {
            return Err(Error::RateLimited);
        }
        *next = Instant::now() + HOST_INTERVAL;
        self.started.fetch_add(1, Ordering::Relaxed);
        Ok(Attempt {
            limits: self,
            limit,
            _slot: slot,
            _attempt: attempt,
        })
    }
    pub async fn check_permit(&self) -> Result<CheckPermit<'_>, Error> {
        let attempt = self.global.acquire().await?;
        let reservations = self
            .reserve(Budget::CHECK_BYTES, Budget::CHECK_BYTES)
            .await?;
        Ok(CheckPermit {
            _reservations: reservations,
            _attempt: attempt,
        })
    }
}

pub struct CheckPermit<'a> {
    _reservations: (OwnedSemaphorePermit, OwnedSemaphorePermit),
    _attempt: tokio::sync::SemaphorePermit<'a>,
}

#[derive(Clone, Copy)]
pub struct JsonHeaders<'a> {
    pub referer: &'a str,
    pub user_agent: &'a str,
    pub language: &'a str,
    pub send_origin: bool,
    pub no_cache: bool,
}

pub struct Http {
    client: Client,
    direct_client: Option<Client>,
    proxy_dns_client: Option<Client>,
    probe_client: Client,
    limits: Arc<Limits>,
    proxy: ProxyConfig,
    proxy_scope: [u8; 32],
}

fn first(names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|key| env::var(key).ok())
        .map(|s| s.trim().to_owned())
        .find(|s| !s.is_empty())
}

#[derive(Clone, Default)]
pub struct ProxyConfig {
    address: Option<String>,
    bypass: String,
}

impl ProxyConfig {
    pub fn new(address: String, bypass: String) -> Self {
        Self {
            address: Some(address),
            bypass,
        }
    }

    pub fn from_env() -> Self {
        Self {
            address: first(&[
                "PROXY",
                "HTTPS_PROXY",
                "https_proxy",
                "HTTP_PROXY",
                "http_proxy",
                "ALL_PROXY",
                "all_proxy",
            ]),
            bypass: first(&["NO_PROXY", "no_proxy"]).unwrap_or_default(),
        }
    }

    fn address<'a>(&'a self, override_address: &'a str) -> Option<&'a str> {
        if override_address.is_empty() {
            self.address.as_deref()
        } else {
            Some(override_address)
        }
    }

    fn apply(
        &self,
        builder: reqwest::ClientBuilder,
        override_address: &str,
    ) -> Result<reqwest::ClientBuilder, reqwest::Error> {
        let builder = builder.no_proxy();
        match self.address(override_address) {
            Some(address) => Ok(
                builder.proxy(Proxy::all(address)?.no_proxy(NoProxy::from_string(&self.bypass)))
            ),
            None => Ok(builder),
        }
    }

    pub fn scope(&self, override_address: &str) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};

        self.address(override_address).map(|address| {
            Sha256::new()
                .chain_update(address.as_bytes())
                .chain_update([0])
                .chain_update(self.bypass.as_bytes())
                .finalize()
                .into()
        })
    }

    pub fn has_bypass(&self) -> bool {
        !self.bypass.is_empty()
    }
}

impl Http {
    pub fn new(limit: usize) -> Result<Self, Error> {
        Self::with_budget(limit, &Budget::from_env(1, true))
    }
    pub fn limits(&self) -> &Arc<Limits> {
        &self.limits
    }
    pub fn proxy_scope(&self) -> [u8; 32] {
        self.proxy_scope
    }
    pub fn proxy_config(&self) -> &ProxyConfig {
        &self.proxy
    }
    pub fn with_budget(limit: usize, budget: &Budget) -> Result<Self, Error> {
        Self::with_proxy(limit, budget, ProxyConfig::from_env())
    }
    pub fn with_proxy(limit: usize, budget: &Budget, proxy: ProxyConfig) -> Result<Self, Error> {
        let builder = || {
            Client::builder()
                .retry(reqwest::retry::never())
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .user_agent("Mozilla/5.0 (compatible; PanSou/0.1)")
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(12))
        };
        let pooled = || {
            builder()
                .pool_idle_timeout(Duration::from_secs(budget.idle_timeout_seconds))
                .pool_max_idle_per_host(budget.idle_per_host)
        };
        let proxy_dns_address = proxy
            .address("")
            .and_then(|address| address.strip_prefix("socks5://"))
            .map(|address| format!("socks5h://{address}"));
        let proxy_dns_client = proxy_dns_address
            .as_deref()
            .map(|address| proxy.apply(pooled(), address)?.build())
            .transpose()?;
        let direct_client = proxy
            .address("")
            .map(|_| pooled().no_proxy().build())
            .transpose()?;
        let proxy_scope = proxy.scope("").unwrap_or_default();
        Ok(Self {
            client: proxy.apply(pooled(), "")?.build()?,
            direct_client,
            proxy_dns_client,
            // A probe measures a fresh connection, even after a long idle period.
            probe_client: proxy
                .apply(
                    builder().pool_max_idle_per_host(0),
                    proxy_dns_address.as_deref().unwrap_or_default(),
                )?
                .build()?,
            limits: Arc::new(Limits::new(limit, budget)),
            proxy,
            proxy_scope,
        })
    }
}

impl Limits {
    async fn host(&self, url: &Url) -> Result<Arc<Host>, Error> {
        let name = url.host_str().ok_or(Error::Address)?;
        let mut hosts = self.hosts.lock().await;
        if let Some(host) = hosts.get(name) {
            return Ok(host.clone());
        }
        // Check URLs can introduce new hosts. Never evict a live request,
        // a queued waiter or a host still in its spacing/cooldown window.
        const MAX_HOSTS: usize = 1024;
        if hosts.len() >= MAX_HOSTS {
            let now = Instant::now();
            hosts.retain(|_, host| {
                Arc::strong_count(host) > 1
                    || host.active.available_permits() < self.per_host
                    || host.limited()
                    || host.next.try_lock().is_ok_and(|next| *next > now)
            });
            if hosts.len() >= MAX_HOSTS {
                return Err(Error::RateLimited);
            }
        }
        let host = Arc::new(Host {
            active: Arc::new(Semaphore::new(self.per_host)),
            next: Mutex::new(Instant::now()),
            retry_at: std::sync::Mutex::default(),
        });
        hosts.insert(name.to_owned(), host.clone());
        Ok(host)
    }
}

impl Http {
    // Local saturation defers the background probe without reporting a transport failure.
    pub async fn probe_head(&self, url: &Url, budget: Duration) -> Probe {
        let deadline = Instant::now() + budget;
        let Ok(Ok(host)) = tokio::time::timeout_at(deadline, self.limits.host(url)).await else {
            return Probe::Deferred;
        };
        let Ok(_slot) = host.active.try_acquire() else {
            return Probe::Deferred;
        };
        let Ok(mut next) = host.next.try_lock() else {
            return Probe::Deferred;
        };
        let now = Instant::now();
        if now < *next || now >= deadline || host.limited() {
            return Probe::Deferred;
        }
        let Ok(_attempt) = self.limits.global.try_acquire() else {
            return Probe::Deferred;
        };
        *next = now + HOST_INTERVAL;
        drop(next);
        self.limits.started.fetch_add(1, Ordering::Relaxed);
        let request = self.probe_client.head(url.clone()).header(
            header::USER_AGENT,
            "Mozilla/5.0 (compatible; PanSou-TGProbe)",
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "HEAD probe holds host and outbound permits"
        )]
        let response = tokio::time::timeout_at(deadline, request.send()).await;
        match response {
            Ok(Ok(response)) => {
                if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    host.observe_limit(response.headers());
                }
                Probe::Response(response.status().as_u16())
            }
            Err(_) => Probe::Timeout,
            Ok(Err(error)) if error.is_timeout() => Probe::Timeout,
            Ok(Err(error)) if error.is_request() || error.is_connect() => Probe::TransportError,
            Ok(Err(_)) => Probe::Deferred,
        }
    }

    pub async fn get_with_proxy_dns(
        &self,
        url: Url,
        max_bytes: usize,
        batch: &BatchReachability,
    ) -> Result<Body, Error> {
        let client = self.proxy_dns_client.as_ref().unwrap_or(&self.client);
        let request = client.get(url.clone());
        match self
            .send_observed(&url, request, max_bytes, None, Some(batch))
            .await?
        {
            ResponseBody::Complete(body) => Ok(body),
            ResponseBody::Redirect(_) => Err(Error::Address),
        }
    }

    // Reserve bytes before sending. Only identity bodies are accepted so the wire and decoded limits agree.
    pub async fn get(
        &self,
        url: Url,
        referer: Option<&str>,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        let mut request = self.client.get(url.clone());
        if let Some(referer) = referer {
            request = request
                .header(header::REFERER, referer)
                .header(header::ACCEPT, "application/json, text/plain, */*")
                .header(header::ORIGIN, url.origin().ascii_serialization());
        }
        self.send(&url, request, max_bytes).await
    }

    // The proxy-side DNS client retains the deployment's NO_PROXY exclusions.
    fn proxy_dns(&self) -> &Client {
        self.proxy_dns_client.as_ref().unwrap_or(&self.client)
    }

    /// Fetch a public JSON endpoint using proxy-side DNS when SOCKS5 is configured.
    pub async fn get_json_with_proxy_dns(
        &self,
        url: Url,
        headers: JsonHeaders<'_>,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        let request = Self::feed_headers(
            self.proxy_dns().get(url.clone()),
            headers,
            "application/json, text/plain, */*",
        )?;
        self.send(&url, request, max_bytes).await
    }

    pub async fn request_json(
        &self,
        url: Url,
        headers: JsonHeaders<'_>,
        post_body: Option<Vec<u8>>,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        self.request_feed(
            url,
            headers,
            post_body,
            "application/json, text/plain, */*",
            max_bytes,
        )
        .await
    }

    pub async fn request_feed(
        &self,
        url: Url,
        headers: JsonHeaders<'_>,
        post_body: Option<Vec<u8>>,
        accept: &str,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        let mut request = match post_body {
            Some(bytes) => self
                .client
                .post(url.clone())
                .header(header::CONTENT_TYPE, "application/json")
                .body(bytes),
            None => self.client.get(url.clone()),
        };
        request = Self::feed_headers(request, headers, accept)?;
        self.send(&url, request, max_bytes).await
    }

    /// GET a public TanStack Start server function using the framework request headers.
    pub async fn get_server_fn(
        &self,
        url: Url,
        headers: JsonHeaders<'_>,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        if url.origin()
            != Url::parse(headers.referer)
                .map_err(|_| Error::Address)?
                .origin()
        {
            return Err(Error::Address);
        }
        let request = self
            .proxy_dns()
            .get(url.clone())
            .header("x-tsr-serverFn", "true")
            .header("Sec-Fetch-Site", "same-origin");
        let request = Self::feed_headers(
            request,
            headers,
            "application/x-tss-framed, application/x-ndjson, application/json",
        )?;
        self.send(&url, request, max_bytes).await
    }

    pub async fn post_form(
        &self,
        url: Url,
        headers: JsonHeaders<'_>,
        form: &str,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        let request = self
            .client
            .post(url.clone())
            .header(
                header::CONTENT_TYPE,
                "application/x-www-form-urlencoded;charset=UTF-8",
            )
            .body(form.to_owned());
        let request = Self::feed_headers(request, headers, "application/json, text/plain, */*")?;
        self.send(&url, request, max_bytes).await
    }

    /// An empty POST with all form values in the URL and no JSON body.
    pub async fn post_query(
        &self,
        url: Url,
        headers: JsonHeaders<'_>,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        let request = self
            .client
            .post(url.clone())
            .header("X-Requested-With", "XMLHttpRequest");
        let request = Self::feed_headers(request, headers, "application/json, text/plain, */*")?;
        self.send(&url, request, max_bytes).await
    }

    fn feed_headers(
        request: reqwest::RequestBuilder,
        headers: JsonHeaders<'_>,
        accept: &str,
    ) -> Result<reqwest::RequestBuilder, Error> {
        let mut request = request
            .header(header::REFERER, headers.referer)
            .header(header::ACCEPT, accept)
            .header(header::USER_AGENT, headers.user_agent)
            .header(header::ACCEPT_LANGUAGE, headers.language);
        if headers.no_cache {
            request = request.header(header::CACHE_CONTROL, "no-cache");
        }
        if headers.send_origin {
            request = request.header(
                header::ORIGIN,
                Url::parse(headers.referer)
                    .map_err(|_| Error::Address)?
                    .origin()
                    .ascii_serialization(),
            );
        }
        Ok(request)
    }

    async fn send(
        &self,
        url: &Url,
        request: reqwest::RequestBuilder,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        match self.send_once(url, request, max_bytes, None).await? {
            ResponseBody::Complete(body) => Ok(body),
            ResponseBody::Redirect(_) => Err(Error::Address),
        }
    }

    /// Read a same-site jump endpoint without connecting to the indicated destination.
    pub async fn redirect_target(
        &self,
        url: Url,
        referer: &Url,
        user_agent: &str,
    ) -> Result<Url, Error> {
        if url.origin() != referer.origin()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(Error::Address);
        }
        let request = Self::html_headers(self.proxy_dns().get(url.clone()), referer, user_agent);
        match self.send_once(&url, request, 512 << 10, None).await? {
            ResponseBody::Redirect(location) => Ok(location),
            ResponseBody::Complete(_) => Err(Error::Address),
        }
    }

    pub async fn request_html(
        &self,
        url: Url,
        referer: &Url,
        user_agent: &str,
        cache_control: Option<&str>,
        form: Option<&str>,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        self.html_request(
            &self.client,
            url,
            referer,
            user_agent,
            cache_control,
            form,
            max_bytes,
        )
        .await
    }

    pub fn has_proxy(&self) -> bool {
        self.direct_client.is_some()
    }

    /// For fixed upstreams that require a specific route or proxy-side DNS.
    pub async fn get_routed_html(
        &self,
        url: Url,
        referer: &Url,
        user_agent: &str,
        max_bytes: usize,
        via_proxy: bool,
        cache_control: Option<&str>,
    ) -> Result<Body, Error> {
        let client = if via_proxy {
            self.proxy_dns()
        } else {
            self.direct_client.as_ref().unwrap_or(&self.client)
        };
        self.html_request(
            client,
            url,
            referer,
            user_agent,
            cache_control,
            None,
            max_bytes,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn html_request(
        &self,
        client: &Client,
        mut url: Url,
        referer: &Url,
        user_agent: &str,
        cache_control: Option<&str>,
        mut form: Option<&str>,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        for _ in 0..=3 {
            if url.origin() != referer.origin()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(Error::Address);
            }
            let request = match form.take() {
                Some(data) => client
                    .post(url.clone())
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(data.to_owned()),
                None => client.get(url.clone()),
            };
            let request = Self::html_headers(request, referer, user_agent);
            let request = match cache_control {
                Some(value) => request.header(header::CACHE_CONTROL, value),
                None => request,
            };
            // A form POST can redirect to a GET results page. Each hop releases its own permits.
            match self.send_once(&url, request, max_bytes, None).await? {
                ResponseBody::Complete(body) => return Ok(body),
                ResponseBody::Redirect(location) => url = location,
            }
        }
        Err(Error::Address)
    }

    fn html_headers(
        request: reqwest::RequestBuilder,
        referer: &Url,
        user_agent: &str,
    ) -> reqwest::RequestBuilder {
        request
            .header(header::REFERER, referer.as_str())
            .header(header::USER_AGENT, user_agent)
            .header(
                header::ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,*/*;q=0.8",
            )
            .header(header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.8")
    }

    async fn send_once(
        &self,
        url: &Url,
        request: reqwest::RequestBuilder,
        max_bytes: usize,
        session: Option<&LoginSession>,
    ) -> Result<ResponseBody, Error> {
        self.send_observed(url, request, max_bytes, session, None)
            .await
    }

    async fn send_observed(
        &self,
        url: &Url,
        request: reqwest::RequestBuilder,
        max_bytes: usize,
        session: Option<&LoginSession>,
        batch: Option<&BatchReachability>,
    ) -> Result<ResponseBody, Error> {
        let host = self.limits.host(url).await?;
        let limit = max_bytes.min(16 << 20).min(self.limits.response_bytes);
        let attempt = self.limits.attempt(&host, limit).await?;
        let request = request.header(header::ACCEPT_ENCODING, "identity");
        // The batch deadline can drop send() before it returns an error.
        if let Some(batch) = batch {
            batch.observe(Probe::TransportError);
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "attempt holds network permits and reserves bytes before streaming"
        )]
        let response = request.send().await?;
        if let Some(batch) = batch {
            batch.observe(Probe::Response(response.status().as_u16()));
        }
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            host.observe_limit(response.headers());
            return Err(Error::RateLimited);
        }
        let response = response.error_for_status()?;
        if let Some(session) = session {
            self::session::collect_cookies(session, url, response.headers())?;
        }
        if matches!(response.status().as_u16(), 301..=303 | 307 | 308) {
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|path| url.join(path).ok())
                .ok_or(Error::Address)?;
            return Ok(ResponseBody::Redirect(location));
        }
        if !response.status().is_success()
            || response
                .headers()
                .get(header::CONTENT_ENCODING)
                .is_some_and(|v| v != "identity")
        {
            return Err(Error::Encoding);
        }
        attempt.read(response).await.map(ResponseBody::Complete)
    }
}

struct Attempt<'a> {
    limits: &'a Limits,
    limit: usize,
    _slot: OwnedSemaphorePermit,
    _attempt: tokio::sync::SemaphorePermit<'a>,
}

impl Attempt<'_> {
    // Check actual chunks even for decoded responses without a declared length.
    // Only the byte reservations survive into the parsing phase.
    async fn read(self, response: reqwest::Response) -> Result<Body, Error> {
        let limit = self.limit;
        let length = response.content_length().unwrap_or_default();
        if length > limit as u64 {
            return Err(Error::TooLarge);
        }
        // Slow connects and redirects must not occupy the whole parser budget.
        // Reserve the full limit before polling the first body chunk.
        let (memory, parser) = self
            .limits
            .reserve(limit, limit.min(self.limits.parser_bytes))
            .await?;
        let status = response.status().as_u16();
        #[expect(
            clippy::disallowed_methods,
            reason = "every chunk is checked against the reserved byte limit"
        )]
        let mut stream = response.bytes_stream();
        let mut bytes = BytesMut::with_capacity((length as usize).min(64 << 10));
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if chunk.len() > limit - bytes.len() {
                return Err(Error::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Body {
            status,
            bytes,
            _memory: memory,
            _parser: parser,
            _check_slot: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let delay = Duration::from_secs(25);
        assert_eq!(retry_delay(" 25 ", now), Some(delay));
        assert_eq!(
            retry_delay(&httpdate::fmt_http_date(now + delay), now),
            Some(delay)
        );
        assert_eq!(
            retry_delay(&httpdate::fmt_http_date(now - delay), now),
            None
        );
        for value in ["-3", "+5", "", "1.1", "18446744073709551616"] {
            assert_eq!(retry_delay(value, now), None);
        }
    }

    #[tokio::test]
    async fn queued_attempt_rechecks_host_limit_and_releases_permits()
    -> Result<(), Box<dyn std::error::Error>> {
        let http = Http::new(1)?;
        let url = Url::parse("http://127.0.0.1:1/first")?;
        let host = http.limits.host(&url).await?;
        let permit = http.limits.global.acquire().await?;
        let mut queued = Box::pin(http.get(url.clone(), None, 64));
        assert!(futures_util::poll!(&mut queued).is_pending());
        assert_eq!(http.limits.reserved_bytes(), (0, 0));
        let mut headers = header::HeaderMap::new();
        for seconds in ["60", "0"] {
            headers.insert(
                header::RETRY_AFTER,
                header::HeaderValue::from_static(seconds),
            );
            host.observe_limit(&headers);
        }
        drop(permit);
        assert!(matches!(queued.await, Err(Error::RateLimited)));
        assert_eq!(http.limits.reserved_bytes(), (0, 0));
        assert_eq!(http.limits.available_attempts(), 1);
        assert_eq!(host.active.available_permits(), 1);
        assert_eq!(
            http.probe_head(&url, Duration::from_secs(1)).await,
            Probe::Deferred
        );
        assert!(
            !http
                .limits
                .host(&Url::parse("http://localhost/")?)
                .await?
                .limited()
        );
        *host
            .retry_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
        assert!(!host.limited());
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_waiters_returns_partial_reservations() -> Result<(), Error> {
        let mut budget = Budget::from_env(1, false);
        let unit = Budget::CHECK_BYTES;
        budget.response_bytes = 2 * unit;
        budget.parser_bytes = unit;
        let limits = Limits::new(2, &budget);
        assert!(matches!(
            limits.reserve(2 * unit + 1, 1).await,
            Err(Error::TooLarge)
        ));
        let active = limits.check_permit().await?;
        assert_eq!(limits.available_attempts(), 1);
        {
            let mut waiting = Box::pin(limits.check_permit());
            assert!(futures_util::poll!(&mut waiting).is_pending());
            assert_eq!(limits.reserved_bytes(), (2 * unit, unit));
        }
        assert_eq!(limits.reserved_bytes(), (unit, unit));
        drop(active);
        let attempt = limits.global.acquire_many(2).await?;
        {
            let mut waiting = Box::pin(limits.check_permit());
            assert!(futures_util::poll!(&mut waiting).is_pending());
            assert_eq!(limits.reserved_bytes(), (0, 0));
        }
        assert_eq!(limits.reserved_bytes(), (0, 0));
        drop(attempt);
        assert_eq!(limits.available_attempts(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn head_uses_shared_limits_and_accepts_http_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let http = Http::with_proxy(1, &Budget::from_env(1, true), ProxyConfig::default())?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = Url::parse(&format!("http://{}/s/first", listener.local_addr()?))?;
        let budget = Duration::from_secs(3);
        let global = http.limits.global.acquire().await?;
        assert_eq!(http.probe_head(&url, budget).await, Probe::Deferred);
        drop(global);
        let host = http.limits.host(&url).await?;
        let slot = host.active.acquire().await?;
        assert_eq!(http.probe_head(&url, budget).await, Probe::Deferred);
        drop(slot);
        let memory = http
            .limits
            .memory
            .acquire_many(http.limits.response_bytes as u32)
            .await?;
        let serve = || async {
            let (stream, _) = listener.accept().await?;
            let mut buf = [0; 2048];
            let mut used = 0;
            while !buf[..used].ends_with(b"\r\n\r\n") {
                stream.readable().await?;
                match stream.try_read(&mut buf[used..]) {
                    Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) => used += n,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(e) => return Err(e),
                }
            }
            assert!(buf.starts_with(b"HEAD /s/first HTTP/1.1\r\n"));
            stream.writable().await?;
            let reply = b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 9999999\r\nConnection: keep-alive\r\n\r\n";
            assert_eq!(stream.try_write(reply)?, reply.len());
            Ok::<_, std::io::Error>(stream)
        };
        // Leave both sockets open but answer only the first HEAD on each one.
        let mut sockets = Vec::new();
        for _ in 0..2 {
            let (status, served) = tokio::time::timeout(budget, async {
                tokio::join!(http.probe_head(&url, budget), serve())
            })
            .await?;
            sockets.push(served?);
            assert_eq!(status, Probe::Response(405));
            sleep_until(Instant::now() + HOST_INTERVAL).await;
        }
        drop(memory);
        assert_eq!(
            http.probe_head(&url, Duration::from_millis(50)).await,
            Probe::Timeout
        );
        assert_eq!(http.limits.global.available_permits(), 1);
        assert_eq!(host.active.available_permits(), 1);
        drop(listener);
        assert_eq!(http.probe_head(&url, budget).await, Probe::TransportError);
        Ok(())
    }
}
