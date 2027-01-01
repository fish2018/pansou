use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME,
    html::{add_unique, clean},
    paged_vod::{self, Catalog, DETAIL, Entry, Site, internal},
};
use async_trait::async_trait;
use dom_query::{Document, Selection};
use pansou_core::{Link, Record};
use regex::Regex;
use std::{collections::HashSet, sync::LazyLock};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

pub struct Erxiaopan(Catalog);
const BASE: &str = "https://www.2xiaopan.one/";

impl Erxiaopan {
    pub fn new(bytes: usize) -> Self {
        static SITE: Site = Site {
            base: BASE,
            mirrors: None,
            first_page: |kw| format!("/index.php/vod/search/wd/{kw}.html"),
            marker: ".module-search-item, .mac_total",
            items: ".module-search-item",
            entry,
            detail,
            max_pages: 2,
            max_entries: 20,
            max_bytes: 4 << 20,
            retry_ms: &[300, 600],
            concurrency: 5,
            allow_private_details: true,
            follow_referer: true,
        };
        Self(Catalog::new(&SITE, bytes))
    }
}

#[async_trait]
impl AsyncPlugin for Erxiaopan {
    fn name(&self) -> &str {
        "erxiaopan"
    }
    fn priority(&self) -> u8 {
        2
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        self.0.search(ctx, keyword).await
    }
}

fn image(node: Selection<'_>, base: Option<&Url>) -> Option<String> {
    for attr in ["data-src", "data-original", "src"] {
        let value = node.attr_or(attr, "");
        let raw = value.trim();
        if raw.is_empty() || raw.contains("/loading.png") || raw.contains("load.gif") {
            continue;
        }
        let url = if raw.starts_with("//") {
            Url::parse(&format!("https:{raw}"))
        } else {
            Url::options().base_url(base).parse(raw)
        };
        if let Ok(url) = url
            && matches!(url.scheme(), "https" | "http")
            && url.username().is_empty()
            && url.password().is_none()
        {
            return Some(url.into());
        }
    }
    None
}

fn names(field: &Selection<'_>, limit: usize) -> String {
    let mut values = Vec::new();
    for node in field.select(".video-info-item a").iter() {
        add_unique(&mut values, clean(&node.text()));
        if values.len() == limit {
            break;
        }
    }
    if values.is_empty() {
        return clean(
            &field
                .select_single(".video-info-item")
                .text()
                .replace('/', " "),
        );
    }
    values.join(" / ")
}

#[derive(Default)]
struct Metadata {
    category: String,
    year: String,
    areas: Vec<String>,
    classes: Vec<String>,
    director: String,
    cast: String,
    plot: String,
}
impl Metadata {
    fn parse(scope: &Selection<'_>) -> Self {
        let mut meta = Self::default();
        for node in scope.select(".video-info-aux a").iter() {
            let href = node.attr_or("href", "");
            let text = clean(&node.text());
            if text.is_empty() {
                continue;
            }
            if href.contains("/year/") {
                meta.year = text;
            } else if href.contains("/vod/type/") && meta.category.is_empty() {
                meta.category = text;
            } else if href.contains("/area/") || href.contains("/class/") {
                let dst = if href.contains("/area/") {
                    &mut meta.areas
                } else {
                    &mut meta.classes
                };
                for part in text.split(['/', ',', '，', '、']) {
                    add_unique(dst, clean(part));
                }
            }
        }
        for field in scope.select(".video-info-items").iter() {
            let label = clean(&field.select_single(".video-info-itemtitle").text());
            match label.trim_end_matches([':', '：']) {
                "导演" => meta.director = names(&field, usize::MAX),
                "主演" => meta.cast = names(&field, 6),
                "剧情" | "简介" => {
                    let plot = clean(&field.select_single(".video-info-item").text());
                    if !meta.plot.contains(&plot) {
                        meta.plot = plot;
                    }
                }
                _ => (),
            }
        }
        meta
    }

