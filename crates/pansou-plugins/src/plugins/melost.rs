use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME, matches_keywords, utc_datetime,
};
use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record, link_type};
use pansou_net::JsonHeaders;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use std::{
    collections::BTreeMap,
    sync::{LazyLock, atomic::Ordering},
    time::Duration,
};
use time::OffsetDateTime;
use tokio::time::{Instant, timeout_at};
use url::Url;

pub struct Melost;
const ENDPOINT: &str = "https://www.melost.cn/v1/search/disk";
const PAGE_SIZE: usize = 30;

#[derive(Deserialize)]
struct Page {
    code: i32,
    data: Data,
}
#[derive(Deserialize)]
struct Data {
    #[serde(deserialize_with = "crate::common::bounded_list")]
    list: Vec<Item>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Item {
    disk_id: Option<String>,
    disk_name: Option<String>,
    disk_type: Option<String>,
    disk_pass: Option<String>,
    files: Option<String>,
    shared_time: Option<String>,
    share_user: Option<String>,
    link: Option<String>,
    tags: Option<Box<RawValue>>,
}

fn clean(value: &str) -> String {
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("<[^>]+>").unwrap_or_else(|e| panic!("{e}")));
    TAG.replace_all(&html_escape::decode_html_entities(value), "")
        .trim()
        .replace("\r\n", "\n")
}

fn kind(declared: &str, url: &str) -> &'static str {
    match declared.trim().to_ascii_uppercase().as_str() {
        "BDY" | "BAIDU" => "baidu",
        "ALY" | "ALIYUN" => "aliyun",
        "QUARK" => "quark",
        "TIANYI" => "tianyi",
        "UC" => "uc",
        "CAIYUN" | "MOBILE" => "mobile",
        "115" => "115",
        "XUNLEI" => "xunlei",
        "123" | "123PAN" => "123",
        "PIKPAK" => "pikpak",
        "LANZOU" => "lanzou",
        _ => Url::parse(url).map_or("others", |url| link_type(&url)),
    }
}

