use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME, datetime_or_now,
    html::{CHROME_124, clean, document, escaped},
    matches_keywords,
};
use async_trait::async_trait;
use dom_query::{Document, Selection};
use encoding_rs::UTF_8;
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record};
use regex::Regex;
use std::{
    sync::{
        LazyLock,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::{timeout, timeout_at};
use url::Url;

const MIRRORS: [&str; 6] = [
    "https://thepiratebay0.org/",
    "https://thepiratebay10.xyz/",
    "https://pirateproxylive.org/",
    "https://thepiratebay10.info/",
    "https://piratebay.live/",
    "https://thepiratebay7.com/",
];
const MAX_PAGES: usize = 30;
const PAGE_CONCURRENCY: usize = 8;
const UNSELECTED: usize = usize::MAX;

pub struct ThePirateBay {
    mirrors: Vec<Url>,
    current: AtomicUsize,
}

impl ThePirateBay {
    pub fn new() -> Result<Self, url::ParseError> {
        Ok(Self {
            mirrors: MIRRORS
                .into_iter()
                .map(Url::parse)
                .collect::<Result<_, _>>()?,
            current: AtomicUsize::new(UNSELECTED),
        })
    }

    async fn first_page(
        &self,
        ctx: &SearchContext,
        keyword: &str,
    ) -> Result<(usize, Page), PluginError> {
        let current = self.current.load(Relaxed);
        let mut error = PluginError::Invalid;
        if current != UNSELECTED {
            match self.search_page(ctx, current, keyword, 1).await {
                Ok(page) => return Ok((current, page)),
                Err(failure) => error = failure,
            }
        }
        let count = self.mirrors.len();
        let route_count = if ctx.http.has_proxy() { 2 } else { 1 };
        for route in 0..route_count {
            // Probe a tier in parallel, consuming outcomes in configured rank order.
            // This bounds each tier by one page timeout instead of six sequential timeouts.
            let mut candidates = stream::iter(route * count..(route + 1) * count)
                .filter(|index| std::future::ready(*index != current))
                .map(|index| async move { (index, self.search_page(ctx, index, keyword, 1).await) })
                .buffered(count);
            while let Some((index, result)) = candidates.next().await {
                match result {
                    Ok(page) => {
                        // A concurrent search may already have selected another working route.
                        let _ = self
                            .current
                            .compare_exchange(current, index, Relaxed, Relaxed);
                        return Ok((index, page));
                    }
                    Err(failure) => error = failure,
                }
            }
        }
        Err(error)
    }

    async fn search_page(
        &self,
        ctx: &SearchContext,
        route: usize,
        keyword: &str,
        page: usize,
    ) -> Result<Page, PluginError> {
        let base = &self.mirrors[route % self.mirrors.len()];
        let via_proxy = route >= self.mirrors.len();
        let url = base.join(&format!("search/{keyword}/{page}/99/0"))?;
        let body = timeout(
            Duration::from_secs(3),
            ctx.http
                .get_routed_html(url, base, CHROME_124, 1 << 20, via_proxy, None),
        )
        .await
        .map_err(|_| PluginError::Timeout)??;
        if body.status != 200 {
            return Err(PluginError::Invalid);
        }
        listing(&document(&body.bytes, UTF_8)?, base, page == 1)
    }

    async fn run(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let keyword = ctx
            .ext
            .get("title_en")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| keyword.trim());
        if keyword.is_empty() || matches!(keyword, "." | "..") {
            return Ok(());
        }
        let term = keyword.to_lowercase();
        let keyword = escaped(keyword, UTF_8, false)?;
        let (route, first) = self.first_page(ctx, &keyword).await?;
        publish_page(ctx, first.rows, &term).await?;
        let mut pages = stream::iter(2..=first.last)
            .map(|page| self.search_page(ctx, route, &keyword, page))
            .buffered(PAGE_CONCURRENCY);
        let mut error = None;
        while let Some(page) = pages.next().await {
            match page {
                Ok(page) => publish_page(ctx, page.rows, &term).await?,
                Err(failure) => error = Some(failure),
            }
        }
        error.map_or(Ok(()), Err)
    }
}

#[async_trait]
impl AsyncPlugin for ThePirateBay {
    fn name(&self) -> &str {
        "thepiratebay"
    }

    fn skip_service_filter(&self) -> bool {
        true
    }

    fn independent_details(&self) -> bool {
        true
    }

    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(ctx.background_deadline, self.run(ctx, keyword)) => result.map_err(|_| PluginError::Timeout)?,
        }
    }
}

struct Page {
    rows: Vec<Record>,
    last: usize,
}

async fn publish_page(
    ctx: &SearchContext,
    mut rows: Vec<Record>,
    term: &str,
) -> Result<(), PluginError> {
    rows.retain(|row| matches_keywords(row, term));
    if rows.is_empty() {
        return Ok(());
    }
    ctx.publish(rows).await
}

