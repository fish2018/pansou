use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME,
    html::{HtmlRequest, clean, local_date},
    matches_keywords,
};
use async_trait::async_trait;
use dom_query::{Document, Selection};
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record, link_type};
use regex::Regex;
use std::{
    collections::HashSet,
    sync::{Arc, LazyLock},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::timeout_at;
use url::Url;

const BASE: &str = "https://www.btbtlb.com/";
const AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36";
pub struct Btbtlb;

struct Resource {
    url: Url,
    title: String,
}

fn poster(img: Selection<'_>) -> Option<String> {
    for attr in ["data-src", "src"] {
        let raw = img.attr_or(attr, "");
        let raw = raw.trim();
        if !raw.is_empty() {
            let url = Url::parse(BASE).ok()?.join(raw).ok()?;
            return matches!(url.scheme(), "https" | "http").then(|| url.into());
        }
    }
    None
}

fn listing(doc: &Document, base: &Url) -> Result<Vec<(Url, Record)>, PluginError> {
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    if doc
        .select_single(".module-items, .module-heading-search, .module-no-data")
        .is_empty()
    {
        return Err(PluginError::Invalid);
    }
    for item in doc.select(".module-items .module-item").iter() {
        let mut a = item.select_single(".module-item-title[href]");
        if a.is_empty() {
            a = item.select_single("a[href*='/detail/']");
        }
        let Ok(url) = base.join(a.attr_or("href", "").trim()) else {
            continue;
        };
        if url.origin() != base.origin() || !url.path().contains("/detail/") {
            continue;
        }
        let mut title = clean(&a.attr_or("title", ""));
        if title.is_empty() {
            title = clean(&a.text());
        }
        if title.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        let row = Record {
            title,
            content: clean(&item.select_single(".video-text").text()),
            images: poster(item.select_single("img")).into_iter().collect(),
            tags: item
                .select(".module-item-caption span")
                .iter()
                .map(|n| clean(&n.text()))
                .filter(|s| !s.is_empty())
                .collect(),
            ..Default::default()
        };
        if row.payload_bytes() + url.as_str().len() > 64 << 10 {
            return Err(PluginError::Budget);
        }
        rows.push((url, row));
        if rows.len() == 10 {
            break;
        }
    }
    Ok(rows)
}

fn resource_title(raw: &str) -> String {
    let text = clean(raw);
    let title = text.strip_suffix(".torrent").unwrap_or(&text);
    title
        .strip_suffix(".torren")
        .unwrap_or(title)
        .trim()
        .to_owned()
}

fn movie(
    doc: &Document,
    base: &Url,
    mut row: Record,
) -> Result<(Record, Vec<Resource>), PluginError> {
    let title = clean(
        &doc.select_single(".video-info-header > h1.page-title")
            .text(),
    );
    if !title.is_empty() {
        row.title = title;
    }
    let description = clean(&doc.select_single(".vod_content").text());
    if !description.is_empty() {
        row.content = description;
    }
    if row.content.is_empty() {
        row.content = "来源：BT影视".into();
    }
    if let Some(image) = poster(doc.select_single(".video-cover img")) {
        row.images = vec![image];
    }
    if row.tags.is_empty() {
        row.tags = doc
            .select(".video-info-aux a")
            .iter()
            .map(|a| clean(&a.text()))
            .filter(|s| !s.is_empty() && s != "Movie")
            .collect();
    }
    row.tags.insert(0, "BT影视".into());
    row.datetime = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default();
    if row.payload_bytes() > 64 << 10 {
        return Err(PluginError::Budget);
    }
    let mut torrents = Vec::new();
    let mut clouds = Vec::new();
    let mut seen = HashSet::new();
    for a in doc
        .select(".module-row-info a.module-row-text[href]")
        .iter()
    {
        let Ok(url) = base.join(a.attr_or("href", "").trim()) else {
            continue;
        };
        if url.origin() != base.origin() {
            continue;
        }
        let group = if url.path().contains("/pdown/") && clouds.len() < 4 {
            &mut clouds
        } else if url.path().contains("/tdown/") && torrents.len() < 12 {
            &mut torrents
        } else {
            continue;
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        let mut title = resource_title(&a.select_single(".module-row-title h4").text());
        if title.is_empty() {
            title = resource_title(&a.attr_or("title", ""));
        }
        if title.len() + url.as_str().len() > 8192 {
            return Err(PluginError::Budget);
        }
        group.push(Resource { url, title });
    }
    torrents.extend(clouds);
    Ok((row, torrents))
}

fn labeled(doc: &Document, label: &str) -> String {
    doc.select(".video-info-items")
        .iter()
        .find(|field| {
            field
                .select_single(".video-info-itemtitle")
                .text()
                .contains(label)
        })
        .map(|field| clean(&field.select_single(".video-info-item").text()))
        .unwrap_or_default()
}

fn timestamp(value: &str) -> Option<String> {
    static STAMP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^([0-9]{4}-[0-9]{2}-[0-9]{2}) ([0-9:]{8}) ([+-][0-9]{2})([0-9]{2})(?: [A-Z]+)?$",
        )
        .unwrap_or_else(|e| panic!("{e}"))
    });
    let raw = if let Some(c) = STAMP.captures(value) {
        format!("{}T{}{}:{}", &c[1], &c[2], &c[3], &c[4])
    } else if value.len() == 10 {
        format!("{value}T00:00:00Z")
    } else if value.len() == 19 {
        format!("{}Z", value.replace(' ', "T"))
    } else {
        value.to_owned()
    };
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[0-9]{4}-[0-9]{2}-[0-9]{2}").unwrap_or_else(|e| panic!("{e}"))
    });
    OffsetDateTime::parse(&raw, &Rfc3339)
        .ok()
        .and_then(|v| v.format(&Rfc3339).ok())
        .or_else(|| local_date(DATE.find(value)?.as_str()))
}

