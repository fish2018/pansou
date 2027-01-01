use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME,
    html::{add_unique, clean_entities, document, escaped},
    matches_keywords, query_password, utc_datetime,
};
use async_trait::async_trait;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use dom_query::Selection;
use encoding_rs::UTF_8;
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record, link_type};
use pansou_net::JsonHeaders;
use regex::Regex;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    sync::{LazyLock, atomic::Ordering},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};
use url::Url;

pub struct Yunso;
const BASE: &str = "https://www.yunso.net/";
// The public search form now requests the whole guest window in a single page.
const PAGE_SIZE: usize = 30;

#[derive(Deserialize)]
struct Response {
    code: f64,
    data: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Runtime {
    page: usize,
    query_total: usize,
    config_limit: usize,
}

struct Page {
    rows: Vec<(u8, Record)>,
    last_page: usize,
}

fn share(raw: &str) -> Option<(String, Url)> {
    let raw = html_escape::decode_html_entities(raw);
    let raw = raw.trim();
    let mut value = if raw.contains("://") {
        raw.to_owned()
    } else {
        let bytes = STANDARD
            .decode(raw)
            .or_else(|_| STANDARD_NO_PAD.decode(raw))
            .ok()?;
        String::from_utf8(bytes).ok()?.trim().to_owned()
    };
    let url = Url::parse(&value).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    // Drop only the template's empty '?' before the fragment, preserving the
    // original query order, escaping and any '?' inside values or fragments.
    let head = value.split('#').next()?;
    if head
        .split_once('?')
        .is_some_and(|(_, rest)| rest.is_empty())
    {
        value.remove(head.len() - 1);
    }
    Some((value, url))
}

fn kind(code: &str, url: &Url) -> &'static str {
    match code {
        "1" => "baidu",
        "20100" => "aliyun",
        "20500" => "quark",
        "20000" => "tianyi",
        "20300" => "mobile",
        "20400" => "xunlei",
        "20501" => "uc",
        "20600" => "lanzou",
        _ if url.host_str() == Some("fast.uc.cn") => "uc",
        _ => link_type(url),
    }
}

fn card(node: &Selection<'_>, index: usize) -> Option<(u8, Record)> {
    static STAMP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}")
            .unwrap_or_else(|e| panic!("{e}"))
    });
    static ICON: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"/assets/xyso/([0-9]+)\.(?:png|webp)").unwrap_or_else(|e| panic!("{e}"))
    });
    let anchor = node.select_single("a[onclick*='open_sid']");
    let title = clean_entities(&anchor.text());
    if title.is_empty() {
        return None;
    }
    let (value, url) = share(&anchor.attr("url")?)?;
    let mut password = clean_entities(&anchor.attr_or("pa", ""));
    if password.is_empty() {
        password = query_password(&url, &["pwd", "pass", "password"]);
    }
    let icon = node.select_single("img[src*='/assets/xyso/']");
    let src = icon.attr_or("src", "");
    let code = ICON
        .captures(&src)
        .and_then(|m| m.get(1))
        .map_or("", |m| m.as_str());
    let drive = clean_entities(&icon.attr_or("alt", ""));
    let header = node.select(".layui-card-header").text();
    let datetime = STAMP
        .find(&header)
        .map_or_else(|| ZERO_TIME.into(), |m| utc_datetime(m.as_str()));
    let mut parts = Vec::new();
    let preview = clean_entities(&node.select_single("p.result.container.p").text());
    if !preview.is_empty() {
        parts.push(preview);
    }
    let summary = clean_entities(&node.select_single(".layui-card-body span").text());
    if !summary.is_empty() && !summary.to_ascii_uppercase().contains("N/A") {
        parts.push(summary);
    }
    // All accepted items have a URL. The remaining fields decide which copy wins.
    let score = 5 * u8::from(!password.is_empty())
        + 3 * u8::from(datetime != ZERO_TIME)
        + 2 * parts.len() as u8
        + u8::from(!code.is_empty());
    let mut tags = Vec::new();
    if !drive.is_empty() {
        parts.push(format!("网盘: {drive}"));
        tags.push(drive);
    }
    for badge in node.select(".badge").iter().take(64) {
        add_unique(&mut tags, clean_entities(&badge.text()));
    }
    let id = anchor.attr_or("id", "");
    let unique_id = if id.trim().is_empty() {
        format!("yunso-{}-{index}", node.attr_or("data-qid", "").trim())
    } else {
        format!("yunso-{}", id.trim())
    };
    Some((
        score,
        Record {
            unique_id,
            title,
            content: parts.join("\n"),
            tags,
            links: vec![Link {
                url: value,
                kind: kind(code, &url).into(),
                password,
                datetime: datetime.clone(),
                ..Default::default()
            }],
            datetime,
            ..Default::default()
        },
    ))
}

