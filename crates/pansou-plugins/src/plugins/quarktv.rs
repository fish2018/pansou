use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME,
    html::{CHROME_124, Item, add_unique, clean, document, local_date, numeric_html_id},
    matches_keywords, query_password, valid_target,
};
use async_trait::async_trait;
use dom_query::Document;
use encoding_rs::UTF_8;
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record, link_type};
use pansou_net::{Body, JsonHeaders};
use serde::Deserialize;
use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::{sleep, timeout, timeout_at};
use url::Url;

const BASE: &str = "https://www.quarktv.com/";
const ACCEPT: &str =
    "text/html,application/xhtml+xml,application/xml;q=0.9,application/json,text/plain,*/*";

#[derive(Deserialize)]
struct Post {
    #[serde(deserialize_with = "crate::common::bounded_list")]
    resources: Vec<Resource>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Resource {
    cls: String,
    url: String,
    qrcode: Option<String>,
}

impl Resource {
    fn kind(&self, url: &Url) -> &'static str {
        if url.scheme() == "magnet" {
            return "magnet";
        }
        if let kind @ ("quark" | "baidu" | "uc" | "xunlei" | "aliyun") = link_type(url) {
            return kind;
        }
        match self.cls.trim().to_ascii_lowercase().as_str() {
            "quark" => "quark",
            "baidu" => "baidu",
            "uc" => "uc",
            "xunlei" => "xunlei",
            "aliyun" | "alipan" | "ali" => "aliyun",
            _ => "other",
        }
    }
}

fn listing(base: &Url, doc: &Document) -> Result<Vec<Item>, PluginError> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let articles = doc.select("article.excerpt");
    for article in articles.iter() {
        let anchor = article.select_single("header h2 a");
        let title = clean(&anchor.text());
        let Ok(url) = base.join(&anchor.attr_or("href", "")) else {
            continue;
        };
        let Some(id) = numeric_html_id(&url) else {
            continue;
        };
        if title.is_empty() || !valid_target(base, &url) || !seen.insert(id.to_owned()) {
            continue;
        }
        if items.len() >= 100 {
            return Err(PluginError::Budget);
        }
        let raw = clean(&article.select_single("div.meta time").text());
        let datetime = OffsetDateTime::parse(&raw, &Rfc3339)
            .ok()
            .and_then(|date| date.format(&Rfc3339).ok())
            .or_else(|| local_date(&raw))
            .unwrap_or_else(|| {
                OffsetDateTime::now_utc()
                    .format(&Rfc3339)
                    .unwrap_or_default()
            });
        let mut row = Record {
            unique_id: format!("quarktv-{id}"),
            title,
            datetime,
            content: clean(&article.select("p.note").text()),
            ..Default::default()
        };
        let image = article.select_single("a.focus img");
        if let Some(src) = image.attr("data-src").or_else(|| image.attr("src")) {
            add_unique(&mut row.images, src.trim().into());
        }
        add_unique(
            &mut row.tags,
            clean(&article.select("div.meta a.cat").text()),
        );
        items.push(Item { url, row });
    }
    if items.is_empty()
        && (!articles.is_empty()
            || doc
                .select_single(".noresult, .no-results, .search-no-results, .content")
                .is_empty())
    {
        return Err(PluginError::Invalid);
    }
    Ok(items)
}

