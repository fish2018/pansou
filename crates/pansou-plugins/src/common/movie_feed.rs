use super::{PluginError, SearchContext, ZERO_TIME};
use pansou_core::{Link, MediaTagBudget, Record};
use pansou_net::JsonHeaders;
use regex::Regex;
use serde::Deserialize;
use std::{
    sync::{LazyLock, atomic::Ordering},
    time::Duration,
};
use tokio::time::{Instant, sleep, timeout_at};
use url::Url;

pub(crate) struct MovieFeed {
    pub name: &'static str,
    pub priority: u8,
    pub target: &'static str,
    pub kind: fn(&str, &'static str) -> &'static str,
}

#[derive(Deserialize)]
struct Page {
    code: i32,
    #[serde(deserialize_with = "super::bounded_list")]
    list: Vec<Movie>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct Movie {
    vod_id: i64,
    vod_name: String,
    vod_actor: String,
    vod_director: String,
    vod_area: String,
    vod_year: String,
    vod_remarks: String,
    vod_version: Option<String>,
    vod_down_note: Option<String>,
    vod_pic: String,
    vod_down_from: String,
    vod_down_url: String,
}

fn link_kind(raw: &str) -> Option<&'static str> {
    static NETWORK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^https?://([^/]+)/(s/|t/)?([0-9a-zA-Z_-]+)").unwrap_or_else(|e| panic!("{e}"))
    });
    static FILE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:magnet:\?xt=urn:btih:[0-9a-fA-F]{40}|ed2k://\|file\|.+\|[0-9]+\|[0-9a-fA-F]{32}\|/)")
            .unwrap_or_else(|e| panic!("{e}"))
    });
    if raw.contains('#') || raw.contains("javascript:") {
        return None;
    }
    if !raw.starts_with("http") {
        return FILE.is_match(raw).then_some(if raw.starts_with("magnet:") {
            "magnet"
        } else {
            "ed2k"
        });
    }
    let fields = NETWORK.captures(raw)?;
    let host = &fields[1];
    let path = fields.get(2).map_or("", |m| m.as_str());
    if !fields[3].as_bytes()[0].is_ascii_alphanumeric()
        && !matches!(host, "pan.baidu.com" | "pan.xunlei.com")
    {
        return None;
    }
    Some(match (host, path) {
        ("pan.quark.cn", "s/") => "quark",
        ("drive.uc.cn", "s/") => "uc",
        ("pan.baidu.com", "s/") => "baidu",
        ("www.aliyundrive.com" | "aliyundrive.com" | "www.alipan.com" | "alipan.com", "s/") => {
            "aliyun"
        }
        ("pan.xunlei.com", "s/") => "xunlei",
        ("cloud.189.cn", "t/") => "tianyi",
        ("115.com", "s/") => "115",
        ("caiyun.feixin.10086.cn", _) => "mobile",
        ("123pan.com", "s/") => "123",
        ("mypikpak.com", "s/") => "pikpak",
        _ => return None,
    })
}

impl MovieFeed {
    fn link(&self, tag: &str, raw: &str) -> Option<Link> {
        let raw = raw.trim();
        let detected = link_kind(raw)?;
        let kind = (self.kind)(tag, detected);
        let password = raw
            .split_once("?pwd=")
            .map_or_else(String::new, |(_, suffix)| {
                suffix
                    .chars()
                    .take_while(char::is_ascii_alphanumeric)
                    .collect()
            });
        Some(Link {
            kind: kind.into(),
            url: raw.into(),
            password,
            datetime: ZERO_TIME.into(),
            ..Default::default()
        })
    }