async fn page(
    ctx: &SearchContext,
    base: &Url,
    term: &str,
    page: usize,
) -> Result<Page, PluginError> {
    let mut url = base.join("/api/Core/search2")?;
    url.set_query(Some(&format!(
        "limit={PAGE_SIZE}&mode=90002&page={page}&requestID=&scope_content=0&screen_filetype=&stype=&uk=&wd={term}"
    )));
    let referer = base.join(&format!("/index/user/s?wd={term}"))?;
    let headers = JsonHeaders {
        referer: referer.as_str(),
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36",
        language: "zh-CN,zh;q=0.9,en;q=0.8",
        no_cache: false,
        send_origin: true,
    };
    let response = ctx.http.post_query(url, headers, 4 << 20).await?;
    if response.status != 200 {
        return Err(PluginError::Invalid);
    }
    let body: Response = serde_json::from_slice(&response.bytes)?;
    if matches!(body.code, 429.0 | 429.2) {
        return Err(PluginError::RateLimited);
    }
    if body.code != 0.0 {
        return Err(PluginError::Invalid);
    }
    if body.data.trim().is_empty() {
        return Ok(Page {
            rows: Vec::new(),
            last_page: 3,
        });
    }
    let doc = document(body.data.as_bytes(), UTF_8)?;
    let mut last_page = 3;
    for script in doc.select("script").iter() {
        let source = script.text();
        let Some(raw) = source.trim().strip_prefix("window.xysoSearchRuntime") else {
            continue;
        };
        let json = raw
            .trim_start()
            .strip_prefix('=')
            .ok_or(PluginError::Invalid)?;
        let runtime: Runtime = serde_json::from_str(json.trim().trim_end_matches(';'))?;
        if runtime.page != page || runtime.config_limit != PAGE_SIZE {
            return Err(PluginError::Invalid);
        }
        last_page = runtime.query_total.div_ceil(PAGE_SIZE).clamp(1, 3);
        break;
    }
    let cards = doc.select("div.layui-card[data-qid]");
    if cards.length() > PAGE_SIZE {
        return Err(PluginError::Budget);
    }
    let rows: Vec<_> = cards
        .iter()
        .enumerate()
        .filter_map(|(i, node)| card(&node, (page - 1) * PAGE_SIZE + i))
        .collect();
    if rows.is_empty() {
        return Err(PluginError::Invalid);
    }
    Ok(Page { rows, last_page })
}

async fn run(ctx: &SearchContext, keyword: &str, base: &Url) -> Result<(), PluginError> {
    let term = escaped(keyword, UTF_8, true)?;
    let deadline = ctx
        .background_deadline
        .min(Instant::now() + Duration::from_secs(30));
    // Leave time to publish completed pages even if the first page stalls.
    let page_deadline = deadline - Duration::from_millis(50);
    if Instant::now() >= page_deadline {
        return Err(PluginError::Timeout);
    }
    // Read the current site's pagination before scheduling any other requests.
    // Legacy pages have no runtime metadata. Reserve part of the deadline for
    // those independent pages if the first one stalls.
    let now = Instant::now();
    let first_deadline = now + page_deadline.saturating_duration_since(now) * 3 / 4;
    let first = timeout_at(first_deadline, page(ctx, base, &term, 1)).await;
    let last_page = match &first {
        Ok(Ok(p)) => p.last_page,
        Ok(Err(_)) => 1,
        Err(_) => 3,
    };
    let later = stream::iter(2..=last_page)
        .map(|n| timeout_at(page_deadline, page(ctx, base, &term, n)))
        .buffered(2);
    let mut pages = stream::iter([first]).chain(later);
    let mut best = BTreeMap::<String, (u8, Record)>::new();
    let mut remaining = ctx.remaining_bytes.load(Ordering::Relaxed);
    let mut failure = None;
    while let Some(items) = pages.next().await {
        let items = match items.unwrap_or(Err(PluginError::Timeout)) {
            Ok(items) => items.rows,
            Err(PluginError::Budget) => return Err(PluginError::Budget),
            Err(err) => {
                if !matches!(failure, Some(PluginError::RateLimited)) {
                    failure = Some(err);
                }
                continue;
            }
        };
        for (score, row) in items {
            let key = &row.links[0].url;
            if let Some((old_score, old)) = best.get(key) {
                if score <= *old_score {
                    continue;
                }
                remaining += old.payload_bytes() + key.len();
            }
            remaining = remaining
                .checked_sub(row.payload_bytes() + key.len())
                .ok_or(PluginError::Budget)?;
            best.insert(key.clone(), (score, row));
        }
    }
    let lower = keyword.to_lowercase();
    let mut rows: Vec<_> = best
        .into_values()
        .map(|(_, row)| row)
        .filter(|row| matches_keywords(row, &lower))
        .collect();
    rows.sort_unstable_by(|a, b| a.unique_id.cmp(&b.unique_id));
    if !rows.is_empty() {
        timeout_at(deadline, ctx.publish(rows))
            .await
            .map_err(|_| PluginError::Timeout)??;
    }
    failure.map_or(Ok(()), Err)
}