fn resources(
    row: &mut Record,
    bytes: &[u8],
    budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<(), PluginError> {
    let post: Post = serde_json::from_slice(bytes)?;
    let mut seen = HashSet::new();
    let media_tags = budget
        .map(|budget| {
            if post.resources.len() == 1 {
                crate::common::media_tags::shared(budget, &row.title, &row.content, &[])
                    .unwrap_or_default()
                    .tags()
            } else {
                pansou_core::MediaEvidence::default().tags()
            }
        })
        .unwrap_or_default();
    for resource in &post.resources {
        let raw = resource.url.trim();
        let Ok(url) = Url::parse(raw) else { continue };
        if !matches!(url.scheme(), "http" | "https" | "magnet") {
            continue;
        }
        let kind = resource.kind(&url);
        if !seen.insert((kind, raw)) {
            continue;
        }
        row.links.push(Link {
            media_tags,
            kind: kind.into(),
            url: raw.into(),
            password: query_password(&url, &["pwd", "passcode", "code"]),
            datetime: ZERO_TIME.into(),
            ..Default::default()
        });
        if let Some(qr) = &resource.qrcode {
            add_unique(&mut row.images, qr.trim().into());
        }
    }
    Ok(())
}

async fn fetch(
    ctx: &SearchContext,
    limited: &AtomicBool,
    url: &Url,
    referer: &Url,
    seconds: u64,
) -> Result<Body, PluginError> {
    let headers = JsonHeaders {
        referer: referer.as_str(),
        user_agent: CHROME_124,
        language: "zh-CN,zh;q=0.9,en;q=0.8",
        send_origin: false,
        no_cache: false,
    };
    for attempt in 0..3 {
        // Share backpressure only within this search. Already dispatched requests
        // may still yield complete records, but no new step should start on 429.
        if limited.load(Ordering::Relaxed) {
            return Err(PluginError::RateLimited);
        }
        let request = ctx
            .http
            .request_feed(url.clone(), headers, None, ACCEPT, 4 << 20);
        let error = match timeout(Duration::from_secs(seconds), request).await {
            Ok(Ok(body)) if body.status == 200 => return Ok(body),
            Ok(Ok(_)) => PluginError::Invalid,
            Ok(Err(pansou_net::Error::RateLimited)) => {
                limited.store(true, Ordering::Relaxed);
                return Err(PluginError::RateLimited);
            }
            Ok(Err(error @ pansou_net::Error::Http(_))) => error.into(),
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => PluginError::Timeout,
        };
        if attempt == 2 {
            return Err(error);
        }
        sleep(Duration::from_millis(200 << attempt)).await;
    }
    Err(PluginError::Invalid)
}

async fn detail(
    ctx: &SearchContext,
    limited: &AtomicBool,
    base: &Url,
    mut item: Item,
) -> Result<Record, PluginError> {
    // Release the HTML response and parser permits before requesting the resource list.
    let post_id = {
        let body = fetch(ctx, limited, &item.url, base, 10).await?;
        let doc = document(&body.bytes, UTF_8)?;
        for selector in ["div.postkit_art div.intro", "article.article-content"] {
            let text = clean(&doc.select(selector).text());
            if !text.is_empty() {
                item.row.content = text;
                break;
            }
        }
        let id = doc.select_single("div.postkit").attr_or("data-postid", "");
        if id.trim().is_empty() {
            numeric_html_id(&item.url)
                .ok_or(PluginError::Invalid)?
                .to_owned()
        } else {
            id.trim().to_owned()
        }
    };
    let mut api = base.join("wp-json/postkit/v1/pan_view")?;
    let visitor = format!("pk_{}", OffsetDateTime::now_utc().unix_timestamp_nanos());
    api.query_pairs_mut()
        .append_pair("post_id", &post_id)
        .append_pair("visitor_id", &visitor);
    let body = fetch(ctx, limited, &api, &item.url, 10).await?;
    resources(&mut item.row, &body.bytes, ctx.tag_budget().as_deref_mut())?;
    Ok(item.row)
}

async fn run(ctx: &SearchContext, base: &Url, keyword: &str) -> Result<(), PluginError> {
    let mut url = base.clone();
    url.query_pairs_mut().append_pair("s", keyword);
    let limited = AtomicBool::new(false);
    let mut items = {
        let body = fetch(ctx, &limited, &url, base, 15).await?;
        listing(base, &document(&body.bytes, UTF_8)?)?
    };
    let keyword = keyword.to_lowercase();
    // Spend the first requests on title matches. A summary alone can match
    // a query even though the merged view will discard the resulting link.
    items.sort_by_cached_key(|item| !item.row.title.to_lowercase().contains(&keyword));
    let mut jobs = stream::iter(items)
        .map(|item| detail(ctx, &limited, base, item))
        .buffer_unordered(4);
    let mut failure = None;
    while let Some(result) = jobs.next().await {
        match result {
            Ok(row) if !row.links.is_empty() && matches_keywords(&row, &keyword) => {
                ctx.publish(vec![row]).await?
            }
            Ok(_) => (),
            Err(PluginError::Budget) => return Err(PluginError::Budget),
            Err(error) => failure = Some(error),
        }
    }
    if limited.load(Ordering::Relaxed) {
        return Err(PluginError::RateLimited);
    }
    failure.map_or(Ok(()), Err)
}

pub struct QuarkTv;

#[cfg(test)]
#[test]
fn resource_type_comes_from_the_url_not_is_bt() -> Result<(), Box<dyn std::error::Error>> {
    let resource: Resource = serde_json::from_str(
        r#"{
            "cls": "magnet",
            "url": "https://pan.xunlei.com/s/demo?pwd=bct6",
            "is_bt": true
        }"#,
    )?;
    assert_eq!(
        resource.kind(&Url::parse("https://pan.xunlei.com/s/demo?pwd=bct6")?),
        "xunlei"
    );
    assert_eq!(
        resource.kind(&Url::parse(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
        )?),
        "magnet"
    );
    Ok(())
}