fn password(text: &str) -> Option<&str> {
    static PATTERNS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        [
            r"(?i)[?&](?:pwd|password|passcode)=([0-9a-z]+)",
            r"(?i)(?:提取码|访问码|密码|取件码)\s*[:：]\s*([0-9a-z]+)",
        ]
        .map(|s| Regex::new(s).unwrap_or_else(|e| panic!("{e}")))
    });
    PATTERNS
        .iter()
        .find_map(|re| Some(re.captures(text)?.get(1)?.as_str()))
}

fn kind(raw: &str) -> Option<&'static str> {
    if raw
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("magnet:?"))
    {
        return Some("magnet");
    }
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    match url.host_str()? {
        "pan.quark.cn" | "pan.baidu.com" | "yun.baidu.com" | "alipan.com" | "www.alipan.com"
        | "drive.uc.cn" | "cloud.189.cn" | "caiyun.139.com" | "115.com" | "115cdn.com"
        | "123pan.com" | "www.123pan.com" | "pan.xunlei.com" | "mypikpak.com"
        | "www.mypikpak.com" => Some(link_type(&url)),
        _ => None,
    }
}

fn extract(doc: &Document, title: &str) -> Result<Vec<Link>, PluginError> {
    static PATTERNS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        [
            r#"(?i)magnet:\?xt=urn:btih:[^\s"'<>]+"#,
            r#"https?://[^\s"'<>]+"#,
        ]
        .map(|s| Regex::new(s).unwrap_or_else(|e| panic!("{e}")))
    });
    let mut links = Vec::new();
    let mut seen = HashSet::new();
    let mut remaining = 512usize << 10;
    let text = doc.text();
    let fallback = password(&text).unwrap_or_default();
    let mut add = |raw: &str| -> Result<(), PluginError> {
        let raw = raw
            .trim_matches(['\'', '"', '<', '>', ')', ',', '.', ';'])
            .trim();
        let Some(kind) = kind(raw) else { return Ok(()) };
        if !seen.insert(raw.to_owned()) {
            return Ok(());
        }
        let pass = if kind == "magnet" {
            ""
        } else {
            password(raw).unwrap_or(fallback)
        };
        remaining = remaining
            .checked_sub(raw.len() + pass.len() + title.len() + Link::PAYLOAD_SIZE)
            .ok_or(PluginError::Budget)?;
        links.push(Link {
            media_tags: Default::default(),
            kind: kind.into(),
            url: raw.into(),
            password: pass.into(),
            datetime: ZERO_TIME.into(),
            work_title: title.into(),
        });
        Ok(())
    };
    for a in doc.select("a[href]").iter() {
        add(&a.attr_or("href", ""))?;
    }
    for re in PATTERNS.iter() {
        for m in re.find_iter(&text) {
            add(m.as_str())?;
        }
    }
    if links.is_empty() {
        let hash = labeled(doc, "Hash");
        if hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            links.push(Link {
                kind: "magnet".into(),
                url: format!("magnet:?xt=urn:btih:{}", hash.to_ascii_lowercase()),
                work_title: title.into(),
                datetime: ZERO_TIME.into(),
                ..Default::default()
            });
        }
    }
    Ok(links)
}

