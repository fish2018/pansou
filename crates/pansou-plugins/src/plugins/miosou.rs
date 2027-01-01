use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME, bounded_list,
    html::{CHROME_124, escaped},
    matches_keywords, sha256_hex,
};
use async_trait::async_trait;
use encoding_rs::UTF_8;
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record, link_type};
use pansou_net::JsonHeaders;
use regex::Regex;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    sync::LazyLock,
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::{Instant, timeout, timeout_at};
use url::Url;

pub struct Miosou;
const BASE: &str = "https://miosou.cc/";
const MAX_RESULTS: usize = 80;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Item {
    url: String,
    share_ref: String,
    password: String,
    note: String,
    datetime: String,
    source: String,
    keyword: String,
    stream_key: String,
}

#[derive(Deserialize)]
struct Snapshot<'a> {
    #[serde(borrow)]
    merged_by_type: BTreeMap<String, &'a serde_json::value::RawValue>,
}
#[derive(Deserialize)]
struct Items(#[serde(deserialize_with = "bounded_list")] Vec<Item>);

#[derive(Default)]
struct Group {
    index: HashMap<String, usize>,
    items: Vec<Item>,
}
impl Group {
    fn merge(&mut self, item: Item) {
        let key = if !item.stream_key.is_empty() {
            format!("stream:{}", item.stream_key)
        } else if !item.share_ref.is_empty() {
            format!("ref:{}", item.share_ref)
        } else if !item.url.is_empty() {
            format!("url:{}", item.url)
        } else {
            return;
        };
        let Some(&index) = self.index.get(&key) else {
            self.index.insert(key, self.items.len());
            self.items.push(item);
            return;
        };
        let previous = &mut self.items[index];
        for (field, value) in [
            (&mut previous.url, item.url),
            (&mut previous.share_ref, item.share_ref),
            (&mut previous.password, item.password),
            (&mut previous.note, item.note),
            (&mut previous.datetime, item.datetime),
            (&mut previous.source, item.source),
            (&mut previous.keyword, item.keyword),
        ] {
            if !value.is_empty() {
                *field = value;
            }
        }
    }
}

// Snapshots are sparse updates. Resolve references only after the last event, when
// a later direct URL can have superseded an earlier share_ref.
fn parse_events(bytes: &[u8]) -> Result<Vec<Item>, PluginError> {
    let text = std::str::from_utf8(bytes).map_err(|_| PluginError::Invalid)?;
    let mut groups = BTreeMap::<String, Group>::new();
    let mut event = "";
    let mut data = String::new();
    let mut snapshot_seen = false;
    let mut count = 0;
    for line in text.lines().chain(std::iter::once("")) {
        if let Some(name) = line.strip_prefix("event:") {
            event = name.trim();
        } else if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            if data.len() + value.len() > 2 << 20 {
                return Err(PluginError::Budget);
            }
            data.push_str(value.trim());
        } else if line.is_empty() {
            if event == "error" {
                return Err(PluginError::Invalid);
            }
            if matches!(event, "" | "snapshot") && !data.is_empty() {
                let snapshot: Snapshot = serde_json::from_str(&data)?;
                snapshot_seen = true;
                if snapshot.merged_by_type.len() > 64 {
                    return Err(PluginError::Budget);
                }
                for (cloud, raw) in snapshot.merged_by_type {
                    let items: Items = serde_json::from_str(raw.get())?;
                    let group = groups.entry(cloud).or_default();
                    let before = group.items.len();
                    for item in items.0 {
                        group.merge(item);
                    }
                    count += group.items.len() - before;
                    if count > 1024 || groups.len() > 64 {
                        return Err(PluginError::Budget);
                    }
                }
            }
            data.clear();
            event = "";
        }
    }
    if !snapshot_seen {
        return Err(PluginError::Invalid);
    }
    let (mut direct, refs): (Vec<_>, Vec<_>) = groups
        .into_values()
        .flat_map(|group| group.items)
        .partition(|item| !item.url.trim().is_empty());
    direct.extend(
        refs.into_iter()
            .filter(|item| !item.share_ref.is_empty())
            .take(MAX_RESULTS.saturating_sub(direct.len())),
    );
    direct.truncate(MAX_RESULTS);
    Ok(direct)
}

fn password(raw: &str) -> Option<String> {
    static PATTERNS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        [
            r"(?i)[?&](?:pwd|password|code|passcode)=([^&#\s]+)",
            r"(?i)(?:提取码|密码|访问码|取件码)\s*[:：]?\s*([0-9a-z]{2,12})",
        ]
        .map(|s| Regex::new(s).unwrap_or_else(|e| panic!("{e}")))
    });
    let value = PATTERNS.iter().find_map(|p| p.captures(raw))?;
    let encoded = format!("pwd={}", &value[1]);
    let (_, decoded) = url::form_urlencoded::parse(encoded.as_bytes()).next()?;
    Some(decoded.trim().into())
}

