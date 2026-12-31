use super::{
    PluginError, SearchContext, ZERO_TIME,
    html::{CHROME_91, HtmlRequest, document, escaped},
    matches_keywords,
};
use dom_query::{Document, Selection};
use encoding_rs::UTF_8;
use futures_util::{StreamExt, stream};
use pansou_core::{Link, MediaEvidence, MediaTagBudget, Record, link_type};
use regex::Regex;
use std::{
    collections::HashSet,
    sync::{LazyLock, atomic::Ordering},
};
use tokio::time::timeout_at;
use url::Url;

pub(crate) struct MirrorCatalog {
    pub name: &'static str,
    pub mirrors: &'static [&'static str],
    pub retry_ms: &'static [u64],
    pub cache_control: Option<&'static str>,
    pub detail_id: &'static LazyLock<Regex>,
    pub title: fn(&Selection<'_>) -> Option<String>,
    pub info: fn(&Selection<'_>) -> (String, Vec<String>),
    pub downloads: Downloads,
}

#[derive(Clone, Copy)]
pub(crate) enum Downloads {
    Clipboard {
        extra_hosts: &'static [&'static str],
    },
    ClipboardAndLinks,
}

struct Item {
    id: String,
    row: Record,
    quality: Option<String>,
}

pub(crate) fn texts(selection: Selection<'_>) -> Vec<String> {
    selection
        .iter()
        .map(|v| v.text().trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn image(selection: Selection<'_>) -> Vec<String> {
    selection
        .attr("data-src")
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .into_iter()
        .collect()
}

pub(crate) fn serial_info(item: &Selection<'_>) -> (String, Vec<String>) {
    let mut parts = Vec::new();
    let quality = item.select(".video-serial").text();
    if !quality.trim().is_empty() {
        parts.push(format!("【{}】", quality.trim()));
    }
    let mut director = String::new();
    let mut cast = Vec::new();
    let mut plot = String::new();
    for field in item.select(".video-info-items").iter() {
        let label = field.select(".video-info-itemtitle").text();
        if label.contains("导演") {
            director = field.select(".video-info-actor a").text().trim().to_owned();
        }
        if label.contains("主演") {
            cast.extend(texts(field.select(".video-info-actor a")));
        }
        if label.contains("剧情") {
            plot.push_str(&field.select(".video-info-item").text());
        }
    }
    if !director.is_empty() {
        parts.push(format!("导演：{director}"));
    }
    if !cast.is_empty() {
        let mut actors = cast[..cast.len().min(3)].join("、");
        if cast.len() > 3 {
            actors.push('等');
        }
        parts.push(format!("主演：{actors}"));
    }
    if !plot.trim().is_empty() {
        parts.push(plot.trim().into());
    }
    (
        parts.join("\n"),
        texts(item.select(".video-info-aux .tag-link a")),
    )
}

impl MirrorCatalog {
    fn item(&self, item: &Selection<'_>, collect_tags: bool) -> Option<Item> {
        let anchor = item.select(".video-info-header h3 a");
        let href = anchor.attr("href")?;
        let id = self.detail_id.captures(&href)?[1].to_owned();
        let title = (self.title)(&anchor)?;
        let (content, tags) = (self.info)(item);
        Some(Item {
            id: id.clone(),
            quality: collect_tags.then(|| {
                let serial = item.select(".video-serial").text();
                let remarks = item.select(".video-info-header .video-info-remarks").text();
                format!("{}\n{}", serial.trim(), remarks.trim())
            }),
            row: Record {
                unique_id: format!("{}-{id}", self.name),
                title,
                content,
                tags,
                images: image(item.select_single(".module-item-pic > img")),
                datetime: ZERO_TIME.into(),
                ..Default::default()
            },
        })
    }
}

impl Downloads {
    fn kind(self, raw: &str) -> Option<&'static str> {
        static MAGNET: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^magnet:\?xt=urn:btih:[0-9a-fA-F]{40}").unwrap_or_else(|e| panic!("{e}"))
        });
        static ED2K: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^ed2k://\|file\|.+\|[0-9]+\|[0-9a-fA-F]{32}\|/")
                .unwrap_or_else(|e| panic!("{e}"))
        });
        static LANZOU: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(www\.)?(lanzou[uixys]*|lan[zs]o[ux])\.(com|net|org)$")
                .unwrap_or_else(|e| panic!("{e}"))
        });
        if raw.contains("javascript:")
            || (matches!(self, Self::ClipboardAndLinks) && raw.contains('#'))
        {
            return None;
        }
        if MAGNET.is_match(raw) {
            return Some("magnet");
        }
        if ED2K.is_match(raw) {
            return Some("ed2k");
        }
        let url = Url::parse(raw).ok()?;
        if !matches!(url.scheme(), "https" | "http") {
            return None;
        }
        let host = url.host_str()?;
        let (kind, prefix) = match host {
            "pan.quark.cn"
            | "drive.uc.cn"
            | "pan.baidu.com"
            | "pan.xunlei.com"
            | "alipan.com"
            | "www.alipan.com"
            | "aliyundrive.com"
            | "www.aliyundrive.com"
            | "115.com"
            | "123pan.com"
            | "mypikpak.com" => (link_type(&url), "/s/"),
            _ if matches!(self, Self::Clipboard { extra_hosts } if extra_hosts.contains(&host)) => {
                (link_type(&url), "/s/")
            }
            "cloud.189.cn" => ("tianyi", "/t/"),
            "caiyun.feixin.10086.cn" => ("mobile", "/"),
            "share.weiyun.com" => ("weiyun", "/"),
            "jianguoyun.com" | "www.jianguoyun.com" => ("jianguoyun", "/p/"),
            _ if LANZOU.is_match(host) => ("lanzou", "/"),
            _ => return None,
        };
        let first = url.path().strip_prefix(prefix)?.as_bytes().first()?;
        (first.is_ascii_alphanumeric()
            || (matches!(kind, "baidu" | "xunlei") && matches!(first, b'-' | b'_')))
        .then_some(kind)
    }

    pub(crate) fn parse(
        self,
        doc: &Document,
        container: &Selection<'_>,
        mut row: Record,
        quality: &str,
        mut budget: Option<&mut MediaTagBudget>,
    ) -> Result<Record, PluginError> {
        let poster = image(doc.select_single(".mobile-play .lazyload"));
        if !poster.is_empty() {
            row.images = poster;
        }
        if container.is_empty() {
            return Err(PluginError::Invalid);
        }
        let mut seen = HashSet::new();
        let mut tags = super::media_tags::LinkEvidence::default();
        let tagging = budget.is_some();
        let mut add =
            |url: &str, direct: bool, evidence: Option<MediaEvidence>| -> Result<(), PluginError> {
                let kind = self.kind(url);
                if tagging && kind.is_some() {
                    tags.observe(url, "", evidence);
                }
                if direct && seen.contains(url) {
                    return Ok(());
                }
                if let Some(kind) = kind {
                    if row.links.len() >= 256 {
                        return Err(PluginError::Budget);
                    }
                    seen.insert(url.to_owned());
                    row.links.push(Link {
                        kind: kind.into(),
                        url: url.into(),
                        datetime: ZERO_TIME.into(),
                        ..Default::default()
                    });
                }
                Ok(())
            };
        for line in container.select(".module-row-one").iter() {
            let local = budget
                .as_deref_mut()
                .filter(|budget| budget.available())
                .and_then(|budget| {
                    budget.read(
                        line.select_single(".module-row-title h4").text().trim(),
                        512,
                    )
                });
            if let Some(raw) = line
                .select_single("[data-clipboard-text]")
                .attr("data-clipboard-text")
            {
                add(&raw, false, local)?;
            }
            if matches!(self, Self::ClipboardAndLinks) {
                for a in line.select("a[href]").iter() {
                    add(&a.attr_or("href", ""), true, local)?;
                }
            }
        }
        if let Some(budget) = budget {
            let fallback = if row.links.len() == 1 {
                quality
                    .lines()
                    .filter_map(|raw| budget.read(raw, 64))
                    .reduce(MediaEvidence::combine)
            } else {
                None
            };
            tags.apply(&mut row.links, fallback);
        }
        Ok(row)
    }
}