fn tags(raw: Option<&RawValue>) -> Result<Vec<String>, PluginError> {
    #[derive(Deserialize)]
    struct Tags(#[serde(deserialize_with = "crate::common::bounded_list")] Vec<Box<RawValue>>);
    let Some(raw) = raw.filter(|v| v.get().starts_with('[')) else {
        return Ok(vec![]);
    };
    let Tags(values) = serde_json::from_str(raw.get())?;
    Ok(values
        .into_iter()
        .filter_map(|value| {
            let tag = serde_json::from_str::<String>(value.get()).ok()?;
            let tag = tag.trim();
            (!tag.is_empty()).then(|| tag.to_owned())
        })
        .collect())
}

impl Item {
    fn score(&self) -> usize {
        let present = |field: &Option<String>| {
            usize::from(field.as_ref().is_some_and(|s| !s.trim().is_empty()))
        };
        self.files.as_ref().map_or(0, String::len)
            + 5 * present(&self.disk_pass)
            + 3 * present(&self.shared_time)
            + 2 * present(&self.share_user)
            + 2 * usize::from(self.tags.is_some())
    }

    fn record(self, index: usize) -> Result<Record, PluginError> {
        let url = self.link.as_deref().unwrap_or_default().trim();
        let kind = kind(self.disk_type.as_deref().unwrap_or_default(), url);
        let tags = tags(self.tags.as_deref())?;
        let files = clean(self.files.as_deref().unwrap_or_default());
        let user = self.share_user.as_deref().unwrap_or_default().trim();
        let mut parts = Vec::new();
        if !files.is_empty() {
            parts.push(files);
        }
        if !user.is_empty() {
            parts.push(format!("分享用户: {user}"));
        }
        if !tags.is_empty() {
            parts.push(format!("标签: {}", tags.join("、")));
        }
        let id = self.disk_id.filter(|id| !id.is_empty()).unwrap_or_else(|| {
            format!(
                "{}-{index}",
                OffsetDateTime::now_utc().unix_timestamp_nanos()
            )
        });
        Ok(Record {
            unique_id: format!("melost-{id}"),
            title: clean(self.disk_name.as_deref().unwrap_or_default()),
            content: parts.join("\n"),
            tags,
            datetime: utc_datetime(self.shared_time.as_deref().unwrap_or_default()),
            links: vec![Link {
                kind: kind.into(),
                url: url.into(),
                password: self.disk_pass.as_deref().unwrap_or_default().trim().into(),
                datetime: ZERO_TIME.into(),
                ..Default::default()
            }],
            ..Default::default()
        })
    }
}

async fn page(
    ctx: &SearchContext,
    endpoint: &str,
    keyword: &str,
    page: usize,
) -> Result<Vec<Item>, PluginError> {
    let headers = JsonHeaders {
        referer: "https://www.melost.cn/search",
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36",
        language: "zh-CN,zh;q=0.9,en;q=0.8",
        no_cache: false,
        send_origin: true,
    };
    let body = serde_json::to_vec(&json!({
        "page":page,"q":keyword,"user":"","exact":false,"user_distinct":false,"format":[],
        "share_time":"","share_year":"","size":PAGE_SIZE,"order":"","type":"","search_ticket":"","exclude_user":[],
        "adv_params":{"wechat_pwd":"","search_code":"","platform":"pc","fp_data":"","automated":"0"}
    }))?;
    let response = ctx
        .http
        .request_json(Url::parse(endpoint)?, headers, Some(body), 4 << 20)
        .await?;
    if response.status != 200 {
        return Err(PluginError::Invalid);
    }
    let page: Page = serde_json::from_slice(&response.bytes)?;
    if page.code != 200 || page.data.list.len() > PAGE_SIZE {
        return Err(PluginError::Invalid);
    }
    Ok(page.data.list)
}

impl Melost {
    async fn run(ctx: &SearchContext, keyword: &str, endpoint: &str) -> Result<(), PluginError> {
        let mut pages = stream::iter(1..=3)
            .map(|n| page(ctx, endpoint, keyword, n))
            .buffer_unordered(3);
        let mut best = BTreeMap::<String, (usize, Record)>::new();
        let mut remaining = ctx.remaining_bytes.load(Ordering::Relaxed);
        let mut failure = None;
        while let Some(result) = pages.next().await {
            let items = match result {
                Ok(items) => items,
                Err(err) => {
                    failure = Some(err);
                    continue;
                }
            };
            for item in items {
                let Some(link) = item.link.as_deref().filter(|s| !s.trim().is_empty()) else {
                    continue;
                };
                let key = item
                    .disk_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(link)
                    .to_owned();
                let score = item.score();
                if let Some((old_score, old)) = best.get(&key) {
                    if score <= *old_score {
                        continue;
                    }
                    remaining += old.payload_bytes() + key.len();
                }
                let row = item.record(best.len())?;
                remaining = remaining
                    .checked_sub(row.payload_bytes() + key.len())
                    .ok_or(PluginError::Budget)?;
                best.insert(key, (score, row));
            }
        }
        let keyword = keyword.to_lowercase();
        let rows: Vec<_> = best
            .into_values()
            .map(|(_, row)| row)
            .filter(|row| matches_keywords(row, &keyword))
            .collect();
        if !rows.is_empty() {
            ctx.publish(rows).await?;
        }
        failure.map_or(Ok(()), Err)
    }
}

#[async_trait]
impl AsyncPlugin for Melost {
    fn name(&self) -> &str {
        "melost"
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let deadline = ctx
            .background_deadline
            .min(Instant::now() + Duration::from_secs(30));
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(deadline,Self::run(ctx,keyword,ENDPOINT)) => result.map_err(|_| PluginError::Timeout)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::HeaderMap, routing::post};
    use serde_json::Value;
    use std::sync::{Arc, atomic::AtomicUsize};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn three_pages_match_go_and_report_partial_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/melost_go.json"))?;
        let pages = Arc::new(fixture["pages"].clone());
        let counts = Arc::new([const { AtomicUsize::new(0) }; 3]);
        let requests = counts.clone();
        let app = Router::new().route(
            "/v1/search/disk",
            post(move |headers: HeaderMap, Json(query): Json<Value>| {
                assert_eq!(headers["origin"], "https://www.melost.cn");
                assert_eq!(headers["referer"], "https://www.melost.cn/search");
                assert_eq!(query["q"], "仙逆");
                assert_eq!(query["size"], 30);
                assert_eq!(query["adv_params"]["automated"], "0");
                let index = query["page"].as_u64().unwrap_or_default() as usize - 1;
                let round = requests[index].fetch_add(1, Ordering::Relaxed);
                let result = match round {
                    1 if index == 1 => json!({"code":500,"data":{"list":[]}}),
                    2 => json!({"code":200,"data":{"list":null}}),
                    _ => pages[index].clone(),
                };
                async move { Json(result) }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/v1/search/disk", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context("melost")?;
        Melost::run(&ctx, "仙逆", &endpoint).await?;
        let (_, results) = messages.try_recv()?;
        crate::common::compare_fixture(results, fixture["results"].clone())?;
        assert!(Melost::run(&ctx, "仙逆", &endpoint).await.is_err());
        assert_eq!(messages.try_recv()?.1[0].content, "old");
        Melost::run(&ctx, "仙逆", &endpoint).await?;
        assert!(messages.try_recv().is_err());
        assert!(counts.iter().all(|v| v.load(Ordering::Relaxed) == 3));
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        ctx.cancel.cancel();
        assert!(matches!(
            Melost.search(&ctx, "仙逆").await,
            Err(PluginError::Cancelled)
        ));
        server.abort();
        Ok(())
    }

    #[test]
    fn score_counts_bytes_and_metadata() -> Result<(), PluginError> {
        let row: Item = serde_json::from_value(
            json!({"files":"一","disk_pass":"abcd","shared_time":"x","share_user":"x","tags":[],"disk_name":null}),
        )?;
        assert_eq!(row.score(), 15);
        assert_eq!(kind(" ALY ", "https://drive.uc.cn/s/x"), "aliyun");
        assert_eq!(kind("caiyun", ""), "mobile");
        assert_eq!(utc_datetime("2026-02-29 00:00:00"), ZERO_TIME);
        Ok(())
    }
}