fn resource(
    doc: &Document,
    movie: &Record,
    item: &Resource,
    budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Option<Record>, PluginError> {
    let mut links = extract(doc, &movie.title)?;
    if links.is_empty() {
        return Ok(None);
    }
    let mut title = resource_title(&doc.select_single(".tinfo .page-title").text());
    if title.is_empty() {
        title = item.title.clone();
    }
    if title.is_empty() {
        title = movie.title.clone();
    }
    if title.len() > 64 << 10 {
        return Err(PluginError::Budget);
    }
    if let Some(budget) = budget {
        let local = budget.read(&title, 512).unwrap_or_default();
        let listed = budget.read(&item.title, 512).unwrap_or_default();
        let tags = local.combine(listed).tags();
        for link in &mut links {
            link.media_tags = tags;
        }
    }
    let datetime = ["更新时间", "种子时间"]
        .iter()
        .find_map(|key| timestamp(&labeled(doc, key)))
        .unwrap_or_else(|| movie.datetime.clone());
    let url = item.url.as_str();
    let id = url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let id = id.strip_suffix(".html").unwrap_or(id);
    let unique_id = if id.is_empty() {
        let hash = url.bytes().fold(2166136261u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(16777619)
        });
        format!("btbtlb-{hash:x}")
    } else {
        format!("btbtlb-{id}")
    };
    Ok(Some(Record {
        message_id: unique_id.clone(),
        unique_id,
        content: format!("{}\n资源：{title}", movie.content),
        title,
        datetime,
        links,
        tags: movie.tags.clone(),
        images: movie.images.clone(),
        ..Default::default()
    }))
}

async fn run(ctx: &SearchContext, keyword: &str, base: &Url) -> Result<(), PluginError> {
    let keyword = keyword.trim();
    if keyword.is_empty() {
        return Ok(());
    }
    let req = HtmlRequest {
        base,
        user_agent: AGENT,
        cache_control: None,
        max_bytes: 8 << 20,
        retry_ms: &[],
        seconds: 20,
    };
    let mut search = base.join("search")?;
    search
        .path_segments_mut()
        .map_err(|_| PluginError::Invalid)?
        .push(keyword);
    let items = req
        .parse_page(ctx, &search, |doc| listing(doc, base))
        .await?;
    let mut failure = None;
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    {
        let mut movies = stream::iter(items)
            .map(|(url, row)| {
                let req = &req;
                async move { req.parse_page(ctx, &url, |doc| movie(doc, base, row)).await }
            })
            .buffered(4);
        'movies: while let Some(result) = movies.next().await {
            let (movie, resources) = match result {
                Ok(data) => data,
                Err(err) => {
                    failure = Some(err);
                    continue;
                }
            };
            let movie = Arc::new(movie);
            for item in resources {
                if seen.insert(item.url.clone()) {
                    candidates.push((movie.clone(), item));
                }
                if candidates.len() == 40 {
                    break 'movies;
                }
            }
        }
    }
    let lower = keyword.to_lowercase();
    let mut resources = stream::iter(candidates)
        .map(|(movie, item)| {
            let req = &req;
            async move {
                req.parse_page(ctx, &item.url, |doc| {
                    resource(doc, &movie, &item, ctx.tag_budget().as_deref_mut())
                })
                .await
            }
        })
        .buffered(8);
    while let Some(result) = resources.next().await {
        match result {
            Ok(Some(row)) if matches_keywords(&row, &lower) => ctx.publish(vec![row]).await?,
            Ok(_) => (),
            Err(err) => failure = Some(err),
        }
    }
    failure.map_or(Ok(()), Err)
}

