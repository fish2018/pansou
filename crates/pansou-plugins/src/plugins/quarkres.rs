use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME, bounded_list, feed, media_tags,
    mirrors::Mirrors,
};
use async_trait::async_trait;
use pansou_core::{Link, MediaEvidence, MediaTagBudget, Record};
use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

pub struct QuarkRes;

static MIRRORS: Mirrors<'static> =
    Mirrors::new(&["https://squark.cc.cd/", "https://imjiaozi.cc.cd/"]);

#[derive(Deserialize)]
struct Response {
    code: i32,
    #[serde(deserialize_with = "bounded_list")]
    data: Vec<Item>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Item {
    unique_id: String,
    title: String,
    content: String,
    datetime: Option<String>,
    #[serde(deserialize_with = "bounded_list")]
    links: Vec<Share>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Share {
    url: String,
    password: String,
}

// Both hosts serve the same catalog. Keep attribution stable across failover.
fn source_id(raw: &str, first_url: &str) -> String {
    let id = raw.trim();
    let id = id
        .strip_prefix("quarkres-")
        .or_else(|| id.strip_prefix("imjiaozi-"))
        .unwrap_or(id);
    let id = if id.is_empty() { first_url } else { id };
    format!("quarkres-{id}")
}

fn decode(
    bytes: &[u8],
    mut budget: Option<&mut MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    let response = serde_json::from_slice::<Response>(bytes);
    // Rejections may omit data or put an error message in its place.
    let code = match &response {
        Ok(response) => response.code,
        Err(_) => {
            #[derive(Deserialize)]
            struct Status {
                code: i32,
            }
            serde_json::from_slice::<Status>(bytes)?.code
        }
    };
    match code {
        200 => {}
        401 | 403 | 428 => return Err(PluginError::Protected),
        429 => return Err(PluginError::RateLimited),
        _ => return Err(PluginError::Invalid),
    }
    let mut rows = Vec::new();
    for item in response?.data {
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
                    media_tags::shared(budget, &item.title, &item.content, &[])
                        .unwrap_or_default()
                        .tags()
                } else {
                    MediaEvidence::default().tags()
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
        if let Some(first) = links.first() {
            rows.push(Record {
                unique_id: source_id(&item.unique_id, &first.url),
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

async fn fetch(
    ctx: &SearchContext,
    keyword: &str,
    mirrors: &Mirrors<'_>,
) -> Result<Vec<Record>, PluginError> {
    mirrors
        .first(ctx, |base, _| async move {
            let body = feed::get_json(ctx, base, "api/search", &[("kw", keyword)]).await?;
            decode(&body.bytes, ctx.tag_budget().as_deref_mut())
        })
        .await
}

#[async_trait]
impl AsyncPlugin for QuarkRes {
    fn name(&self) -> &str {
        "quarkres"
    }

    fn priority(&self) -> u8 {
        2
    }

    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            return Ok(());
        }
        let rows = fetch(ctx, keyword, &MIRRORS).await?;
        if !rows.is_empty() {
            ctx.publish(rows).await?;
        }
        Ok(())
    }
}

#[test]
fn matches_go_and_requires_a_quark_host() -> Result<(), PluginError> {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/fixtures/quarkres_go.json"))?;
    let raw = fixture["pages"]["/api/search"]
        .as_str()
        .ok_or(PluginError::Invalid)?;
    for id in ["quarkres-123", "imjiaozi-123", "123"] {
        let rows = decode(raw.replace("quarkres-123", id).as_bytes(), None)?;
        crate::common::compare_fixture(rows, fixture["results"].clone())?;
    }
    let rows = decode(raw.replace("quarkres-123", "").as_bytes(), None)?;
    assert_eq!(rows[0].unique_id, "quarkres-https://pan.quark.cn/s/example");
    assert!(
        decode(
            raw.replace("pan.quark.cn", "pan.quark.cn.example.org")
                .as_bytes(),
            None,
        )?
        .is_empty()
    );
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn only_an_unavailable_primary_uses_the_backup() -> Result<(), Box<dyn std::error::Error>> {
    use axum::{Json, Router, http::StatusCode, routing::get};
    use serde_json::json;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}/", listener.local_addr()?);
    let backup = format!("{root}backup/");
    let app = Router::new()
        .route(
            "/empty/api/search",
            get(|| async { Json(json!({"code":200,"data":[]})) }),
        )
        .route(
            "/blocked/api/search",
            get(|| async { Json(json!({"code":403})) }),
        )
        .route(
            "/limited/api/search",
            get(|| async { Json(json!({"code":429,"data":null})) }),
        )
        .route(
            "/down/api/search",
            get(|| async { StatusCode::BAD_GATEWAY }),
        )
        .route(
            "/backup/api/search",
            get(|| async {
                Json(json!({"code":200,"data":[{
                    "unique_id":"imjiaozi-42",
                    "links":[{"url":"https://pan.quark.cn/s/example"}]
                }]}))
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let (ctx, _rx) = crate::common::test_context("quarkres")?;
    let search = async |primary: &str| {
        let base = format!("{root}{primary}/");
        let urls = [base.as_str(), backup.as_str()];
        fetch(&ctx, "fixture", &Mirrors::new(&urls)).await
    };
    assert!(search("empty").await?.is_empty());
    assert!(matches!(
        search("blocked").await,
        Err(PluginError::Protected)
    ));
    assert!(matches!(
        search("limited").await,
        Err(PluginError::RateLimited)
    ));
    let rows = search("down").await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].unique_id, "quarkres-42");
    assert_eq!(rows[0].source(), "plugin:quarkres");
    server.abort();
    Ok(())
}
