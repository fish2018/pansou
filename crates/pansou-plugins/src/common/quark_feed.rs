use super::{PluginError, SearchContext, ZERO_TIME, feed};
use pansou_core::{Link, Record};
use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

#[derive(Deserialize)]
struct Response {
    code: i32,
    #[serde(deserialize_with = "crate::common::bounded_list")]
    data: Vec<Item>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Item {
    unique_id: String,
    title: String,
    content: String,
    datetime: Option<String>,
    #[serde(deserialize_with = "crate::common::bounded_list")]
    links: Vec<Share>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Share {
    url: String,
    password: String,
}

pub(crate) async fn fetch(
    ctx: &SearchContext,
    base: &str,
    keyword: &str,
) -> Result<Vec<Record>, PluginError> {
    let body = feed::get_json(ctx, base, "api/search", &[("kw", keyword)]).await?;
    decode(&body.bytes, ctx.tag_budget().as_deref_mut())
}

pub(crate) fn decode(
    bytes: &[u8],
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    let response: Response = serde_json::from_slice(bytes)?;
    if response.code != 200 {
        return Err(PluginError::Invalid);
    }
    let mut rows = Vec::new();
    for item in response.data {
        let datetime = match item.datetime {
            Some(raw) => OffsetDateTime::parse(&raw, &Rfc3339)
                .ok()
                .and_then(|value| value.format(&Rfc3339).ok())
                .ok_or(PluginError::Invalid)?,
            None => ZERO_TIME.into(),
        };
        let media_tags = budget
            .as_deref_mut()
            .map(|budget| {
                if item.links.len() == 1 {
                    super::media_tags::shared(budget, &item.title, &item.content, &[])
                        .unwrap_or_default()
                        .tags()
                } else {
                    pansou_core::MediaEvidence::default().tags()
                }
            })
            .unwrap_or_default();
        let mut links = Vec::new();
        for share in item.links {
            if Url::parse(&share.url).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https") && url.host_str() == Some("pan.quark.cn")
            }) {
                links.push(Link {
                    media_tags,
                    kind: "quark".into(),
                    url: share.url,
                    password: share.password,
                    datetime: datetime.clone(),
                    ..Default::default()
                });
            }
        }
        if !links.is_empty() {
            rows.push(Record {
                unique_id: item.unique_id,
                title: item.title,
                content: item.content,
                datetime,
                links,
                ..Default::default()
            });
        }
    }
    Ok(rows)
}