#[async_trait]
impl AsyncPlugin for Btbtlb {
    fn name(&self) -> &str {
        "btbtlb"
    }
    fn skip_service_filter(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let base = Url::parse(BASE)?;
        tokio::select! {
            biased;
            _=ctx.cancel.cancelled()=>Err(PluginError::Cancelled),
            result=timeout_at(ctx.background_deadline,run(ctx,keyword,&base))=>result.map_err(|_| PluginError::Timeout)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::{HeaderMap, StatusCode, Uri},
        routing::get,
    };
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn three_stages_match_go_with_one_http_permit() -> Result<(), Box<dyn std::error::Error>>
    {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/btbtlb_go.json"))?;
        let pages = Arc::new(fixture["pages"].clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let referer = base.to_string();
        let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
            assert_eq!(headers["referer"], referer);
            assert_eq!(headers["user-agent"], AGENT);
            let path = match uri.path() {
                "/search/%E4%BB%99%E9%80%86" => "/search/仙逆",
                path => path,
            };
            let html = pages[path].as_str().map(str::to_owned);
            let failed =
                counter.fetch_add(1, Ordering::Relaxed) >= 4 && path == "/pdown/cloud.html";
            async move {
                if failed {
                    return (StatusCode::BAD_GATEWAY, String::new());
                }
                (StatusCode::OK, html.unwrap_or_default())
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context(Btbtlb.name())?;
        run(&ctx, "仙逆", &base).await?;
        let mut results = messages.try_recv()?.1;
        results.extend(messages.try_recv()?.1);
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        crate::common::compare_fixture(results, fixture["results"].clone())?;
        assert!(matches!(
            run(&ctx, "仙逆", &base).await,
            Err(PluginError::Network(_))
        ));
        assert_eq!(messages.try_recv()?.1[0].unique_id, "btbtlb-one");
        assert!(messages.try_recv().is_err());
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        assert_eq!(ctx.http.limits().available_attempts(), 1);
        server.abort();
        Ok(())
    }

    #[test]
    fn quotas_are_separate_and_torrents_precede_clouds() -> Result<(), PluginError> {
        let mut html = String::from(
            "<div class=module-row-info><a class=module-row-text href='https://other.example/tdown/wrong'></a>",
        );
        for prefix in ["pdown", "tdown"] {
            for n in 0..20 {
                html.push_str(&format!(
                    "<a class=module-row-text href='/{prefix}/{n}.html' title='name.torren'></a>"
                ));
            }
        }
        let (_, items) = movie(
            &Document::from(html.as_str()),
            &Url::parse(BASE)?,
            Record::default(),
        )?;
        assert_eq!(items.len(), 16);
        assert_eq!(items[0].title, "name");
        assert_eq!(items[11].url.path(), "/tdown/11.html");
        assert_eq!(items[12].url.path(), "/pdown/0.html");
        assert_eq!(
            timestamp("2026-07-06T16:02:15+08:00").as_deref(),
            Some("2026-07-06T16:02:15+08:00")
        );
        assert!(listing(&Document::from("<title>error</title>"), &Url::parse(BASE)?).is_err());
        Ok(())
    }
}