fn listing(doc: &Document, base: &Url, first: bool) -> Result<Page, PluginError> {
    let table = doc.select_single("table#searchResult");
    if table.is_empty() {
        return Err(PluginError::Invalid);
    }
    let entries = table.select("tr");
    if entries.length() > 512 {
        return Err(PluginError::Budget);
    }
    let year = OffsetDateTime::now_utc().year();
    let mut rows = Vec::new();
    for entry in entries.iter() {
        if let Some(row) = record(&entry, year) {
            if row.payload_bytes() > 64 << 10 {
                return Err(PluginError::Budget);
            }
            rows.push(row);
        }
    }
    if rows.is_empty()
        && !doc
            .select("h2")
            .iter()
            .any(|heading| heading.text().contains("No hits."))
    {
        return Err(PluginError::Invalid);
    }
    let mut last = 1;
    if first && !rows.is_empty() {
        let anchors = doc.select("#searchResult td[colspan] a[href], #searchResult + * a[href]");
        last = anchors
            .iter()
            .filter_map(|anchor| {
                let href = anchor.attr("href")?;
                let url = base.join(&href).ok()?;
                if url.origin() != base.origin() || !url.path().starts_with("/search/") {
                    return None;
                }
                url.path()
                    .strip_suffix("/99/0")?
                    .rsplit('/')
                    .next()?
                    .parse()
                    .ok()
            })
            .max()
            .unwrap_or(1)
            .min(MAX_PAGES);
    }
    Ok(Page { rows, last })
}

fn record(row: &Selection<'_>, year: i32) -> Option<Record> {
    static MAGNET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^magnet:\?xt=urn:btih:[0-9a-fA-F]{40}(?:&[^\s<>"']*)?$"#)
            .unwrap_or_else(|err| panic!("valid magnet pattern: {err}"))
    });
    static SIZE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\bSize\s+([0-9.]+)\s*([KMGT]?i?B)\b")
            .unwrap_or_else(|err| panic!("valid size pattern: {err}"))
    });
    let title_link = row.select_single("td a[href*='/torrent/']");
    let href = title_link.attr("href")?;
    let id = href
        .split_once("/torrent/")?
        .1
        .split(['/', '?', '#'])
        .next()?;
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let title = clean(&title_link.text().replace('.', " "));
    if title.is_empty() {
        return None;
    }
    let magnet = row.select_single("a[href^='magnet:']").attr("href")?;
    if !MAGNET.is_match(&magnet) {
        return None;
    }
    let tags = row
        .select(".vertTh a")
        .iter()
        .map(|anchor| clean(&anchor.text()))
        .filter(|tag| !tag.is_empty())
        .collect();
    // Double view has a description and four columns. Single view puts
    // upload date, size, uploader, and peer counts in dedicated columns.
    let cell = |index| clean(&row.select_single(&format!("td:nth-child({index})")).text());
    let desc = row.select_single(".detDesc");
    let (details, seeders, leechers) = if desc.is_empty() {
        (
            format!(
                "Uploaded {}, Size {}, ULed by {}",
                cell(3),
                cell(5),
                cell(8)
            ),
            cell(6),
            cell(7),
        )
    } else {
        (clean(&desc.text()), cell(3), cell(4))
    };
    let mut content = String::new();
    if let Some(size) = SIZE.captures(&details) {
        content = format!("文件大小: {}{}, ", &size[1], &size[2]);
    }
    content.push_str(&format!("上传信息: {details}"));
    if !seeders.is_empty() && !leechers.is_empty() {
        content.push_str(&format!(", Seeders: {seeders}, Leechers: {leechers}"));
    }
    Some(Record {
        unique_id: format!("thepiratebay-{id}"),
        title,
        content,
        datetime: upload_time(&details, year),
        tags,
        links: vec![Link {
            kind: "magnet".into(),
            url: magnet.to_string(),
            datetime: ZERO_TIME.into(),
            ..Default::default()
        }],
        ..Default::default()
    })
}