#[async_trait]
impl AsyncPlugin for QuarkTv {
    fn name(&self) -> &str {
        "quarktv"
    }
    fn cache_version(&self) -> &str {
        "2"
    }
    fn priority(&self) -> u8 {
        2
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let base = Url::parse(BASE)?;
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(ctx.background_deadline, run(ctx,&base,keyword)) => result.map_err(|_|PluginError::Timeout)?,
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn replay_go_with_retries_and_post_id_override() -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        Router,
        http::{HeaderMap, StatusCode, Uri},
        routing::get,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/fixtures/quarktv_go.json"))?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
    let pages = fixture["pages"].clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let origin = base.clone();
    let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
        let mut page = pages[uri.path()]
            .as_str()
            .unwrap_or_default()
            .replace(BASE, origin.as_str());
        let mut status = StatusCode::OK;
        if uri.path() == "/" {
            assert_eq!(uri.query(), Some("s=%E4%BB%99%E9%80%86"));
            if counter.fetch_add(1, Ordering::Relaxed) < 2 {
                status = StatusCode::BAD_GATEWAY;
                page.clear();
            }
        } else if uri.path().contains("pan_view") {
            assert_eq!(headers["referer"], format!("{origin}123.html"));
            assert!(
                uri.query()
                    .is_some_and(|q| q.starts_with("post_id=321&visitor_id=pk_"))
            );
        }
        async move { (status, page) }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let (ctx, mut rx) = crate::common::test_context("quarktv")?;
    let result = run(&ctx, &base, "仙逆").await;
    server.abort();
    result?;
    assert_eq!(attempts.load(Ordering::Relaxed), 3);
    crate::common::compare_fixture(rx.try_recv()?.1, fixture["results"].clone())?;
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn rate_limit_stops_the_next_request_and_all_retries()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{Router, http::StatusCode, routing::get};
    use std::sync::{Arc, atomic::AtomicUsize};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let app = Router::new().route(
        "/",
        get(move || async move {
            counter.fetch_add(1, Ordering::Relaxed);
            (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "60")])
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let (ctx, _rx) = crate::common::test_context("quarktv")?;
    let limited = AtomicBool::new(false);
    for gate in [&limited, &limited, &AtomicBool::new(false)] {
        assert!(matches!(
            fetch(&ctx, gate, &url, &url, 10).await,
            Err(PluginError::RateLimited)
        ));
        assert!(gate.load(Ordering::Relaxed));
    }
    server.abort();
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    Ok(())
}