    fn apply(self, row: &mut Record, alias: &str, serial: String, url: &Url) {
        let mut header = Vec::new();
        let areas = self.areas.join(" / ");
        for (key, value) in [
            ("分类", &self.category),
            ("年份", &self.year),
            ("地区", &areas),
        ] {
            if !value.is_empty() {
                header.push(format!("{key}：{value}"));
            }
        }
        let mut lines = Vec::new();
        if !header.is_empty() {
            lines.push(header.join(" | "));
        }
        for (key, value) in [
            ("导演", self.director.as_str()),
            ("主演", &self.cast),
            ("又名", alias),
            ("剧情", &self.plot),
        ] {
            if !value.is_empty() {
                lines.push(format!("{key}：{value}"));
            }
        }
        if !lines.is_empty() {
            row.content = lines.join("\n");
        }
        let source = format!("\n来源：{url}");
        if !row.content.ends_with(&source) {
            row.content.push_str(&source);
        }
        for tag in [self.category, self.year]
            .into_iter()
            .chain(self.areas)
            .chain(self.classes)
            .chain([serial])
        {
            add_unique(&mut row.tags, tag);
        }
    }
}

fn entry(card: &Selection<'_>, base: &Url) -> Option<Entry> {
    let anchor = card.select_single(".video-info-header h3 a");
    let url = internal(base, &anchor.attr("href")?, &DETAIL)?;
    let mut title = clean(&anchor.text());
    if title.is_empty() {
        title = clean(&anchor.attr("title")?);
    }
    if title.is_empty() {
        return None;
    }
    let mut row = Record {
        unique_id: format!("erxiaopan-{}", &DETAIL.captures(url.path())?[1]),
        title,
        datetime: ZERO_TIME.into(),
        images: image(card.select_single(".module-item-pic img"), Some(base))
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let serial = clean(&card.select(".video-info-header .video-serial").text());
    Metadata::parse(card).apply(&mut row, "", serial, &url);
    Some(Entry { url, row })
}

fn share(raw: &str, nearby: &str) -> Option<Link> {
    static DIRECT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"magnet:\?xt=urn:btih:[0-9a-fA-F]{40}[^\s"'<>]*|ed2k://\|file\|.+\|[0-9]+\|[0-9a-fA-F]{32}\|/?"#)
            .unwrap_or_else(|e| panic!("{e}"))
    });
    static HTTP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"https?://[A-Za-z0-9._~:/?#\[\]@!$&+,;=%-]+").unwrap_or_else(|e| panic!("{e}"))
    });
    if let Some(found) = DIRECT.find(raw) {
        let url = found.as_str();
        return Some(Link {
            kind: if url.starts_with("magnet:") {
                "magnet"
            } else {
                "ed2k"
            }
            .into(),
            url: url.into(),
            datetime: ZERO_TIME.into(),
            ..Default::default()
        });
    }
    let candidate = HTTP.find(raw)?.as_str();
    paged_vod::share(candidate, &format!("{raw} {nearby}"), true)
}

fn suffix<'a>(label: &'a str, title: &str) -> &'a str {
    if let Some(rest) = label.strip_prefix(title) {
        rest.trim_start_matches(['-', '–', '—', '_', '~', '·', ':', '：', ' '])
    } else if label.contains(" - ") {
        ""
    } else {
        label
    }
}

fn downloads(
    doc: &Document,
    title: &str,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Link>, PluginError> {
    let mut seen = HashSet::new();
    let mut tags = crate::common::media_tags::LinkEvidence::default();
    let mut links = Vec::new();
    let mut remaining = 4usize << 20;
    let mut structured = false;
    for (selector, fallback) in [
        ("#download-list .module-row-one", false),
        ("#download-list a[data-clipboard-text]", true),
    ] {
        if structured {
            break;
        }
        for node in doc.select(selector).iter() {
            let raw = if fallback {
                node.attr_or("data-clipboard-text", "")
            } else {
                node.select_single("a.copy[data-clipboard-text]")
                    .attr("data-clipboard-text")
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| {
                        node.select_single(".module-row-shortcuts a[href]")
                            .attr_or("href", "")
                    })
            };
            if raw.trim().is_empty() {
                continue;
            }
            structured = true;
            let Some(link) = share(&raw, &clean(&node.text())) else {
                continue;
            };
            let label = clean(
                &node
                    .select_single(if fallback {
                        "h4"
                    } else {
                        ".module-row-title h4"
                    })
                    .text(),
            );
            if let Some(budget) = &mut budget {
                tags.observe(&link.url, &link.password, budget.read(&label, 512));
            }
            if !seen.insert((link.url.clone(), link.password.clone())) {
                continue;
            }
            let part = suffix(&label, title);
            if links.len() >= 512 {
                return Err(PluginError::Budget);
            }
            remaining = remaining
                .checked_sub(Link::PAYLOAD_SIZE + title.len() + part.len() + link.url.len())
                .ok_or(PluginError::Budget)?;
            links.push((link, part.to_owned()));
        }
    }
    // Only distinct episode labels on valid, deduplicated shares disambiguate a title.
    let mut labels = links
        .iter()
        .map(|(_, label)| label)
        .filter(|label| !label.is_empty());
    let ambiguous = labels
        .next()
        .is_some_and(|first| labels.any(|label| label != first));
    let mut links = links
        .into_iter()
        .map(|(mut link, label)| {
            link.work_title = if ambiguous && !label.is_empty() {
                format!("{title} {label}")
            } else {
                title.into()
            };
            link
        })
        .collect::<Vec<_>>();
    if let Some(budget) = budget {
        let fallback = (links.len() == 1)
            .then(|| budget.read(title, 512))
            .flatten();
        tags.apply(&mut links, fallback);
    }
    Ok(links)
}