#[async_trait]
impl AsyncPlugin for Yunso {
    fn name(&self) -> &str {
        "yunso"
    }
    fn cache_version(&self) -> &str {
        "2"
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let base = Url::parse(BASE)?;
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = run(ctx, keyword, &base) => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, Uri},
        routing::post,
    };
    use serde_json::{Value, json};
    use std::sync::{Arc, atomic::AtomicUsize};
    use tokio::net::TcpListener;

    #[test]
    fn removes_only_empty_queries() {
        for (input, expected) in [
            ("?", ""),
            ("?#files", "#files"),
            ("?note=why?", "?note=why?"),
            ("#files?", "#files?"),
            ("%3F", "%3F"),
        ] {
            let url = "https://pan.quark.cn/s/test";
            assert_eq!(
                share(&format!("{url}{input}")).map(|p| p.0),
                Some(format!("{url}{expected}"))
            );
        }
        assert!(share("javascript:alert(1)").is_none());
        assert!(share("https://abc@pan.quark.cn/s/u").is_none());
    }

    #[tokio::test]
    async fn runtime_limits_search_to_guest_window() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().route(
            "/api/Core/search2",
            post(move |uri: Uri| async move {
                let call = count.fetch_add(1, Ordering::Relaxed);
                assert!(uri.query().is_some_and(|q| q.starts_with("limit=30&mode=90002&page=1&")));
                let runtime = r#"<script>window.xysoSearchRuntime={"page":1,"queryTotal":30,"configLimit":30};</script>"#;
                let cards = match call {
                    0 => r#"<div class="layui-card" data-qid="1"><a onclick="open_sid(this)" url="https://example.org/s/abcd">电影</a><img src="/assets/xyso/20500.webp"></div>"#,
                    1 => r#"<div class="search-summary"></div>"#,
                    _ => r#"<div class="empty-desc">请求失败</div>"#,
                };
                Json(json!({"code":0,"data":format!("{cards}{runtime}")}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context("yunso")?;
        run(&ctx, "电影", &base).await?;
        assert_eq!(messages.try_recv()?.1[0].links[0].kind, "quark");
        for _ in 0..2 {
            assert!(matches!(
                run(&ctx, "电影", &base).await,
                Err(PluginError::Invalid)
            ));
        }
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert!(messages.try_recv().is_err());
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn stalled_first_page_keeps_later_pages() -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/yunso_go.json"))?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let pages = fixture["pages"].clone();
        let app = Router::new().route(
            "/api/Core/search2",
            post(move |uri: Uri| async move {
                let query = uri.query().unwrap_or_default();
                if query.contains("&page=1&") {
                    std::future::pending::<()>().await;
                }
                let index = if query.contains("&page=2&") { 1 } else { 2 };
                Json(json!({"code": 0, "data": pages[index]}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (mut ctx, mut messages) = crate::common::test_context("yunso")?;
        ctx.http = Arc::new(pansou_net::Http::new(4)?);
        ctx.background_deadline = Instant::now() + Duration::from_secs(1);
        assert!(matches!(
            run(&ctx, "电影", &base).await,
            Err(PluginError::Timeout)
        ));
        crate::common::compare_fixture(messages.try_recv()?.1, fixture["results"].clone())?;
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn empty_post_three_pages_and_best_share_match_go()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/yunso_go.json"))?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let origin = base.origin().ascii_serialization();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let pages = fixture["pages"].clone();
        let app = Router::new().route(
            "/api/Core/search2",
            post(move |uri: Uri, headers: HeaderMap, body: String| async move {
                assert!(body.is_empty() && !headers.contains_key("content-type"));
                assert_eq!(headers["origin"], origin);
                assert_eq!(headers["x-requested-with"], "XMLHttpRequest");
                let term = "%E7%94%B5%E5%BD%B1";
                assert_eq!(headers["referer"], format!("{origin}/index/user/s?wd={term}"));
                let query = uri.query().unwrap_or_default();
                let page = (1..=3).find(|n| {
                    query == format!(
                        "limit=30&mode=90002&page={n}&requestID=&scope_content=0&screen_filetype=&stype=&uk=&wd={term}"
                    )
                }).unwrap_or_default();
                assert_ne!(page, 0);
                let pass = count.fetch_add(1, Ordering::Relaxed) / 3;
                if pass == 1 && page == 2 {
                    return Json(json!({"code":429.2, "msg":"搜索繁忙，请稍后再试", "data":""}));
                }
                let data = match pass {
                    2 => json!(""),
                    3 => json!("<h1>service unavailable</h1>"),
                    _ => pages[page - 1].clone(),
                };
                Json(json!({"code": 0, "data": data}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context("yunso")?;
        run(&ctx, "电影", &base).await?;
        crate::common::compare_fixture(messages.try_recv()?.1, fixture["results"].clone())?;
        assert!(Yunso.independent_details());
        assert!(matches!(
            run(&ctx, "电影", &base).await,
            Err(PluginError::RateLimited)
        ));
        let partial = messages.try_recv()?.1;
        assert_eq!(partial.len(), 2);
        assert_eq!(partial[1].unique_id, "yunso-q1");
        run(&ctx, "电影", &base).await?;
        assert!(matches!(
            run(&ctx, "电影", &base).await,
            Err(PluginError::Invalid)
        ));
        assert!(messages.try_recv().is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 10);
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        server.abort();
        Ok(())
    }
}
