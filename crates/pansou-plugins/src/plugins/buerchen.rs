use crate::common::{
    AsyncPlugin, PluginError, SearchContext, bounded_list,
    html::{CHROME_124, clean},
    sha256_hex,
};
use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use pansou_core::{Record, parse_link};
use pansou_net::JsonHeaders;
use serde::{Deserialize, de::DeserializeOwned};
use std::collections::HashSet;
use url::Url;

const BASE: &str = "https://buerchen.top/";
pub(super) struct Buerchen;

#[derive(Deserialize)]
struct Response<T> {
    success: bool,
    data: Option<T>,
}
#[derive(Deserialize)]
struct Daily {
    #[serde(deserialize_with = "bounded_list")]
    data: Vec<Item>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    title: String,
    quark_link: Option<String>,
    baidu_link: Option<String>,
    xunlei_link: Option<String>,
}
#[derive(Deserialize)]
struct Share {
    url: String,
}
struct Candidate {
    title: String,
    kind: &'static str,
    value: String,
}

fn candidates(daily: Daily, keyword: &str) -> Vec<Candidate> {
    let keyword = keyword.trim().to_lowercase();
    let mut counts = [0; 3];
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for item in daily.data {
        let title = clean(&item.title);
        if !title.to_lowercase().contains(&keyword) {
            continue;
        }
        let providers = [
            ("quark", item.quark_link),
            ("baidu", item.baidu_link),
            ("xunlei", item.xunlei_link),
        ];
        for (count, (kind, value)) in counts.iter_mut().zip(providers) {
            let Some(value) = value else { continue };
            let value = value.trim();
            if *count < 2
                && !value.is_empty()
                && value.len() <= 8192
                && seen.insert(value.to_owned())
            {
                result.push(Candidate {
                    title: title.clone(),
                    kind,
                    value: value.into(),
                });
                *count += 1;
            }
        }
    }
    result
}

async fn request<T: DeserializeOwned>(
    ctx: &SearchContext,
    url: Url,
    body: Option<Vec<u8>>,
) -> Result<T, PluginError> {
    let headers = JsonHeaders {
        referer: BASE,
        user_agent: CHROME_124,
        language: "zh-CN,zh;q=0.9",
        send_origin: body.is_some(),
        no_cache: false,
    };
    let response = ctx.http.request_json(url, headers, body, 2 << 20).await?;
    let envelope: Response<T> = serde_json::from_slice(&response.bytes)?;
    if !envelope.success {
        return Err(PluginError::Invalid);
    }
    envelope.data.ok_or(PluginError::Invalid)
}

// The daily catalogue can return the original public share directly. Saving a copy is unnecessary.
async fn resolve(ctx: &SearchContext, item: Candidate) -> Result<Record, PluginError> {
    let raw = if item.value.starts_with("https://") || item.value.starts_with("http://") {
        item.value
    } else {
        let payload = serde_json::to_vec(&serde_json::json!({"encryptUrl": item.value}))?;
        let share: Share =
            request(ctx, Url::parse(BASE)?.join("api2/decrypt")?, Some(payload)).await?;
        share.url
    };
    let link = parse_link(&raw, &item.title)
        .filter(|link| link.kind == item.kind)
        .ok_or(PluginError::Invalid)?;
    Ok(Record {
        unique_id: format!("buerchen-{}", sha256_hex(&link.url)),
        title: item.title,
        links: vec![link],
        ..Default::default()
    })
}

async fn search_daily(ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
    let mut url = Url::parse(BASE)?.join("api2/content")?;
    url.query_pairs_mut().append_pair("keyword", keyword);
    let daily = request(ctx, url, None).await?;
    let mut jobs = stream::iter(candidates(daily, keyword))
        .map(|item| resolve(ctx, item))
        .buffer_unordered(3);
    let mut seen = HashSet::new();
    let mut failure = None;
    while let Some(result) = jobs.next().await {
        match result {
            Ok(row) if seen.insert(row.unique_id.clone()) => ctx.publish(vec![row]).await?,
            Ok(_) => (),
            Err(err) if err.stops_details(true) => return Err(err),
            Err(err) => failure = Some(err),
        }
    }
    failure.map_or(Ok(()), Err)
}

#[async_trait]
impl AsyncPlugin for Buerchen {
    fn name(&self) -> &str {
        "buerchen"
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            _ = tokio::time::sleep_until(ctx.background_deadline) => Err(PluginError::Timeout),
            result = search_daily(ctx, keyword) => result,
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn daily_shares_match_provider_title_and_limit() -> Result<(), PluginError> {
    let daily: Daily = serde_json::from_str(
        r#"{"data":[
        {"title":"其他", "quarkLink":"wrong"},
        {"title":"Demo", "quarkLink":"https://pan.quark.cn/s/one", "baiduLink":"https://pan.quark.cn/s/two"},
        {"title":"Demo", "quarkLink":"https://pan.quark.cn/s/one"},
        {"title":"Demo", "quarkLink":"https://pan.quark.cn/s/three"},
        {"title":"Demo", "quarkLink":"https://pan.quark.cn/s/four"}
    ]}"#,
    )?;
    let (ctx, _) = crate::common::test_context("buerchen")?;
    let items = candidates(daily, "demo");
    assert_eq!(items.len(), 3);
    let mut items = items.into_iter();
    assert_eq!(
        resolve(&ctx, items.next().ok_or(PluginError::Invalid)?)
            .await?
            .links[0]
            .kind,
        "quark"
    );
    assert!(
        resolve(&ctx, items.next().ok_or(PluginError::Invalid)?)
            .await
            .is_err()
    );
    Ok(())
}