fn record(item: Item) -> Option<Record> {
    let raw = item.url.trim();
    let parsed = Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https" | "magnet" | "ed2k") {
        return None;
    }
    let kind = link_type(&parsed);
    let pass = if item.password.trim().is_empty() {
        password(raw)
            .or_else(|| password(&item.note))
            .unwrap_or_default()
    } else {
        item.password.trim().into()
    };
    let title = if item.note.trim().is_empty() {
        raw
    } else {
        item.note.trim()
    };
    let mut content = Vec::new();
    for (label, value) in [
        ("来源", item.source.trim()),
        ("分享索引", item.share_ref.as_str()),
        ("关键词", item.keyword.trim()),
    ] {
        if !value.is_empty() {
            content.push(format!("{label}: {value}"));
        }
    }
    let stamp = item.datetime.trim();
    let datetime = OffsetDateTime::parse(stamp, &Rfc3339)
        .or_else(|_| OffsetDateTime::parse(&format!("{}Z", stamp.replace(' ', "T")), &Rfc3339))
        .unwrap_or_else(|_| OffsetDateTime::now_utc())
        .format(&Rfc3339)
        .unwrap_or_default();
    let hash = sha256_hex(&format!("{raw}\0{pass}"));
    Some(Record {
        unique_id: format!("miosou-{}", &hash[..16]),
        title: title.into(),
        content: content.join(" | "),
        datetime,
        links: vec![Link {
            media_tags: Default::default(),
            kind: kind.into(),
            url: raw.into(),
            password: pass,
            work_title: title.into(),
            datetime: ZERO_TIME.into(),
        }],
        ..Default::default()
    })
}

#[derive(Deserialize)]
struct Detail {
    display_url: String,
    share: Option<Share>,
}
#[derive(Deserialize)]
struct Share {
    title: Option<String>,
}

async fn fetch(
    ctx: &SearchContext,
    base: &Url,
    path: &str,
    accept: &str,
    bytes: usize,
) -> Result<pansou_net::Body, PluginError> {
    let headers = JsonHeaders {
        referer: base.as_str(),
        user_agent: CHROME_124,
        language: "zh-CN,zh;q=0.9,en;q=0.8",
        send_origin: true,
        no_cache: true,
    };
    let body = ctx
        .http
        .request_feed(base.join(path)?, headers, None, accept, bytes)
        .await?;
    if body.status != 200 {
        return Err(PluginError::Invalid);
    }
    Ok(body)
}

async fn resolve(
    ctx: &SearchContext,
    base: &Url,
    mut item: Item,
) -> Result<Option<Record>, PluginError> {
    if item.url.trim().is_empty() {
        let path = format!(
            "miov1/share/detail?share_ref={}",
            escaped(&item.share_ref, UTF_8, true)?
        );
        let body = timeout(
            Duration::from_secs(20),
            fetch(ctx, base, &path, "application/json", 2 << 20),
        )
        .await
        .map_err(|_| PluginError::Timeout)??;
        let detail: Detail = serde_json::from_slice(&body.bytes)?;
        item.url = detail.display_url;
        if item.note.trim().is_empty() {
            item.note = detail
                .share
                .and_then(|share| share.title)
                .unwrap_or_default();
        }
    }
    Ok(record(item))
}

async fn run(ctx: &SearchContext, keyword: &str, base: &Url) -> Result<(), PluginError> {
    let keyword = keyword.trim();
    if keyword.is_empty() {
        return Ok(());
    }
    let path = format!("miov1/search?keyword={}", escaped(keyword, UTF_8, true)?);
    let items = parse_events(
        &fetch(ctx, base, &path, "text/event-stream", 4 << 20)
            .await?
            .bytes,
    )?;
    let mut rows = stream::iter(items)
        .map(|item| resolve(ctx, base, item))
        .buffer_unordered(4);
    let lower = keyword.to_lowercase();
    let mut failure = None;
    while let Some(result) = rows.next().await {
        match result {
            Ok(Some(row)) if matches_keywords(&row, &lower) => ctx.publish(vec![row]).await?,
            Ok(_) => (),
            Err(err) if err.stops_details(true) => return Err(err),
            Err(err) => failure = Some(err),
        }
    }
    failure.map_or(Ok(()), Err)
}

