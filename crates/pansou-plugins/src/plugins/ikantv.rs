use crate::common::{AsyncPlugin, PluginError, SearchContext, ZERO_TIME, feed};
use async_trait::async_trait;
use pansou_core::{Link, MediaTagBudget, Record};
use pansou_net::JsonHeaders;
use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

const ENDPOINT: &str = "https://api.naspt.vip/api/open/pansou/search";
const REFERER: &str = "https://api.naspt.vip/";

#[derive(Deserialize)]
struct Response {
    code: i32,
    #[serde(deserialize_with = "crate::common::bounded_list")]
    data: Vec<Item>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Item {
    message_id: String,
    unique_id: String,
    datetime: String,
    title: String,
    content: String,
    #[serde(deserialize_with = "crate::common::bounded_list")]
    tags: Vec<String>,
    #[serde(deserialize_with = "crate::common::bounded_list")]
    images: Vec<String>,
    #[serde(deserialize_with = "crate::common::bounded_list")]
    links: Vec<RawLink>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct RawLink {
    #[serde(rename = "type")]
    kind: String,
    url: String,
    password: String,
    datetime: String,
    work_title: String,
}

fn datetime(value: &str) -> String {
    OffsetDateTime::parse(value.trim(), &Rfc3339)
        .ok()
        .and_then(|time| time.format(&Rfc3339).ok())
        .unwrap_or_else(|| ZERO_TIME.into())
}

pub struct IkanTv;
impl IkanTv {
    fn valid(raw: &str, kind: &str) -> bool {
        match kind {
            "magnet" => raw
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("magnet:?")),
            "ed2k" => raw
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ed2k://")),
            _ => Url::parse(raw).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
            }),
        }
    }
    fn convert(item: Item, mut budget: Option<&mut MediaTagBudget>) -> Option<Record> {
        let single = item.links.len() == 1;
        let title = if single
            && item.title.strip_suffix("「合集」") == Some(item.links[0].work_title.as_str())
        {
            item.title.strip_suffix("「合集」").unwrap_or(&item.title)
        } else {
            &item.title
        };
        let mut evidence = crate::common::media_tags::LinkEvidence::default();
        let mut links = Vec::new();
        for raw in item.links {
            let kind = raw.kind.trim().to_ascii_lowercase();
            if !matches!(
                kind.as_str(),
                "quark"
                    | "uc"
                    | "baidu"
                    | "aliyun"
                    | "guangya"
                    | "xunlei"
                    | "tianyi"
                    | "115"
                    | "123"
                    | "mobile"
                    | "pikpak"
                    | "magnet"
                    | "ed2k"
            ) {
                continue;
            }
            let url = raw.url.trim();
            if url.is_empty() || !Self::valid(url, &kind) {
                continue;
            }
            if let Some(budget) = &mut budget {
                let local = if raw.work_title == item.title {
                    ""
                } else {
                    &raw.work_title
                };
                evidence.observe(url, &raw.password, budget.read(local, 512));
            }
            links.push(Link {
                media_tags: Default::default(),
                kind,
                url: url.into(),
                password: raw.password,
                datetime: datetime(&raw.datetime),
                work_title: raw.work_title,
            });
        }
        if links.is_empty() {
            return None;
        }
        if let Some(budget) = budget {
            let fallback = single
                .then(|| {
                    crate::common::media_tags::shared(budget, title, &item.content, &item.tags)
                })
                .flatten();
            evidence.apply(&mut links, fallback);
        }
        let id = if item.unique_id.trim().is_empty() {
            item.message_id.trim()
        } else {
            item.unique_id.trim()
        };
        if id.is_empty() {
            return None;
        }
        let id = id.strip_prefix("ikantv-").unwrap_or(id);
        Some(Record {
            unique_id: format!("ikantv-{id}"),
            message_id: item.message_id,
            datetime: datetime(&item.datetime),
            title: item.title,
            content: item.content,
            links,
            tags: item.tags,
            images: item.images,
            ..Default::default()
        })
    }

    fn decode(
        bytes: &[u8],
        mut budget: Option<&mut MediaTagBudget>,
    ) -> Result<Vec<Record>, PluginError> {
        let response: Response = serde_json::from_slice(bytes)?;
        if response.code != 0 || response.data.len() > 50 {
            return Err(PluginError::Invalid);
        }
        Ok(response
            .data
            .into_iter()
            .filter_map(|item| Self::convert(item, budget.as_deref_mut()))
            .collect())
    }

    pub(crate) async fn run(
        ctx: &SearchContext,
        keyword: &str,
        endpoint: &str,
    ) -> Result<(), PluginError> {
        let mut url = Url::parse(endpoint)?;
        url.query_pairs_mut()
            .append_pair("kw", keyword)
            .append_pair("limit", "50");
        if let Some(title) = ctx
            .ext
            .get("title_en")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            url.query_pairs_mut().append_pair("title_en", title);
        }
        let headers = JsonHeaders {
            referer: REFERER,
            user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36",
            language: "zh-CN,zh;q=0.9,en;q=0.8",
            send_origin: false,
            no_cache: false,
        };
        feed::search(ctx, keyword, url, headers, None, |bytes| {
            Self::decode(bytes, ctx.tag_budget().as_deref_mut())
        })
        .await
    }
}

#[async_trait]
impl AsyncPlugin for IkanTv {
    fn name(&self) -> &str {
        "ikantv"
    }
    fn cache_version(&self) -> &str {
        "2"
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        Self::run(ctx, keyword, ENDPOINT).await
    }
}

#[cfg(test)]
#[test]
fn rejects_invalid_api_responses() {
    for raw in [r#"{"code":1,"data":[]}"#, r#"{"code":0}"#, r#"{"data":[]}"#] {
        assert!(IkanTv::decode(raw.as_bytes(), None).is_err());
    }
}

#[test]
fn template_collection_suffix_does_not_label_single_mirrors() -> anyhow::Result<()> {
    MediaTagBudget::warm_up();
    let make = |name: &str, title: &str, extra: bool| {
        let mut links = vec![
            serde_json::json!({"type":"quark","url":"https://pan.quark.cn/s/x","work_title":name}),
        ];
        if extra {
            links.push(serde_json::json!({"type":"invalid","url":"https://example.org"}));
        }
        serde_json::json!({"code":0,"data":[{"message_id":"1","title":title,"links": links}]})
    };
    for (name, title, extra, expected) in [
        ("仙逆 4K", "仙逆 4K「合集」", false, vec!["4K"]),
        ("三部曲合集", "三部曲合集「合集」", false, vec!["合集"]),
        ("仙逆", "仙逆 - 4K「合集」", true, vec![]),
    ] {
        let rows = IkanTv::decode(
            make(name, title, extra).to_string().as_bytes(),
            Some(&mut Default::default()),
        )?;
        assert_eq!(rows[0].links.len(), 1);
        assert_eq!(
            rows[0].links[0].media_tags.names().collect::<Vec<_>>(),
            expected
        );
    }
    Ok(())
}
