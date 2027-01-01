use super::{
    PluginError, SearchContext, ZERO_TIME,
    html::{CHROME_124, HtmlRequest, document, escaped},
    matches_keywords,
    mirrors::{Attempt, Mirrors},
};
use dom_query::{Document, Selection};
use encoding_rs::UTF_8;
use futures_util::{StreamExt, stream};
use moka::{
    future::Cache,
    ops::compute::{CompResult, Op},
};
use pansou_core::{Link, MediaTagBudget, Record, link_type};
use regex::Regex;
use std::{
    collections::HashSet,
    sync::{Arc, LazyLock, atomic::Ordering},
    time::Duration,
};
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout_at},
};
use url::Url;

pub(crate) static DETAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/(?:index\.php/)?vod/detail/id/([0-9]+)\.html$").unwrap_or_else(|e| panic!("{e}"))
});
static SEARCH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/(?:index\.php/)?vod/search(?:/|\.html$)").unwrap_or_else(|e| panic!("{e}"))
});

pub(crate) struct Site {
    pub base: &'static str,
    pub mirrors: Option<&'static Mirrors<'static>>,
    pub first_page: fn(&str) -> String,
    pub marker: &'static str,
    pub items: &'static str,
    pub entry: fn(&Selection<'_>, &Url) -> Option<Entry>,
    pub detail: fn(&Document, Entry, Option<&mut MediaTagBudget>) -> Result<Record, PluginError>,
    pub max_pages: usize,
    pub max_entries: usize,
    pub max_bytes: usize,
    pub retry_ms: &'static [u64],
    pub concurrency: usize,
    pub follow_referer: bool,
    pub allow_private_details: bool,
}

pub(crate) struct Catalog {
    site: &'static Site,
    pub slots: Semaphore,
    cache: Option<Cache<Url, Arc<Record>>>,
}
pub(crate) struct Entry {
    pub url: Url,
    pub row: Record,
}

pub(crate) fn internal(base: &Url, href: &str, pattern: &Regex) -> Option<Url> {
    let mut url = base.join(href.trim()).ok()?;
    if url.origin() != base.origin()
        || !url.username().is_empty()
        || url.password().is_some()
        || !pattern.is_match(url.path())
    {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

fn alphanumeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric())
}
pub(crate) fn share(raw: &str, nearby: &str, extra_hosts: bool) -> Option<Link> {
    static PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:提取码|访问码|密码|pwd|password)\s*[:：=]\s*([a-z0-9]{4,8})(?:[^a-z0-9]|$)",
        )
        .unwrap_or_else(|e| panic!("{e}"))
    });
    let raw = raw.trim();
    let authority = raw.split_once("://")?.1.split('/').next()?;
    if authority.contains(['@', ':']) {
        return None;
    }
    let mut url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let kind = link_type(&url);
    let query = url.query().unwrap_or_default();
    if query.contains(';')
        || query.split('%').skip(1).any(|s| {
            s.get(..2)
                .is_none_or(|hex| !hex.bytes().all(|b| b.is_ascii_hexdigit()))
        })
    {
        return None;
    }
    if query.bytes().filter(|&c| c == b'&').count() >= 128 {
        return None;
    }
    let mut params: Vec<_> = url.query_pairs().collect();
    let value = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map_or("", |(_, v)| v.as_ref())
    };
    let path = url.path();
    let host = url.host_str()?;
    let host = host.strip_prefix("www.").unwrap_or(host);
    let valid = match kind {
        "mobile" => {
            extra_hosts && matches!(host, "yun.139.com" | "caiyun.feixin.10086.cn") && path != "/"
        }
        "pikpak" if !extra_hosts => false,
        "tianyi" => {
            path.strip_prefix("/t/")
                .is_some_and(|id| alphanumeric(id.strip_suffix('/').unwrap_or(id)))
                || (path == "/web/share" && alphanumeric(value("code")))
        }
        "quark" | "baidu" | "uc" | "aliyun" | "xunlei" | "115" | "123" | "guangya" | "pikpak" => {
            path.strip_prefix("/s/").is_some_and(|id| {
                let id = id.strip_suffix('/').unwrap_or(id);
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
        }
        _ => false,
    };
    if !valid || host == "yun.baidu.com" {
        return None;
    }
    let password = ["pwd", "password"]
        .into_iter()
        .map(value)
        .find(|s| (4..=8).contains(&s.len()) && alphanumeric(s))
        .map(str::to_owned)
        .or_else(|| PASSWORD.captures(nearby).map(|m| m[1].to_owned()))
        .unwrap_or_default();
    params.sort_by(|a, b| a.0.cmp(&b.0));
    let normalized = params
        .iter()
        .map(|(k, v)| {
            Some(format!(
                "{}={}",
                escaped(k, UTF_8, true).ok()?,
                escaped(v, UTF_8, true).ok()?
            ))
        })
        .collect::<Option<Vec<_>>>()?
        .join("&");
    url.set_query((!normalized.is_empty()).then_some(&normalized));
    Some(Link {
        kind: kind.into(),
        url: url.into(),
        password,
        datetime: ZERO_TIME.into(),
        ..Default::default()
    })
}

impl Catalog {
    #[cfg(test)]
    pub(crate) fn site(&self) -> &Site {
        self.site
    }

    async fn fetch(
        &self,
        ctx: &SearchContext,
        url: &Url,
        referer: &Url,
    ) -> Result<pansou_net::Body, PluginError> {
        HtmlRequest {
            base: referer,
            user_agent: CHROME_124,
            cache_control: None,
            max_bytes: self.site.max_bytes,
            retry_ms: self.site.retry_ms,
            seconds: 25,
        }
        .fetch(ctx, url, None)
        .await
    }

    pub fn new(site: &'static Site, bytes: usize) -> Self {
        let bytes = bytes.min(1 << 20);
        let cache = (bytes > 0).then(|| {
            Cache::builder()
                .max_capacity(bytes as u64)
                .time_to_live(Duration::from_secs(1800))
                .weigher(|url: &Url, row: &Arc<Record>| {
                    (row.estimated_bytes() + url.as_str().len()).max(2048) as u32
                })
                .build()
        });
        Self {
            site,
            slots: Semaphore::new(site.concurrency),
            cache,
        }
    }
    async fn resolve(
        &self,
        ctx: &SearchContext,
        entry: Entry,
        referer: &Url,
    ) -> Result<Option<Arc<Record>>, PluginError> {
        let key = entry.url.clone();
        let load = async move {
            let _slot = self
                .slots
                .acquire()
                .await
                .map_err(|_| PluginError::Cancelled)?;
            let body = self.fetch(ctx, &entry.url, referer).await?;
            let row = (self.site.detail)(
                &document(&body.bytes, UTF_8)?,
                entry,
                ctx.tag_budget().as_deref_mut(),
            )?;
            Ok::<_, PluginError>((!row.links.is_empty()).then(|| Arc::new(row)))
        };
        let Some(cache) = &self.cache else {
            return load.await;
        };
        let refresh = ctx
            .ext
            .get("refresh")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Serialize refreshes and cold loads for the same detail URL.
        let result = cache
            .entry(key)
            .and_try_compute_with(|old| async move {
                if !refresh && old.is_some() {
                    return Ok::<_, PluginError>(Op::Nop);
                }
                Ok(load.await?.map_or(Op::Remove, Op::Put))
            })
            .await?;
        match result {
            CompResult::Removed(_) => Ok(None),
            _ => Ok(result.into_entry().map(|v| v.into_value())),
        }
    }

    async fn listing(
        &self,
        ctx: &SearchContext,
        keyword: &str,
        base: &Url,
    ) -> Result<(Vec<Entry>, Url, Option<PluginError>), PluginError> {
        let site = self.site;
        let first = base.join(&(site.first_page)(&escaped(keyword, UTF_8, true)?))?;
        let mut referer = base.clone();
        let mut next = first.clone();
        let mut pages = HashSet::new();
        let mut ids = HashSet::new();
        let mut entries = Vec::new();
        let mut remaining = ctx.remaining_bytes.load(Ordering::Relaxed);
        let mut failure = None;
        for _ in 0..site.max_pages {
            if !pages.insert(next.clone()) || entries.len() >= site.max_entries {
                break;
            }
            let body = match self.fetch(ctx, &next, &referer).await {
                Ok(body) => body,
                Err(err) if err.stops_details(true) => return Err(err),
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            };
            let doc = document(&body.bytes, UTF_8)?;
            if doc.select_single(site.marker).is_empty() {
                failure = Some(PluginError::Invalid);
                break;
            }
            if site.follow_referer {
                referer = next.clone();
            }
            let items = doc.select(site.items);
            let mut parsed = false;
            for entry in items.iter().filter_map(|node| (site.entry)(&node, base)) {
                parsed = true;
                if !ids.insert(entry.row.unique_id.clone()) {
                    continue;
                }
                remaining = remaining
                    .checked_sub(entry.row.payload_bytes() + entry.url.as_str().len())
                    .ok_or(PluginError::Budget)?;
                entries.push(entry);
                if entries.len() == site.max_entries {
                    break;
                }
            }
            if !items.is_empty() && !parsed {
                failure = Some(PluginError::Invalid);
                break;
            }
            let href = doc
                .select_single("#page a.page-next[title='下一页']")
                .attr_or("href", "");
            let Some(url) = internal(base, &href, &SEARCH) else {
                break;
            };
            next = url;
        }
        if entries.is_empty()
            && let Some(error) = failure
        {
            return Err(error);
        }
        let detail_referer = if site.follow_referer { referer } else { first };
        Ok((entries, detail_referer, failure))
    }

    #[cfg(test)]
    pub async fn run(
        &self,
        ctx: &SearchContext,
        keyword: &str,
        base: &Url,
    ) -> Result<(), PluginError> {
        self.run_listing(
            ctx,
            keyword,
            self.listing(ctx, keyword, base).await?,
            Attempt::default(),
        )
        .await
    }

    async fn run_listing(
        &self,
        ctx: &SearchContext,
        keyword: &str,
        (entries, detail_referer, mut failure): (Vec<Entry>, Url, Option<PluginError>),
        attempt: Attempt,
    ) -> Result<(), PluginError> {
        let site = self.site;
        let detail_referer = &detail_referer;
        let lower = keyword.to_lowercase();
        // IDs were deduplicated in page order. Publish completed details
        // immediately and let the shared result view apply its stable ranking.
        let mut results = stream::iter(entries)
            .map(|entry| self.resolve(ctx, entry, detail_referer))
            .buffer_unordered(site.concurrency);
        while let Some(result) = results.next().await {
            match result {
                Ok(Some(row)) if matches_keywords(&row, &lower) => {
                    attempt
                        .publish(ctx, vec![Arc::unwrap_or_clone(row)])
                        .await?
                }
                Ok(_) => (),
                Err(err) if err.stops_details(!site.allow_private_details) => return Err(err),
                Err(err) => failure = Some(err),
            }
        }
        failure.map_or(Ok(()), Err)
    }

    pub async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        self.search_encoded(ctx, keyword, keyword.trim()).await
    }

    pub async fn search_encoded(
        &self,
        ctx: &SearchContext,
        keyword: &str,
        query: &str,
    ) -> Result<(), PluginError> {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            return Ok(());
        }
        let deadline = ctx
            .background_deadline
            .min(Instant::now() + Duration::from_secs(25));
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(deadline, async {
                if let Some(mirrors) = self.site.mirrors {
                    mirrors.first(ctx, |raw, attempt| async move {
                        let listing = self.listing(ctx, query, &Url::parse(raw)?).await?;
                        self.run_listing(ctx, keyword, listing, attempt).await
                    }).await
                } else {
                    let listing = self.listing(ctx, query, &Url::parse(self.site.base)?).await?;
                    self.run_listing(ctx, keyword, listing, Attempt::default()).await
                }
            }) => result.map_err(|_| PluginError::Timeout)?,
        }
    }
}