#[async_trait]
impl AsyncPlugin for Miosou {
    fn name(&self) -> &str {
        "miosou"
    }
    fn priority(&self) -> u8 {
        2
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let base = Url::parse(BASE)?;
        let deadline = ctx
            .background_deadline
            .min(Instant::now() + Duration::from_secs(35));
        tokio::select! {
            biased;
            _=ctx.cancel.cancelled()=>Err(PluginError::Cancelled),
            result=timeout_at(deadline,run(ctx,keyword,&base))=>result.map_err(|_| PluginError::Timeout)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::{HeaderMap, StatusCode, Uri, header},
        routing::get,
    };
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn merge_then_resolve_only_missing_urls_matches_go()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/miosou_go.json"))?;
        let data = Arc::new(fixture.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let origin = base.origin().ascii_serialization();
        let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
            assert_eq!(headers["origin"], origin);
            assert_eq!(headers["cache-control"], "no-cache");
            let key = match uri.path() {
                "/miov1/search" => {
                    assert_eq!(headers["accept"], "text/event-stream");
                    assert_eq!(uri.query(), Some("keyword=%E4%BB%99%E9%80%86"));
                    "events"
                }
                "/miov1/share/detail" => {
                    assert_eq!(headers["accept"], "application/json");
                    assert_eq!(uri.query(), Some("share_ref=key%2B1"));
                    "detail"
                }
                _ => panic!("unexpected target {uri}"),
            };
            counter.fetch_add(1, Ordering::Relaxed);
            let body = data[key].as_str().unwrap_or_default().to_owned();
            async move { body }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context(Miosou.name())?;
        run(&ctx, "仙逆", &base).await?;
        let mut results = messages.try_recv()?.1;
        results.extend(messages.try_recv()?.1);
        crate::common::compare_fixture(results, fixture["results"].clone())?;
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        assert_eq!(ctx.http.limits().available_attempts(), 1);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn rejected_detail_stops_lookups_and_keeps_direct_rows() -> anyhow::Result<()> {
        let app = Router::new()
            .route(
                "/miov1/search",
                get(|| async {
                    let snapshot = json!({"merged_by_type":{"quark":[
                        {"url":"https://pan.quark.cn/s/demo","note":"demo"},
                        {"share_ref":"first"}, {"share_ref":"second"}
                    ]}});
                    format!("event: snapshot\ndata: {snapshot}\n\n")
                }),
            )
            .route(
                "/miov1/share/detail",
                get(|| async { StatusCode::FORBIDDEN }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context(Miosou.name())?;

        assert!(Miosou.independent_details());
        assert!(matches!(
            run(&ctx, "demo", &base).await,
            Err(PluginError::Network(_))
        ));
        assert_eq!(messages.try_recv()?.1[0].title, "demo");
        assert!(messages.try_recv().is_err());
        assert_eq!(ctx.http.limits().started_attempts(), 2);
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn public_feed_failures_publish_no_rows() -> Result<(), Box<dyn std::error::Error>> {
        let app = Router::new().route(
            "/miov1/search",
            get(|uri: Uri| async move {
                let status = match uri.query() {
                    Some("keyword=forbidden") => StatusCode::FORBIDDEN,
                    Some("keyword=limited") => StatusCode::TOO_MANY_REQUESTS,
                    _ => StatusCode::OK,
                };
                (
                    status,
                    [(header::CONTENT_TYPE, "text/html")],
                    "<html>verification</html>",
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context(Miosou.name())?;

        let forbidden = run(&ctx, "forbidden", &base)
            .await
            .err()
            .ok_or("403 accepted")?;
        assert!(matches!(forbidden, PluginError::Network(_)));
        assert_eq!(forbidden.to_string(), "upstream returned HTTP 403");
        assert!(matches!(
            run(&ctx, "error-page", &base).await,
            Err(PluginError::Invalid)
        ));
        assert!(matches!(
            run(&ctx, "limited", &base).await,
            Err(PluginError::RateLimited)
        ));
        assert!(messages.try_recv().is_err());
        assert_eq!(ctx.http.limits().started_attempts(), 3);
        assert_eq!(ctx.http.limits().available_attempts(), 1);
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        server.abort();
        Ok(())
    }

    #[test]
    fn direct_items_precede_refs_and_stay_within_cap() -> Result<(), PluginError> {
        let refs = (0..100)
            .map(|i| json!({"share_ref":i.to_string()}))
            .collect::<Vec<_>>();
        let snapshot = json!({"merged_by_type":{"baidu":refs,"quark":[{"url":"https://pan.quark.cn/s/abc","note":"标题 提取码：AZ12"}]}});
        let mut items = parse_events(format!("data: {snapshot}").as_bytes())?;
        assert_eq!(items.len(), 80);
        assert_eq!(items[79].share_ref, "78");
        let first = record(items.remove(0)).ok_or(PluginError::Invalid)?;
        assert_eq!(first.links[0].password, "AZ12");
        Ok(())
    }

    #[test]
    fn invalid_pages_and_error_events_cannot_be_cached_as_empty() -> Result<(), PluginError> {
        let empty = "data: {\"merged_by_type\":{}}\n\n";
        assert!(parse_events(empty.as_bytes())?.is_empty());
        for input in [
            "<html>verification</html>",
            "event: snapshot\ndata: {",
            &format!("{empty}event: error\ndata: failed"),
        ] {
            assert!(parse_events(input.as_bytes()).is_err());
        }
        assert!(matches!(
            parse_events(format!("data: {}", "x".repeat(2 << 20)).as_bytes()),
            Err(PluginError::Budget)
        ));
        Ok(())
    }
}
