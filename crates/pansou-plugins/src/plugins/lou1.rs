use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME, bounded_list,
    html::{date_from_fields, document, escaped},
    matches_keywords,
};
use async_trait::async_trait;
use dom_query::{Document, Selection};
use encoding_rs::UTF_8;
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record};
use pansou_net::JsonHeaders;
use regex::Regex;
use serde::Deserialize;
use std::{collections::HashSet, sync::LazyLock, time::Duration};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::timeout_at;
use url::Url;

const BASE: &str = "http://www.1lou.me/";
const AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Safari/537.36";
pub struct Lou1;

#[derive(Deserialize)]
struct Response {
    ok: bool,
    data: Hits,
}
#[derive(Deserialize)]
struct Hits {
    #[serde(deserialize_with = "bounded_list")]
    hits: Vec<Hit>,
}
#[derive(Deserialize)]
struct Hit {
    fid: Option<u32>,
    files: Option<u32>,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    thread_url: String,
}

fn threads(body: &[u8], base: &Url) -> Result<Vec<(Url, Record)>, PluginError> {
    static ID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"thread-([0-9]+)").unwrap_or_else(|e| panic!("{e}")));
    let response: Response = serde_json::from_slice(body)?;
    if !response.ok {
        return Err(PluginError::Invalid);
    }
    let mut items = Vec::new();
    let mut attachments = Vec::new();
    let mut seen = HashSet::new();
    for hit in response.data.hits {
        let title = hit.subject.trim();
        let href = hit.thread_url.trim();
        if title.is_empty() || href.is_empty() {
            continue;
        }
        let Ok(mut url) = base.join(href) else {
            continue;
        };
        url.set_fragment(None);
        if url.origin() != base.origin()
            || !url.username().is_empty()
            || url.password().is_some()
            || !seen.insert(url.clone())
        {
            continue;
        }
        let id = ID
            .captures(url.as_str())
            .map(|m| m[1].to_owned())
            .unwrap_or_else(|| crc32fast::hash(url.as_str().as_bytes()).to_string());
        // The current endpoint returns 50 hits even for page_size=12. The
        // movie/TV attachment forums (1–4) can fill that entire prefix with
        // torrents. Prefer share posts, keeping attachments as a fallback.
        let target = if matches!(hit.fid, Some(1..=4)) && hit.files.is_some_and(|n| n > 0) {
            &mut attachments
        } else {
            &mut items
        };
        if target.len() >= 12 {
            continue;
        }
        target.push((
            url,
            Record {
                unique_id: format!("lou1-{id}"),
                title: title.into(),
                ..Default::default()
            },
        ));
        if items.len() == 12 {
            break;
        }
    }
    if items.is_empty() {
        items = attachments;
    }
    if items.is_empty() {
        return Err(PluginError::Invalid);
    }
    Ok(items)
}