impl MirrorCatalog {
    fn request<'a>(&self, base: &'a Url, detail: bool) -> HtmlRequest<'a> {
        HtmlRequest {
            base,
            user_agent: CHROME_91,
            cache_control: if detail { None } else { self.cache_control },
            max_bytes: if detail { 6 << 20 } else { 4 << 20 },
            retry_ms: self.retry_ms,
            seconds: if detail { 6 } else { 8 },
        }
    }

    async fn list(
        &self,
        ctx: &SearchContext,
        base: &Url,
        path: &str,
    ) -> Result<Vec<Item>, PluginError> {
        let body = self
            .request(base, false)
            .fetch(ctx, &base.join(path)?, None)
            .await?;
        let doc = document(&body.bytes, UTF_8)?;
        let items = doc.select(".module-search-item");
        if items.is_empty()
            && doc
                .select_single(".module-search-list, .module-search, .module-empty, .module-null")
                .is_empty()
        {
            return Err(PluginError::Invalid);
        }
        let mut remaining = ctx.remaining_bytes.load(Ordering::Relaxed);
        let mut rows = Vec::new();
        let mut seen = HashSet::new();
        for item in items
            .iter()
            .filter_map(|s| self.item(&s, ctx.media_tags.is_some()))
        {
            if !seen.insert(item.id.clone()) {
                continue;
            }
            if rows.len() >= 100 {
                return Err(PluginError::Budget);
            }
            remaining = remaining
                .checked_sub(item.row.payload_bytes())
                .ok_or(PluginError::Budget)?;
            rows.push(item);
        }
        Ok(rows)
    }

    async fn run(
        &self,
        ctx: &SearchContext,
        keyword: &str,
        bases: &[&str],
    ) -> Result<(), PluginError> {
        let path = format!(
            "/index.php/vod/search/wd/{}.html",
            escaped(keyword, UTF_8, true)?
        );
        let mut mirrors = stream::FuturesUnordered::new();
        for raw in bases {
            let base = Url::parse(raw)?;
            let path = &path;
            mirrors.push(async move {
                let items = self.list(ctx, &base, path).await?;
                Ok::<_, PluginError>((base, items))
            });
        }
        let mut empty = false;
        let mut failure = PluginError::Invalid;
        let (base, items) = loop {
            match mirrors.next().await {
                Some(Ok((_, rows))) if rows.is_empty() => empty = true,
                Some(Ok(found)) => break found,
                Some(Err(err)) => failure = err,
                None if empty => return Ok(()),
                None => return Err(failure),
            }
        };
        // Cancel losing mirrors before queueing details on the same outbound pool.
        drop(mirrors);
        let request = &self.request(&base, true);
        let mut details = stream::iter(items)
            .map(|item| async move {
                let url = request
                    .base
                    .join(&format!("/index.php/vod/detail/id/{}.html", item.id))?;
                let body = request.fetch(ctx, &url, None).await?;
                let doc = document(&body.bytes, UTF_8)?;
                self.downloads.parse(
                    &doc,
                    &doc.select_single("#download-list"),
                    item.row,
                    item.quality.as_deref().unwrap_or_default(),
                    ctx.tag_budget().as_deref_mut(),
                )
            })
            .buffer_unordered(20);
        let lower = keyword.to_lowercase();
        let mut failure = None;
        while let Some(result) = details.next().await {
            match result {
                Ok(row) if !row.links.is_empty() && matches_keywords(&row, &lower) => {
                    ctx.publish(vec![row]).await?
                }
                Ok(_) => (),
                Err(error) => failure = Some(error),
            }
        }
        failure.map_or(Ok(()), Err)
    }

    pub(crate) async fn search(
        &self,
        ctx: &SearchContext,
        keyword: &str,
    ) -> Result<(), PluginError> {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(ctx.background_deadline, self.run(ctx, keyword, self.mirrors)) => result.map_err(|_| PluginError::Timeout)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Vod;
    use axum::{
        Router,
        http::{HeaderMap, StatusCode, Uri},
        routing::get,
    };
    use serde_json::Value;
    use std::sync::{Arc, atomic::AtomicUsize};
    use tokio::{net::TcpListener, task::JoinHandle};

    async fn serve(app: Router) -> std::io::Result<(String, JoinHandle<std::io::Result<()>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/", listener.local_addr()?);
        Ok((
            url,
            tokio::spawn(async move { axum::serve(listener, app).await }),
        ))
    }

    #[test]
    fn huban_conflicting_card_quality_keeps_resolution_unknown() -> Result<(), PluginError> {
        MediaTagBudget::warm_up();
        let doc = Document::from(
            "<div id='download-list'><div class='module-row-one'><a data-clipboard-text='https://pan.quark.cn/s/xx'></a></div></div>",
        );
        let download = Vod::Huban.site().downloads;
        for (quality, expected) in [("4K\n1080p", vec![]), ("4K", vec!["4K"])] {
            let row = download.parse(
                &doc,
                &doc.select_single("#download-list"),
                Record::default(),
                quality,
                Some(&mut Default::default()),
            )?;
            assert_eq!(
                row.links[0].media_tags.names().collect::<Vec<_>>(),
                expected
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn mirrors_and_details_match_go() -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/vod_go.json"))?;
        let (empty, empty_server) =
            serve(Router::new().fallback(get(|| async { "<div class=module-empty></div>" })))
                .await?;
        let (invalid, invalid_server) =
            serve(Router::new().fallback(get(|| async { "bad page" }))).await?;
        for source in [Vod::Huban.site(), Vod::Muou.site()] {
            let (ctx, mut messages) = crate::common::test_context(source.name)?;
            source.run(&ctx, "仙逆", &[&empty]).await?;
            assert!(messages.try_recv().is_err());
            assert!(matches!(
                source.run(&ctx, "仙逆", &[&invalid]).await,
                Err(PluginError::Invalid)
            ));
            let pages = fixture.clone();
            let details = Arc::new(AtomicUsize::new(0));
            let attempts = details.clone();
            let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
                assert_eq!(headers["user-agent"], CHROME_91);
                assert_eq!(
                    headers["referer"],
                    format!("http://{}/", headers["host"].to_str().unwrap_or_default())
                );
                let response = match uri.path() {
                    "/index.php/vod/search/wd/%E4%BB%99%E9%80%86+4K.html" => {
                        assert_eq!(
                            headers.contains_key("cache-control"),
                            source.cache_control.is_some()
                        );
                        (
                            StatusCode::OK,
                            pages["html"].as_str().unwrap_or_default().repeat(2),
                        )
                    }
                    "/index.php/vod/detail/id/123.html" => {
                        match attempts.fetch_add(1, Ordering::Relaxed) {
                            0 => (StatusCode::BAD_GATEWAY, String::new()),
                            1 => (
                                StatusCode::OK,
                                pages["detail"].as_str().unwrap_or_default().to_owned(),
                            ),
                            _ => (StatusCode::OK, "invalid detail".into()),
                        }
                    }
                    _ => panic!("unexpected path {uri}"),
                };
                async move { response }
            }));
            let (good, server) = serve(app).await?;
            let mirrors = [empty.as_str(), good.as_str(), invalid.as_str()];
            source.run(&ctx, "仙逆 4K", &mirrors).await?;
            crate::common::compare_fixture(messages.try_recv()?.1, fixture[source.name].clone())?;
            assert_eq!(details.load(Ordering::Relaxed), 2);
            assert!(matches!(
                source.run(&ctx, "仙逆 4K", &mirrors).await,
                Err(PluginError::Invalid)
            ));
            assert!(messages.try_recv().is_err());
            assert_eq!(ctx.http.limits().available_attempts(), 1);
            assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
            ctx.cancel.cancel();
            assert!(matches!(
                source.search(&ctx, "仙逆").await,
                Err(PluginError::Cancelled)
            ));
            server.abort();
        }
        empty_server.abort();
        invalid_server.abort();
        Ok(())
    }

    #[test]
    fn link_types_and_fragment_policy() {
        for (raw, kind) in [
            ("https://share.weiyun.com/test", "weiyun"),
            ("https://www.lanzoui.com/abc", "lanzou"),
            ("https://jianguoyun.com/p/test", "jianguoyun"),
            ("https://cloud.189.cn/t/test", "tianyi"),
            ("https://pan.baidu.com/s/_123", "baidu"),
        ] {
            for source in [Vod::Huban.site(), Vod::Muou.site()] {
                assert_eq!(source.downloads.kind(raw), Some(kind));
            }
        }
        let raw = "https://115.com/s/abc#password=123";
        assert_eq!(Vod::Huban.site().downloads.kind(raw), Some("115"));
        assert_eq!(Vod::Muou.site().downloads.kind(raw), None);
        assert_eq!(
            Vod::Huban.site().downloads.kind("https://pan.baidu.com/s/"),
            None
        );
        assert_eq!(
            Vod::Muou
                .site()
                .downloads
                .kind("https://example.org/?next=https://pan.quark.cn/s/x"),
            None
        );
    }
}