fn detail(
    doc: &Document,
    entry: Entry,
    budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Record, PluginError> {
    if doc
        .select_single("#download-list, .video-info-header h1")
        .is_empty()
    {
        return Err(PluginError::Invalid);
    }
    let mut row = entry.row;
    let title = clean(&doc.select_single(".video-info-header h1.page-title").text());
    if !title.is_empty() {
        row.title = title;
    }
    row.datetime = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|_| PluginError::Invalid)?;
    let mut meta = Metadata::parse(&doc.select_single(".view-heading"));
    if meta.category.is_empty() && meta.year.is_empty() && meta.areas.is_empty() {
        meta = Metadata::parse(&doc.select(":root"));
    }
    let alias = clean(&doc.select_single("h2.video-subtitle").text());
    let serial = clean(&doc.select_single(".video-info-header .video-serial").text());
    meta.apply(
        &mut row,
        alias.strip_prefix("又名：").unwrap_or(&alias),
        serial,
        &entry.url,
    );
    if let Some(poster) = image(doc.select_single(".mobile-play img"), None)
        .or_else(|| image(doc.select_single(".video-cover img"), None))
    {
        row.images = vec![poster];
    }
    row.links = downloads(doc, &row.title, budget)?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::{HeaderMap, StatusCode, Uri},
        routing::get,
    };
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    fn fixture() -> Result<Value, PluginError> {
        Ok(serde_json::from_str(include_str!(
            "../../../../tests/fixtures/erxiaopan_go.json"
        ))?)
    }

    #[test]
    fn captured_listing_and_detail_match_go() -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = fixture()?;
        let base = Url::parse(BASE)?;
        let list = Document::from(fixture["search"].as_str().ok_or(PluginError::Invalid)?);
        let mut entries = list
            .select(".module-search-item")
            .iter()
            .filter_map(|card| entry(&card, &base))
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 2);
        for (index, item) in entries.iter().enumerate() {
            // Go serializes the not-yet-populated link slice as null.
            fixture["listing"][index]["links"] = json!([]);
            assert_eq!(serde_json::to_value(&item.row)?, fixture["listing"][index]);
        }
        let page = Document::from(fixture["detail"].as_str().ok_or(PluginError::Invalid)?);
        let mut result = detail(&page, entries.remove(1), None)?;
        OffsetDateTime::parse(&result.datetime, &Rfc3339)?;
        result.datetime = ZERO_TIME.into();
        assert_eq!(serde_json::to_value(result)?, fixture["results"][0]);
        Ok(())
    }

    #[test]
    fn work_titles_ignore_duplicates_and_foreign_links() -> Result<(), PluginError> {
        let doc = Document::from(
            r#"<div id="download-list">
          <a data-clipboard-text="https://pan.quark.cn/s/one"><h4>狂飙 - 第1集</h4></a>
          <a data-clipboard-text="https://pan.quark.cn/s/one"><h4>狂飙 - 第2集</h4></a>
          <a data-clipboard-text="https://pan.quark.cn.invalid/s/a"><h4>狂飙 - 第3集</h4></a>
          <a data-clipboard-text="https://pan.baidu.com/s/two?z=2&amp;pwd=abcd"><h4>狂飙 - 第4集</h4>密码:1234</a>
        </div>"#,
        );
        let rows = downloads(&doc, "狂飙", None)?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].work_title, "狂飙 第1集");
        assert_eq!(rows[1].work_title, "狂飙 第4集");
        assert_eq!(rows[1].password, "abcd");
        for (raw, kind) in [
            ("https://caiyun.feixin.10086.cn/p/abcdef", "mobile"),
            ("https://mypikpak.com/s/token", "pikpak"),
            (
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=x",
                "magnet",
            ),
            (
                "ed2k://|file|abc|123|0123456789abcdef0123456789abcdef|/",
                "ed2k",
            ),
        ] {
            assert_eq!(share(raw, "").ok_or(PluginError::Invalid)?.kind, kind);
        }
        assert!(share("https://foo@pan.quark.cn/s/abc", "").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn slow_first_detail_does_not_hide_a_ready_result()
    -> Result<(), Box<dyn std::error::Error>> {
        let pages = Arc::new(fixture()?);
        let release = Arc::new(tokio::sync::Notify::new());
        let slow = release.clone();
        let app = Router::new().fallback(get(move |uri: Uri| {
            let pages = pages.clone();
            let slow = slow.clone();
            async move {
                if uri.path().ends_with("/13756.html") {
                    slow.notified().await;
                    return (StatusCode::FORBIDDEN, String::new());
                }
                let field = if uri.path().contains("/search/") {
                    "search"
                } else {
                    "detail"
                };
                (
                    StatusCode::OK,
                    pages[field].as_str().unwrap_or_default().to_owned(),
                )
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let plugin = Erxiaopan::new(0);
        let (mut ctx, mut messages) = crate::common::test_context(plugin.name())?;
        ctx.http = Arc::new(pansou_net::Http::new(4)?);
        let run = plugin.0.run(&ctx, "狂飙", &base);
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("ended before first detail was released: {result:?}"),
            message = messages.recv() => {
                let (_, rows) = message.ok_or(PluginError::Invalid)?;
                assert_eq!(rows[0].unique_id, "erxiaopan-254");
                assert_eq!(rows[0].links.len(), 3);
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => panic!("ready detail blocked"),
        }
        release.notify_one();
        assert!(matches!(run.await, Err(PluginError::Network(_))));
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn pages_retry_transient_errors_and_share_only_successes()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = Arc::new(fixture()?);
        let counts = Arc::new([const { AtomicUsize::new(0) }; 4]);
        let calls = counts.clone();
        let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
            let index = match uri.path() {
                "/index.php/vod/search/wd/%E7%8B%82%E9%A3%99.html" => 0,
                "/index.php/vod/search/page/2/wd/%E7%8B%82%E9%A3%99.html" => 1,
                "/index.php/vod/detail/id/13756.html" => 2,
                "/index.php/vod/detail/id/254.html" => 3,
                _ => panic!("unexpected target {uri}"),
            };
            let count = calls[index].fetch_add(1, Ordering::Relaxed);
            let referer = headers["referer"].to_str().unwrap_or_default();
            if index == 1 {
                assert!(referer.contains("/search/wd/"));
            } else if index > 1 {
                assert!(referer.contains("/search/page/2/"));
            }
            let pages = fixture.clone();
            async move {
                match index {
                    0 | 1 => (
                        StatusCode::OK,
                        pages["search"].as_str().unwrap_or_default().to_owned(),
                    ),
                    2 => (StatusCode::FORBIDDEN, String::new()),
                    _ if count == 0 => (StatusCode::SERVICE_UNAVAILABLE, String::new()),
                    _ => (
                        StatusCode::OK,
                        pages["detail"].as_str().unwrap_or_default().to_owned(),
                    ),
                }
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let plugin = Erxiaopan::new(1 << 19);
        let (mut ctx, mut messages) = crate::common::test_context(plugin.name())?;
        for refresh in [false, false, true] {
            Arc::make_mut(&mut ctx.ext).insert("refresh".into(), Value::Bool(refresh));
            assert!(matches!(
                plugin.0.run(&ctx, "狂飙", &base).await,
                Err(PluginError::Network(_))
            ));
            let (name, rows) = messages.try_recv()?;
            assert_eq!(name.as_ref(), plugin.name());
            assert_eq!(rows[0].links.len(), 3);
            assert!(messages.try_recv().is_err());
        }
        assert_eq!(
            counts.each_ref().map(|n| n.load(Ordering::Relaxed)),
            [3, 3, 3, 3]
        );
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        assert_eq!(plugin.0.slots.available_permits(), 5);
        server.abort();
        Ok(())
    }
}