fn classify(raw: &str) -> Option<(&'static str, String)> {
    static PATTERNS: LazyLock<[(&str, Regex); 9]> = LazyLock::new(|| {
        [
        ("quark",r"https?://pan\.quark\.cn/[sg]/[0-9A-Za-z]+"),
        ("baidu",r"https?://pan\.baidu\.com/s/[0-9A-Za-z_?=&-]+"),
        ("xunlei",r"https?://pan\.xunlei\.com/s/[0-9A-Za-z_?=&-]+"),
        ("aliyun",r"https?://(?:www\.)?(?:aliyundrive|alipan)\.com/s/[0-9A-Za-z]+"),
        ("uc",r"https?://drive\.uc\.cn/s/[0-9A-Za-z]+"),
        ("123",r"https?://(?:www\.)?123(?:pan\.(?:com|cn)|(?:684|685|912|592)\.com)/s/[0-9A-Za-z]+"),
        ("pikpak",r"https?://(?:www\.)?mypikpak\.com/s/[0-9A-Za-z]+"),
        ("magnet",r"magnet:\?xt=urn:btih:[0-9A-Za-z]+"),
        ("ed2k",r#"ed2k://[^\s<>"']+"#),
    ].map(|(kind,raw)|(kind,Regex::new(raw).unwrap_or_else(|e|panic!("{e}"))))
    });
    let raw = raw.trim();
    if raw.trim_start_matches('/').starts_with("attach-download-") {
        return Some(("others", format!("{BASE}{}", raw.trim_start_matches('/'))));
    }
    PATTERNS
        .iter()
        .find_map(|(kind, re)| Some((*kind, re.find(raw)?.as_str().into())))
}

fn password(text: &str) -> Option<String> {
    static PATTERNS: LazyLock<[Regex; 4]> = LazyLock::new(|| {
        [
            r"提取码[:：]?\s*([0-9A-Za-z]+)",
            r"密码[:：]?\s*([0-9A-Za-z]+)",
            r"pwd\s*[=:：]\s*([0-9A-Za-z]+)",
            r"code\s*[=:：]\s*([0-9A-Za-z]+)",
        ]
        .map(|p| Regex::new(p).unwrap_or_else(|e| panic!("{e}")))
    });
    PATTERNS
        .iter()
        .find_map(|re| Some(re.captures(text)?[1].into()))
}

fn anchor_password(a: &Selection<'_>) -> Option<String> {
    let parent = a.parent();
    password(&a.text())
        .or_else(|| password(&a.attr_or("title", "")))
        .or_else(|| password(&parent.text()))
        .or_else(|| password(&parent.next_sibling().text()))
        .or_else(|| password(&a.next_sibling().text()))
}

fn post_date(raw: &str) -> String {
    static LOCAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([0-9]{4})[-/]([0-9]{1,2})[-/]([0-9]{1,2}) ([0-9]{2}):([0-9]{2})$")
            .unwrap_or_else(|e| panic!("{e}"))
    });
    if let Some(date) = LOCAL.captures(raw).and_then(date_from_fields) {
        return date;
    }
    OffsetDateTime::parse(raw, &Rfc3339)
        .unwrap_or_else(|_| OffsetDateTime::now_utc())
        .format(&Rfc3339)
        .unwrap_or_default()
}

fn detail(
    doc: &Document,
    mut row: Record,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Record, PluginError> {
    static URL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"https?://[^\s<>"']+"#).unwrap_or_else(|e| panic!("{e}")));
    let mut content = doc.select("div.message[isfirst='1']");
    if content.is_empty() {
        content = doc.select(".message");
    }
    if content.is_empty() {
        content = doc.select("html");
    }
    content.select("script, style").remove();
    let text = content.text();
    row.content = doc
        .select_single("meta[name='description']")
        .attr_or("content", "")
        .trim()
        .to_owned();
    if row.content.is_empty() {
        row.content = text.trim().chars().take(200).collect();
    }
    row.datetime = post_date(doc.select_single(".card-thread span.date").text().trim());
    let mut seen = HashSet::new();
    for tag in doc.select(".breadcrumb a, h4 a.badge").iter() {
        let text = tag.text();
        let text = text.trim();
        if !text.is_empty() && text != "首页" && seen.insert(text.to_owned()) {
            row.tags.push(text.into());
        }
    }
    seen.clear();
    let mut remaining = (1usize << 20)
        .checked_sub(row.payload_bytes())
        .ok_or(PluginError::Budget)?;
    let mut evidence = crate::common::media_tags::LinkEvidence::default();
    let mut add =
        |raw: &str, anchor: Option<&Selection<'_>>, context: &str| -> Result<(), PluginError> {
            let Some((kind, url)) = classify(raw) else {
                return Ok(());
            };
            if let (Some(budget), Some(anchor)) = (&mut budget, anchor) {
                let local = anchor.text();
                evidence.observe(&url, "", budget.read(&local, 512));
            }
            if !seen.insert(url.clone()) {
                return Ok(());
            }
            if row.links.len() >= 256 {
                return Err(PluginError::Budget);
            }
            let password = match anchor {
                Some(a) => anchor_password(a),
                None => password(context),
            }
            .unwrap_or_default();
            remaining = remaining
                .checked_sub(url.len() + password.len() + Link::PAYLOAD_SIZE)
                .ok_or(PluginError::Budget)?;
            row.links.push(Link {
                kind: kind.into(),
                url,
                password,
                datetime: ZERO_TIME.into(),
                ..Default::default()
            });
            Ok(())
        };
    for a in content.select("a[href]").iter() {
        add(&a.attr_or("href", ""), Some(&a), "")?;
    }
    for found in URL.find_iter(&text) {
        let left = text.ceil_char_boundary(found.start().saturating_sub(80));
        let right = text.floor_char_boundary((found.end() + 80).min(text.len()));
        add(found.as_str(), None, &text[left..right])?;
    }
    if let Some(budget) = budget {
        let fallback = (!pansou_core::restricted_media_scope(&text) && row.links.len() == 1)
            .then(|| budget.read(&row.title, 512))
            .flatten();
        evidence.apply_by_url(&mut row.links, fallback);
    }
    Ok(row)
}

