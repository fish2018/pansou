use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME,
    html::{CHROME_124, HtmlRequest, clean_entities, document, local_timestamp},
    matches_keywords,
};
use async_trait::async_trait;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use dom_query::{Document, Selection};
use encoding_rs::UTF_8;
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record, link_type};
use regex::Regex;
use std::{
    collections::HashSet,
    sync::{LazyLock, atomic::Ordering},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::timeout_at;
use url::Url;

pub struct Xiaoyu;

fn decode_url(encoded: &str) -> Option<String> {
    let encoded = encoded.trim();
    let engine = if encoded.ends_with('=') {
        STANDARD
    } else {
        STANDARD_NO_PAD
    };
    let decoded = String::from_utf8(engine.decode(encoded).ok()?).ok()?;
    let value = decoded.trim();
    if value.is_empty() {
        return None;
    }
    if value.contains("://") {
        Some(value.into())
    } else {
        Some(format!("https://{}", value.trim_start_matches('/')))
    }
}

fn clean_password(raw: &str) -> &str {
    raw.trim()
        .trim_matches(|c| "#，,。.;；:：()（）[]【】".contains(c))
}

fn password(declared: &str, url: &Url, copy: &str) -> String {
    let value = clean_password(declared);
    if !value.is_empty() {
        return value.into();
    }
    for key in ["pwd", "password", "code"] {
        if let Some((_, value)) = url.query_pairs().find(|(name, _)| name == key) {
            let value = clean_password(&value);
            if !value.is_empty() {
                return value.into();
            }
        }
    }
    for marker in [
        "提取码:",
        "提取码：",
        "访问码:",
        "访问码：",
        "密码:",
        "密码：",
    ] {
        if let Some(value) = copy
            .split_once(marker)
            .and_then(|(_, tail)| tail.split_whitespace().next())
        {
            return clean_password(value).into();
        }
    }
    String::new()
}

fn timestamp(raw: &str) -> Option<String> {
    if raw.as_bytes().get(10) != Some(&b' ') {
        return None;
    }
    let value = OffsetDateTime::parse(&format!("{}Z", raw.replace(' ', "T")), &Rfc3339).ok()?;
    local_timestamp(value.date().with_time(value.time()))
}

fn record(item: &Selection<'_>) -> Option<Record> {
    static URL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"https?://[^\s"'<>]+"#).unwrap_or_else(|e| panic!("{e}")));
    let open = item.select_single(".name a.open");
    let title = clean_entities(&open.text());
    if title.is_empty() {
        return None;
    }
    let copy = item
        .select_single("a.copy[data-code]")
        .attr_or("data-code", "");
    let copy = html_escape::decode_html_entities(&copy);
    let decoded = decode_url(&open.attr_or("data-url", ""));
    let raw = decoded
        .as_deref()
        .or_else(|| URL.find(&copy).map(|m| m.as_str()))?;
    let url = Url::parse(html_escape::decode_html_entities(raw).trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    match url.host_str()? {
        "pan.quark.cn"
        | "pan.baidu.com"
        | "pan.xunlei.com"
        | "drive.uc.cn"
        | "www.alipan.com"
        | "alipan.com"
        | "www.aliyundrive.com"
        | "aliyundrive.com"
        | "cloud.189.cn"
        | "115.com"
        | "115cdn.com"
        | "www.123pan.com"
        | "123pan.com"
        | "www.123684.com"
        | "123684.com"
        | "caiyun.139.com"
        | "mypikpak.com" => (),
        _ => return None,
    }
    let password = password(&open.attr_or("data-code", ""), &url, &copy);
    let mut id = clean_entities(&open.attr_or("data-id", ""));
    if id.is_empty() {
        id = crate::common::sha256_hex(&format!("{title}\0{url}"));
        id.truncate(16);
    }
    let unique_id = format!("xiaoyu-{id}");
    let tips = item.select(".atips");
    let datetime = timestamp(&clean_entities(&tips.first().text())).unwrap_or_else(|| {
        OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_default()
    });
    let content = tips
        .get(1)
        .map(|s| clean_entities(&s.text()))
        .unwrap_or_default();
    let content = content
        .strip_prefix("【内容】：")
        .unwrap_or(&content)
        .trim();
    Some(Record {
        message_id: unique_id.clone(),
        unique_id,
        datetime,
        content: content.into(),
        links: vec![Link {
            media_tags: Default::default(),
            kind: link_type(&url).into(),
            url: url.into(),
            password,
            work_title: title.clone(),
            datetime: ZERO_TIME.into(),
        }],
        title,
        ..Default::default()
    })
}

fn page_count(doc: &Document) -> usize {
    doc.select(".count strong")
        .get(1)
        .and_then(|node| {
            let text = node.text();
            let (_, total) = text.split_once('/')?;
            total.trim().parse::<usize>().ok()
        })
        .unwrap_or(1)
        .clamp(1, 10)
}

async fn page(
    ctx: &SearchContext,
    base: &Url,
    keyword: &str,
    number: usize,
) -> Result<(usize, Vec<Record>), PluginError> {
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|_| PluginError::Invalid)?
        .push("s")
        .push(&number.to_string())
        .push(keyword);
    let request = HtmlRequest {
        base,
        user_agent: CHROME_124,
        cache_control: None,
        max_bytes: 2 << 20,
        retry_ms: &[200, 400],
        seconds: 15,
    };
    let body = request.fetch(ctx, &url, None).await?;
    let doc = document(&body.bytes, UTF_8)?;
    if doc.select_single(".search-list").is_empty() {
        return Err(PluginError::Invalid);
    }
    let items = doc.select(".search-list .item");
    if items.length() > 512 {
        return Err(PluginError::Budget);
    }
    // A completed later page can wait in the ordered stream for earlier requests.
    let mut remaining = ctx.remaining_bytes.load(Ordering::Relaxed);
    let mut rows = Vec::new();
    for row in items.iter().filter_map(|item| record(&item)) {
        remaining = remaining
            .checked_sub(row.payload_bytes())
            .ok_or(PluginError::Budget)?;
        rows.push(row);
    }
    Ok((page_count(&doc), rows))
}

impl Xiaoyu {
    async fn run(ctx: &SearchContext, keyword: &str, base: &Url) -> Result<(), PluginError> {
        let keyword = clean_entities(keyword);
        if keyword.is_empty() {
            return Ok(());
        }
        let (count, first) = page(ctx, base, &keyword, 1).await?;
        // Preserve first-page precedence while fetching later pages concurrently.
        let rest = stream::iter(2..=count)
            .map(|n| page(ctx, base, &keyword, n))
            .buffered(5);
        let mut pages = stream::iter([Ok((count, first))]).chain(rest);
        let lower = keyword.to_lowercase();
        let mut seen = HashSet::new();
        let mut remaining = ctx.remaining_bytes.load(Ordering::Relaxed);
        let mut failure = None;
        while let Some(result) = pages.next().await {
            let (_, rows) = match result {
                Ok(page) => page,
                Err(PluginError::Budget) => return Err(PluginError::Budget),
                Err(err) => {
                    failure = Some(err);
                    continue;
                }
            };
            let mut output = Vec::new();
            for row in rows {
                let link = &row.links[0];
                if !seen.insert((link.url.clone(), link.password.clone())) {
                    continue;
                }
                remaining = remaining
                    .checked_sub(
                        link.url.len() + link.password.len() + size_of::<(String, String)>(),
                    )
                    .ok_or(PluginError::Budget)?;
                if matches_keywords(&row, &lower) {
                    output.push(row);
                }
            }
            if !output.is_empty() {
                ctx.publish(output).await?;
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[async_trait]
impl AsyncPlugin for Xiaoyu {
    fn name(&self) -> &str {
        "xiaoyu"
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let base = Url::parse("https://xykmovie.com/")?;
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(ctx.background_deadline, Self::run(ctx, keyword, &base)) => result.map_err(|_| PluginError::Timeout)?,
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
    use std::sync::{Arc, atomic::AtomicUsize};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn paged_search_matches_go_and_keeps_partial_pages()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/xiaoyu_go.json"))?;
        let pages = Arc::new(fixture["pages"].clone());
        let counts = Arc::new([const { AtomicUsize::new(0) }; 3]);
        let requests = counts.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let referer = base.to_string();
        let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
            assert_eq!(headers["referer"], referer);
            assert!(uri.path().ends_with("/%E4%BB%99%E9%80%86"));
            let index = match uri.path().as_bytes()[3] {
                b'1' => 0,
                b'2' => 1,
                b'3' => 2,
                _ => panic!("unexpected page"),
            };
            let attempt = requests[index].fetch_add(1, Ordering::Relaxed);
            let body = pages[index].as_str().unwrap_or_default().to_owned();
            async move {
                match (index, attempt) {
                    (0, 0) => (StatusCode::BAD_GATEWAY, String::new()),
                    (1, 1) => (StatusCode::OK, "<p>incomplete</p>".into()),
                    _ => (StatusCode::OK, body),
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (mut ctx, _) = crate::common::test_context("xiaoyu")?;
        let mut messages;
        (ctx.publisher, messages) = tokio::sync::mpsc::channel(3);
        Xiaoyu::run(&ctx, " 仙逆 ", &base).await?;
        let mut results = Vec::new();
        while let Ok((_, rows)) = messages.try_recv() {
            results.extend(rows);
        }
        for row in &mut results {
            row.datetime = OffsetDateTime::parse(&row.datetime, &Rfc3339)?
                .replace_offset(time::UtcOffset::UTC)
                .format(&Rfc3339)?;
        }
        crate::common::compare_fixture(results, fixture["results"].clone())?;
        assert!(matches!(
            Xiaoyu::run(&ctx, "仙逆", &base).await,
            Err(PluginError::Invalid)
        ));
        assert_eq!(messages.try_recv()?.1[0].unique_id, "xiaoyu-1");
        assert_eq!(messages.try_recv()?.1[0].links[0].kind, "115");
        assert!(messages.try_recv().is_err());
        assert_eq!(
            counts.each_ref().map(|v| v.load(Ordering::Relaxed)),
            [3, 2, 2]
        );
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        assert_eq!(ctx.http.limits().available_attempts(), 1);
        server.abort();
        Ok(())
    }

    #[test]
    fn pagination_and_password_boundaries() -> Result<(), PluginError> {
        for (raw, count) in [("1/111", 10), ("1/0", 1), ("1/2/3", 1), ("1/ 4", 4)] {
            let html = format!("<div class=count><strong>0</strong><strong>{raw}</strong></div>");
            assert_eq!(page_count(&Document::from(html.as_str())), count);
        }
        let url = Url::parse("https://pan.baidu.com/s/a?pwd=%23&password=good&code=fallback")?;
        assert_eq!(password("", &url, "密码:bad"), "good");
        assert_eq!(password("(top)", &url, ""), "top");
        assert_eq!(
            decode_url("cGFuLnh1bmxlaS5jb20vcy9hYmM/cHdkPTEyMzQj").as_deref(),
            Some("https://pan.xunlei.com/s/abc?pwd=1234#")
        );
        Ok(())
    }
}