fn upload_time(details: &str, year: i32) -> String {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b([0-9]{2}-[0-9]{2})\s+([0-9]{2}:[0-9]{2}|[0-9]{4})\b")
            .unwrap_or_else(|err| panic!("valid date pattern: {err}"))
    });
    let date = DATE.captures(details).and_then(|date| {
        let stamp = if date[2].contains(':') {
            format!("{year}-{}T{}:00Z", &date[1], &date[2])
        } else {
            format!("{}-{}T00:00:00Z", &date[2], &date[1])
        };
        OffsetDateTime::parse(&stamp, &Rfc3339).ok()
    });
    datetime_or_now(date)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::{StatusCode, Uri},
        routing::get,
    };
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn uses_ranked_mirrors_and_keeps_the_working_backup() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new().fallback(get({
            let calls = calls.clone();
            move |uri: Uri| async move {
                let path = uri.path();
                calls.lock().unwrap().push(path.to_owned());
                let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&amp;dn=Linux";
                let row = match path {
                    "/primary/search/Linux/1/99/0" => {
                        return (StatusCode::BAD_GATEWAY, String::new());
                    }
                    "/broken/search/Linux/1/99/0" => {
                        return (StatusCode::OK, "<h1>Verify that you are human</h1>".into());
                    }
                    "/backup/search/Linux/1/99/0" => format!(
                        r#"<tr><td class="vertTh"><a>Applications</a><a>UNIX</a></td>
                        <td><div class="detName"><a href="/torrent/100/Linux">Linux.iso</a></div>
                        <a href="{magnet}">Magnet</a>
                        <font class="detDesc">Uploaded 01-30&nbsp;2023, Size 2.34&nbsp;GiB, ULed by mirror</font></td>
                        <td>100</td><td>12</td></tr>
                        <tr><td colspan="9"><a href="/search/Linux/2/99/0">2</a></td></tr>"#
                    ),
                    "/backup/search/Linux/2/99/0" => format!(
                        r#"<tr><td class="vertTh"><a>Applications &gt; UNIX</a></td>
                        <td><a href="/torrent/101/Linux">Linux.2.iso</a></td><td>02-01 2024</td>
                        <td><a href="{magnet}">Magnet</a></td><td>3.04 GiB</td>
                        <td>23</td><td>5</td><td>mirror</td></tr>"#
                    ),
                    "/backup/search/A%20%26%20B%2F%3F/1/99/0" => {
                        return (StatusCode::OK, "<h2>No hits.</h2><table id=searchResult></table>".into());
                    }
                    _ => return (StatusCode::NOT_FOUND, String::new()),
                };
                (StatusCode::OK, format!("<table id=searchResult>{row}</table>"))
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let plugin = ThePirateBay {
            mirrors: vec![
                base.join("primary/")?,
                base.join("broken/")?,
                base.join("backup/")?,
            ],
            current: AtomicUsize::new(UNSELECTED),
        };
        let (mut ctx, mut events) = crate::common::test_context(plugin.name())?;
        Arc::make_mut(&mut ctx.ext).insert("title_en".into(), "Linux".into());
        plugin.search(&ctx, "发行版").await?;
        let first = events.try_recv()?.1.pop().unwrap();
        assert_eq!(first.unique_id, "thepiratebay-100");
        assert_eq!(first.title, "Linux iso");
        assert_eq!(first.datetime, "2023-01-30T00:00:00Z");
        assert_eq!(first.tags, ["Applications", "UNIX"]);
        assert!(first.links[0].url.ends_with("&dn=Linux"));
        let second = events.try_recv()?.1.pop().unwrap();
        assert_eq!(second.unique_id, "thepiratebay-101");
        assert_eq!(second.datetime, "2024-02-01T00:00:00Z");
        assert!(second.content.contains("Seeders: 23, Leechers: 5"));
        assert_eq!(plugin.current.load(Relaxed), 2);

        Arc::make_mut(&mut ctx.ext).clear();
        plugin.search(&ctx, "A & B/?").await?;
        assert!(events.try_recv().is_err());
        let mut calls = calls.lock().unwrap().clone();
        calls.sort();
        assert_eq!(
            calls,
            [
                "/backup/search/A%20%26%20B%2F%3F/1/99/0",
                "/backup/search/Linux/1/99/0",
                "/backup/search/Linux/2/99/0",
                "/broken/search/Linux/1/99/0",
                "/primary/search/Linux/1/99/0",
            ]
        );
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn uses_proxy_only_after_direct_failure_and_reuses_it() -> anyhow::Result<()> {
        use pansou_core::Budget;
        use pansou_net::{Http, ProxyConfig};

        let direct = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", direct.local_addr()?))?;
        let proxy_config =
            ProxyConfig::new(format!("http://{}", proxy.local_addr()?), String::new());
        let direct_calls = Arc::new(AtomicUsize::new(0));
        let proxy_calls = Arc::new(AtomicUsize::new(0));
        let direct_app = Router::new().fallback(get({
            let calls = direct_calls.clone();
            move || async move {
                calls.fetch_add(1, Relaxed);
                StatusCode::BAD_GATEWAY
            }
        }));
        let proxy_app = Router::new().fallback(get({
            let direct_calls = direct_calls.clone();
            let proxy_calls = proxy_calls.clone();
            move || async move {
                assert_eq!(direct_calls.load(Relaxed), 1);
                proxy_calls.fetch_add(1, Relaxed);
                "<h2>No hits.</h2><table id=searchResult></table>"
            }
        }));
        let direct_server = tokio::spawn(async move { axum::serve(direct, direct_app).await });
        let proxy_server = tokio::spawn(async move { axum::serve(proxy, proxy_app).await });
        let plugin = ThePirateBay {
            mirrors: vec![base],
            current: AtomicUsize::new(UNSELECTED),
        };
        let (mut ctx, mut messages) = crate::common::test_context(plugin.name())?;
        ctx.http = Arc::new(Http::with_proxy(
            1,
            &Budget::from_env(1, true),
            proxy_config,
        )?);
        plugin.search(&ctx, "Linux").await?;
        plugin.search(&ctx, "Ubuntu").await?;
        assert_eq!(plugin.current.load(Relaxed), 1);
        assert_eq!(direct_calls.load(Relaxed), 1);
        assert_eq!(proxy_calls.load(Relaxed), 2);
        assert!(messages.try_recv().is_err());
        direct_server.abort();
        proxy_server.abort();
        Ok(())
    }
}