async fn search_threads(
    ctx: &SearchContext,
    base: &Url,
    keyword: &str,
) -> Result<Vec<(Url, Record)>, PluginError> {
    let search = base.join(&format!(
        "search/api/search.php?page=1&page_size=12&q={}&sort=newest",
        escaped(keyword, UTF_8, true)?
    ))?;
    let referer = base.join("search/")?;
    let headers = JsonHeaders {
        referer: referer.as_str(),
        user_agent: AGENT,
        language: "zh-CN,zh;q=0.9,en;q=0.8",
        send_origin: false,
        no_cache: false,
    };
    let body = ctx
        .get_with_retry(Duration::from_secs(3), || {
            ctx.http
                .request_feed(search.clone(), headers, None, "application/json", 4 << 20)
        })
        .await?;
    threads(&body.bytes, base)
}

async fn run(ctx: &SearchContext, keyword: &str, base: &Url) -> Result<(), PluginError> {
    let keyword = keyword.trim();
    if keyword.is_empty() {
        return Err(PluginError::Invalid);
    }
    let items = search_threads(ctx, base, keyword).await?;
    let lower = keyword.to_lowercase();
    let mut results = stream::iter(items)
        .map(|(url, row)| async move {
            let body = ctx
                .get_with_retry(Duration::from_secs(2), || {
                    ctx.http
                        .request_html(url.clone(), base, AGENT, None, None, 4 << 20)
                })
                .await?;
            detail(
                &document(&body.bytes, UTF_8)?,
                row,
                ctx.tag_budget().as_deref_mut(),
            )
        })
        .buffer_unordered(3);
    let mut failure = None;
    let mut found = false;
    while let Some(result) = results.next().await {
        match result {
            Ok(row) if !row.links.is_empty() => {
                found = true;
                if matches_keywords(&row, &lower) {
                    ctx.publish(vec![row]).await?;
                }
            }
            Ok(_) => (),
            Err(err) if err.stops_details(true) => return Err(err),
            Err(err) => failure = Some(err),
        }
    }
    if let Some(err) = failure {
        return Err(err);
    }
    if !found {
        return Err(PluginError::Invalid);
    }
    Ok(())
}

