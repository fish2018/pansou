use crate::common::{AsyncPlugin, PluginError, SearchContext, ZERO_TIME, feed, query_password};
use async_trait::async_trait;
use pansou_core::{Link, Record, link_type};
use pansou_net::JsonHeaders;
use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

const ENDPOINT: &str = "https://apis.451024.xyz/api/media/search";
const FRONTEND: &str = "https://video.451024.xyz/";

#[derive(Deserialize)]
struct Page {
    #[serde(deserialize_with = "crate::common::bounded_list")]
    data: Vec<Item>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Item {
    id: i64,
    title: String,
    content: String,
    link: String,
    link_type: String,
    tags: String,
    created_at: String,
    updated_at: String,
}

fn parse_time(value: &str) -> Option<OffsetDateTime> {
    let normalized = match value.len() {
        10 => format!("{value}T00:00:00Z"),
        19 if value.as_bytes()[10] == b' ' => format!("{}Z", value.replace(' ', "T")),
        _ => return OffsetDateTime::parse(value, &Rfc3339).ok(),
    };
    OffsetDateTime::parse(&normalized, &Rfc3339).ok()
}

impl Item {
    fn into_record(self) -> Option<Record> {
        let raw = self.link.trim();
        let url = Url::parse(raw).ok()?;
        url.host_str()?;
        let declared = self.link_type.to_ascii_lowercase();
        let kind = match declared.as_str() {
            "alipan" => "aliyun",
            "xunlei" | "baidu" | "quark" | "uc" | "115" | "123" | "tianyi" | "mobile"
            | "pikpak" => &declared,
            _ => link_type(&url),
        };
        let datetime = parse_time(&self.created_at)
            .or_else(|| parse_time(&self.updated_at))
            .unwrap_or_else(OffsetDateTime::now_utc)
            .format(&Rfc3339)
            .ok()?;
        Some(Record {
            unique_id: format!("meitizy-{}", self.id),
            title: self.title,
            content: self.content,
            datetime,
            links: vec![Link {
                kind: kind.into(),
                url: raw.into(),
                password: query_password(&url, &["pwd", "password", "passcode", "code"]),
                datetime: ZERO_TIME.into(),
                ..Default::default()
            }],
            tags: (!self.tags.is_empty())
                .then_some(self.tags)
                .into_iter()
                .collect(),
            ..Default::default()
        })
    }
}

pub struct Meitizy;
impl Meitizy {
    fn decode(bytes: &[u8]) -> Result<Vec<Record>, PluginError> {
        let page: Page = serde_json::from_slice(bytes)?;
        if page.data.len() > 10 {
            return Err(PluginError::Invalid);
        }
        Ok(page
            .data
            .into_iter()
            .filter_map(Item::into_record)
            .collect())
    }

    pub(crate) async fn run(
        ctx: &SearchContext,
        keyword: &str,
        endpoint: &str,
    ) -> Result<(), PluginError> {
        let body = serde_json::to_vec(&serde_json::json!({"title":keyword,"page":1,"size":10}))?;
        let headers = JsonHeaders {
            referer: FRONTEND,
            user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36",
            language: "zh-CN,zh;q=0.9,en;q=0.8",
            send_origin: true,
            no_cache: false,
        };
        feed::search(
            ctx,
            keyword,
            Url::parse(endpoint)?,
            headers,
            Some(body),
            Self::decode,
        )
        .await
    }
}

#[async_trait]
impl AsyncPlugin for Meitizy {
    fn name(&self) -> &str {
        "meitizy"
    }
    fn priority(&self) -> u8 {
        2
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        Self::run(ctx, keyword, ENDPOINT).await
    }
}