    fn record(
        &self,
        item: &Movie,
        budget: Option<&mut MediaTagBudget>,
    ) -> Result<Option<Record>, PluginError> {
        let title = item.vod_name.trim();
        if title.is_empty() || item.vod_down_from.is_empty() {
            return Ok(None);
        }
        let mut links = Vec::new();
        for (tag, raw) in item
            .vod_down_from
            .split("$$$")
            .zip(item.vod_down_url.split("$$$"))
        {
            if let Some(link) = self.link(tag, raw) {
                if links.len() >= 256 {
                    return Err(PluginError::Budget);
                }
                links.push(link);
            }
        }
        if links.is_empty() {
            return Ok(None);
        }
        if let Some(budget) = budget {
            let mut evidence = budget.read(title, 512).unwrap_or_default();
            for raw in [
                Some(item.vod_remarks.as_str()),
                item.vod_version.as_deref(),
                item.vod_down_note.as_deref(),
            ] {
                if let Some(raw) = raw.filter(|raw| !raw.contains("$$$"))
                    && let Some(tags) = budget.read(raw, 64)
                {
                    evidence = evidence.combine(tags);
                }
            }
            for link in &mut links {
                link.media_tags = evidence.tags();
            }
        }
        let content = [
            ("主演", &item.vod_actor),
            ("导演", &item.vod_director),
            ("地区", &item.vod_area),
            ("年份", &item.vod_year),
            ("状态", &item.vod_remarks),
        ]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(key, value)| format!("{key}: {value}"))
        .collect::<Vec<_>>()
        .join(" | ");
        Ok(Some(Record {
            unique_id: format!("{}-{}", self.name, item.vod_id),
            title: title.into(),
            content,
            links,
            datetime: ZERO_TIME.into(),
            tags: [&item.vod_year, &item.vod_area]
                .into_iter()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect(),
            images: (!item.vod_pic.is_empty())
                .then(|| item.vod_pic.clone())
                .into_iter()
                .collect(),
            ..Default::default()
        }))
    }

    async fn fetch(
        ctx: &SearchContext,
        keyword: &str,
        base: &str,
    ) -> Result<Vec<Movie>, PluginError> {
        let mut url = Url::parse(base)?.join("/api.php/provide/vod")?;
        url.query_pairs_mut()
            .append_pair("ac", "detail")
            .append_pair("wd", keyword);
        for attempt in 0..2 {
            let headers = JsonHeaders {
                referer: base,
                user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36",
                language: "zh-CN,zh;q=0.9,en;q=0.8",
                send_origin: false,
                no_cache: true,
            };
            match ctx
                .http
                .request_json(url.clone(), headers, None, 4 << 20)
                .await
            {
                Ok(body) => {
                    let page: Page = serde_json::from_slice(&body.bytes)?;
                    if page.code != 1 {
                        return Err(PluginError::Invalid);
                    }
                    return Ok(page.list);
                }
                Err(pansou_net::Error::Http(_)) if attempt == 0 => {
                    sleep(Duration::from_millis(100)).await
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(PluginError::Invalid)
    }

    async fn run(&self, ctx: &SearchContext, keyword: &str, base: &str) -> Result<(), PluginError> {
        let movies = ctx
            .batch_data
            .movie_feed
            .get_or_init(|| Self::fetch(ctx, keyword, base))
            .await;
        let movies = movies.as_ref().map_err(|_| PluginError::Invalid)?;
        let mut remaining = ctx.remaining_bytes.load(Ordering::Relaxed);
        let mut rows = Vec::new();
        for movie in movies {
            if let Some(row) = self.record(movie, ctx.tag_budget().as_deref_mut())? {
                remaining = remaining
                    .checked_sub(row.payload_bytes())
                    .ok_or(PluginError::Budget)?;
                rows.push(row);
            }
        }
        if !rows.is_empty() {
            ctx.publish(rows).await?;
        }
        Ok(())
    }

    pub(crate) async fn search(
        &self,
        ctx: &SearchContext,
        keyword: &str,
    ) -> Result<(), PluginError> {
        let deadline = ctx
            .background_deadline
            .min(Instant::now() + Duration::from_secs(8));
        tokio::select! {
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(deadline, self.run(ctx, keyword, self.target)) => result.map_err(|_| PluginError::Timeout)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Woog;
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        routing::get,
    };
    use serde_json::{Value, json};
    use std::sync::{Arc, atomic::AtomicUsize};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn aliases_share_only_one_batch_and_match_go() -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/woog_go.json"))?;
        let attempts = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/", listener.local_addr()?);
        let state = (base.clone(), attempts.clone(), fixture["response"].clone());
        let app = Router::new().route(
            "/api.php/provide/vod",
            get(move |uri: Uri, headers: HeaderMap| {
                let (referer, count, response) = state.clone();
                async move {
                    assert_eq!(uri.query(), Some("ac=detail&wd=%E7%94%B5%E5%BD%B1+%2B"));
                    assert_eq!(headers["referer"], referer);
                    assert_eq!(headers["cache-control"], "no-cache");
                    match count.fetch_add(1, Ordering::SeqCst) {
                        0 => (StatusCode::SERVICE_UNAVAILABLE, Json(Value::Null)),
                        1 | 2 => (StatusCode::OK, Json(response)),
                        3 => (StatusCode::OK, Json(json!({"code":0,"list":[]}))),
                        _ => (StatusCode::OK, Json(json!({"code":1,"list":[]}))),
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        for iteration in 0..4 {
            let (a, mut messages) = crate::common::test_context("ouge")?;
            let mut b = a.clone();
            b.source_name = Arc::from("wanou");
            let first = Woog::Ouge.site().run(&a, "电影 +", &base);
            let second = Woog::Wanou.site().run(&b, "电影 +", &base);
            let (x, y) = if iteration == 0 {
                tokio::join!(first, second)
            } else {
                (first.await, second.await)
            };
            assert_eq!(attempts.load(Ordering::SeqCst), iteration + 2);
            assert_eq!(a.http.limits().reserved_bytes(), (0, 0));
            if iteration == 2 {
                assert!(x.is_err() && y.is_err());
            } else {
                x?;
                y?;
            }
            if iteration < 2 {
                let mut sources = Vec::new();
                for _ in 0..2 {
                    let (name, results) = messages.try_recv()?;
                    crate::common::compare_fixture(results, fixture[&*name].clone())?;
                    sources.push(name);
                }
                assert_ne!(sources[0], sources[1]);
            }
            assert!(messages.try_recv().is_err());
        }
        server.abort();
        Ok(())
    }

    #[test]
    fn rejects_malformed_and_oversized_feeds() {
        for page in [
            json!({"code":1}),
            json!({"code":1,"list":vec![json!({});513]}),
        ] {
            assert!(serde_json::from_value::<Page>(page).is_err());
        }
        for raw in [
            "https://pan.baidu.com/s/",
            "https://foo.invalid/https://pan.quark.cn/s/id",
            "magnet:?xt=urn:btih:abcd",
            "javascript:bad",
        ] {
            assert!(Woog::Ouge.site().link("BD", raw).is_none());
        }
    }
}