#[async_trait]
impl AsyncPlugin for Lou1 {
    fn name(&self) -> &str {
        "lou1"
    }
    fn cache_version(&self) -> &str {
        "2"
    }
    fn priority(&self) -> u8 {
        1
    }
    fn independent_details(&self) -> bool {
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
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::{net::TcpListener, sync::Notify};

    #[test]
    fn cloud_threads_after_attachment_prefix_are_not_cut_off()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = Url::parse(BASE)?;
        let mut hits: Vec<_> = (1..=15)
            .map(|n| {
                serde_json::json!({
                    "fid": 3, "files": 1, "subject": "电影", "thread_url": format!("thread-{n}.htm")
                })
            })
            .collect();
        let response =
            |hits: &[Value]| serde_json::json!({"ok":true, "data":{"hits":hits}}).to_string();
        assert_eq!(threads(response(&hits).as_bytes(), &base)?.len(), 12);
        hits.push(serde_json::json!({"fid":13, "files":1, "subject":"电影", "thread_url":"thread-16.htm"}));
        hits.push(
            serde_json::json!({"fid":3, "files":0, "subject":"电影", "thread_url":"thread-17.htm"}),
        );
        let found = threads(response(&hits).as_bytes(), &base)?;
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].1.unique_id, "lou1-16");
        assert_eq!(found[1].1.unique_id, "lou1-17");
        Ok(())
    }

    #[tokio::test]
    async fn listing_does_not_retry_rejections() -> Result<(), Box<dyn std::error::Error>> {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().fallback(get(move || async move {
            count.fetch_add(1, Ordering::Relaxed);
            StatusCode::FORBIDDEN
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, _messages) = crate::common::test_context(Lou1.name())?;
        assert!(search_threads(&ctx, &base, "电影").await.is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn publishes_finished_detail_while_first_post_is_pending()
    -> Result<(), Box<dyn std::error::Error>> {
        let first_started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let app = Router::new()
            .route(
                "/search/api/search.php",
                get(|| async {
                    r#"{"ok":true,"data":{"hits":[{"subject":"仙逆慢帖","thread_url":"/thread-1.htm"},{"subject":"仙逆快帖","thread_url":"/thread-2.htm"}]}}"#
                }),
            )
            .route(
                "/thread-1.htm",
                get({
                    let first_started = first_started.clone();
                    let release_first = release_first.clone();
                    move || async move {
                        first_started.notify_one();
                        release_first.notified().await;
                        StatusCode::NOT_FOUND
                    }
                }),
            )
            .route(
                "/thread-2.htm",
                get(|| async {
                    "<div class='message'><a href='https://pan.quark.cn/s/Fast'>仙逆</a></div>"
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (mut ctx, mut messages) = crate::common::test_context(Lou1.name())?;
        ctx.http = Arc::new(pansou_net::Http::new(4)?);

        let observe = async {
            first_started.notified().await;
            let (_, rows) = messages.recv().await.ok_or("publisher closed")?;
            release_first.notify_one();
            Ok::<_, &str>(rows)
        };
        let result = timeout_at(ctx.background_deadline, async {
            tokio::join!(run(&ctx, "仙逆", &base), observe)
        })
        .await;
        server.abort();

        let (search, rows) = result?;
        let rows = rows?;
        assert!(search.is_err());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].unique_id, "lou1-2");
        assert_eq!(rows[0].links[0].url, "https://pan.quark.cn/s/Fast");
        assert!(messages.try_recv().is_err());
        assert_eq!(ctx.http.limits().available_attempts(), 4);
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        Ok(())
    }

    #[tokio::test]
    async fn retry_and_partial_failure_keep_first_post_from_go_fixture()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/lou1_go.json"))?;
        let mut pages = fixture["pages"].clone();
        let mut listing: Value =
            serde_json::from_str(pages["/search/api/search.php"].as_str().unwrap_or_default())?;
        listing["data"]["hits"]
            .as_array_mut()
            .ok_or("lou1 fixture has no hits array")?
            .push(serde_json::json!({
                "subject": "仙逆失效详情", "thread_url": "/thread-999.htm"
            }));
        pages["/search/api/search.php"] = listing.to_string().into();
        let pages = Arc::new(pages);
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
            assert_eq!(headers["user-agent"], AGENT);
            let n = counter.fetch_add(1, Ordering::Relaxed);
            if n < 2 {
                assert_eq!(headers["accept"], "application/json");
                assert!(
                    headers["referer"]
                        .to_str()
                        .is_ok_and(|v| v.ends_with("/search/"))
                );
                assert_eq!(
                    uri.query(),
                    Some("page=1&page_size=12&q=%E4%BB%99%E9%80%86&sort=newest")
                );
            }
            let body = pages[uri.path()].as_str().map(str::to_owned);
            async move {
                match (n, body) {
                    (0, _) => (StatusCode::BAD_GATEWAY, String::new()),
                    (_, Some(body)) => (StatusCode::OK, body),
                    (_, None) => (StatusCode::NOT_FOUND, String::new()),
                }
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context(Lou1.name())?;
        assert!(run(&ctx, "仙逆", &base).await.is_err());
        assert!(Lou1.independent_details());
        crate::common::compare_fixture(messages.try_recv()?.1, fixture["results"].clone())?;
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        assert_eq!(ctx.http.limits().available_attempts(), 1);
        server.abort();
        Ok(())
    }

    #[test]
    fn rejects_empty_or_foreign_threads_and_bounds_text() -> Result<(), PluginError> {
        let base = Url::parse(BASE)?;
        for body in [
            r#"{"ok":true,"data":{"hits":[]}}"#,
            r#"{"ok":true,"data":{"hits":[{"subject":"test","thread_url":"//other.example/thread-2.htm"}]}}"#,
            r#"{"ok":false,"data":{"hits":[]}}"#,
        ] {
            assert!(threads(body.as_bytes(), &base).is_err());
        }
        let html = format!(
            "<div class='message'>{}<p><a href='/attach-download-21.htm'>附件</a></p><p>提取码：XY89</p></div>",
            "字".repeat(300)
        );
        let row = detail(&Document::from(html.as_str()), Record::default(), None)?;
        assert_eq!(row.content.chars().count(), 200);
        assert_eq!(row.links[0].password, "XY89");
        assert_eq!(
            row.links[0].url,
            "http://www.1lou.me/attach-download-21.htm"
        );
        Ok(())
    }
}
