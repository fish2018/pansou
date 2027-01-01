use crate::common::{AsyncPlugin, PluginError, SearchContext, datetime_or_now, html};
use async_trait::async_trait;
use pansou_core::{Record, message_links, message_links_with_tags};
use pansou_net::JsonHeaders;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

pub(super) const QUARK4K: Forum = Forum {
    id: "quark4k",
    base: "https://quark4k.com/",
    only_quark: true,
    page_size: 50,
};
pub(super) const DYYJ: Forum = Forum {
    id: "dyyj",
    base: "https://bbs.dyyjmax.org/",
    only_quark: false,
    page_size: 20,
};
pub(super) const QUARKSOO: Forum = Forum {
    id: "quarksoo",
    base: "https://quarkzy.com/",
    only_quark: true,
    page_size: 50,
};

#[derive(Clone, Copy)]
pub(super) struct Forum {
    pub id: &'static str,
    base: &'static str,
    only_quark: bool,
    page_size: usize,
}

#[derive(Deserialize)]
struct Page<'a> {
    #[serde(borrow, deserialize_with = "crate::common::bounded_list")]
    data: Vec<Discussion<'a>>,
    #[serde(borrow, default, deserialize_with = "crate::common::bounded_list")]
    included: Vec<Post<'a>>,
    #[serde(default)]
    links: Option<Pagination>,
}

// The server uses both shapes when there is no next page.
#[derive(Deserialize)]
#[serde(untagged)]
enum Pagination {
    Object { next: Option<String> },
    Empty([(); 0]),
}

#[derive(Deserialize)]
struct Discussion<'a> {
    id: &'a str,
    attributes: DiscussionAttributes,
    #[serde(borrow, default)]
    relationships: Relationships<'a>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscussionAttributes {
    title: String,
    #[serde(default)]
    created_at: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Relationships<'a> {
    #[serde(borrow)]
    most_relevant_post: Option<Relationship<'a>>,
    #[serde(borrow)]
    first_post: Option<Relationship<'a>>,
}

#[derive(Deserialize)]
struct Relationship<'a> {
    #[serde(borrow)]
    data: Option<PostId<'a>>,
}

#[derive(Deserialize)]
struct PostId<'a> {
    id: &'a str,
}

#[derive(Deserialize)]
struct Post<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    attributes: PostAttributes,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PostAttributes {
    content_html: Option<String>,
}

fn parse_page(
    source: Forum,
    bytes: &[u8],
    keyword: &str,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<(Vec<Record>, bool), PluginError> {
    let Page {
        data,
        included,
        links,
    } = serde_json::from_slice(bytes)?;
    let posts: HashMap<_, _> = included
        .into_iter()
        .filter(|post| post.kind == "posts")
        .filter_map(|post| Some((post.id, post.attributes.content_html?)))
        .collect();
    let keyword = keyword.to_lowercase();
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    for discussion in data {
        let title = discussion.attributes.title;
        let lower_title = title.to_lowercase();
        if !keyword
            .split_whitespace()
            .all(|word| lower_title.contains(word))
        {
            continue;
        }
        let relations = discussion.relationships;
        let candidates = [relations.most_relevant_post, relations.first_post];
        for relation in candidates.into_iter().flatten() {
            let Some(post) = relation.data.and_then(|data| posts.get(data.id)) else {
                continue;
            };
            let doc = html::document(post.as_bytes(), encoding_rs::UTF_8)?;
            let body = doc.select("body");
            let content = body.text().to_string();
            let anchors = body
                .select("a[href]")
                .iter()
                .take(512)
                .filter_map(|node| Some((node.attr("href")?.to_string(), node.text().to_string())))
                .collect::<Vec<_>>();
            let mut links = message_links(&content, &anchors, &title);
            if let Some(budget) = budget.as_deref_mut().filter(|budget| budget.available()) {
                let tagged =
                    message_links_with_tags(&body.formatted_text(), &anchors, &title, Some(budget));
                for link in &mut links {
                    if let Some(tagged) = tagged
                        .iter()
                        .find(|other| other.url == link.url && other.password == link.password)
                    {
                        link.media_tags = tagged.media_tags;
                    }
                }
            }
            if source.only_quark {
                links.retain(|link| link.kind == "quark");
            }
            if links.is_empty() {
                continue;
            }
            if seen.insert(discussion.id) {
                let datetime = datetime_or_now(
                    discussion
                        .attributes
                        .created_at
                        .as_deref()
                        .and_then(|date| OffsetDateTime::parse(date.trim(), &Rfc3339).ok()),
                );
                for link in &mut links {
                    link.datetime.clone_from(&datetime);
                }
                records.push(Record {
                    unique_id: format!("{}-{}", source.id, discussion.id),
                    title,
                    content: html::clean(&content),
                    datetime,
                    links,
                    ..Default::default()
                });
            }
            break;
        }
    }
    let more = matches!(links, Some(Pagination::Object { next: Some(next) }) if !next.is_empty());
    Ok((records, more))
}

#[async_trait]
impl AsyncPlugin for Forum {
    fn name(&self) -> &str {
        self.id
    }

    fn cache_version(&self) -> &str {
        "2"
    }

    fn skip_service_filter(&self) -> bool {
        true
    }

    fn independent_details(&self) -> bool {
        true
    }

    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let mut seen = HashSet::new();
        let page_size = self.page_size;
        for offset in [0, page_size] {
            let mut url = Url::parse(self.base)?.join("api/discussions")?;
            url.query_pairs_mut()
                .append_pair("filter[q]", keyword)
                .append_pair("include", "firstPost,mostRelevantPost")
                .append_pair("page[limit]", &page_size.to_string());
            if offset != 0 {
                url.query_pairs_mut()
                    .append_pair("page[offset]", &offset.to_string());
            }
            let headers = JsonHeaders {
                referer: self.base,
                user_agent: "PanSou-Rust/1.0",
                language: "zh-CN,zh;q=0.9",
                send_origin: false,
                no_cache: false,
            };
            let body = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(PluginError::Cancelled),
                _ = tokio::time::sleep_until(ctx.background_deadline) => return Err(PluginError::Timeout),
                result = ctx.http.request_json(url, headers, None, 4 << 20) => result?,
            };
            if body.status != 200 {
                return Err(PluginError::Invalid);
            }
            let (mut records, more) =
                parse_page(*self, &body.bytes, keyword, ctx.tag_budget().as_deref_mut())?;
            drop(body);
            records.retain(|record| seen.insert(record.unique_id.clone()));
            if !records.is_empty() {
                ctx.publish(records).await?;
            }
            if !more {
                break;
            }
        }
        Ok(())
    }
}

#[test]
fn first_post_fallback_keeps_shares_and_handles_both_pagination_shapes() -> anyhow::Result<()> {
    let payload = serde_json::json!({
        "data": [
            {"id":"1","attributes":{"title":"仙逆 4K","createdAt":"2026-12-27T08:00:00Z"},"relationships":{
                "mostRelevantPost":{"data":null},"firstPost":{"data":{"id":"11"}}}},
            {"id":"2","attributes":{"title":"其他"},"relationships":{"firstPost":{"data":{"id":"11"}}}},
            {"id":"3","attributes":{"title":"仙逆"},"relationships":{
                "mostRelevantPost":{"data":{"id":"13"}},"firstPost":{"data":{"id":"11"}}}}
        ],
        "included": [
            {"type":"users","id":"11","attributes":{}},
            {"type":"posts","id":"11","attributes":{"contentHtml":
                "<p><a href=\"https://pan.quark.cn/s/demo?pwd=4321\">打开</a> https://pan.quark.cn/s/plain 提取码：a123</p>"}},
            {"type":"posts","id":"13","attributes":{"contentHtml":
                "<p>https://pan.quark.cn.example.org/s/fake</p>"}}
        ],
        "links": []
    });
    let started = OffsetDateTime::now_utc();
    let (rows, more) = parse_page(QUARK4K, payload.to_string().as_bytes(), "仙逆", None)?;
    assert!(!more);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].unique_id, "quark4k-1");
    assert_eq!(rows[0].links.len(), 2);
    assert_eq!(rows[0].links[0].password, "4321");
    assert_eq!(rows[0].links[1].password, "a123");
    assert_eq!(rows[0].links[0].datetime, "2026-12-27T08:00:00Z");
    assert_eq!(rows[1].unique_id, "quark4k-3");
    let fetched = OffsetDateTime::parse(&rows[1].datetime, &Rfc3339)?;
    assert!((started..=OffsetDateTime::now_utc()).contains(&fetched));
    assert_eq!(rows[1].links[0].datetime, rows[1].datetime);
    let (_, more) = parse_page(
        QUARK4K,
        br#"{"data":[],"links":{"next":"https://example.org"}}"#,
        "x",
        None,
    )?;
    assert!(more);
    Ok(())
}

#[test]
fn forum_drives_and_ids_are_source_specific() -> anyhow::Result<()> {
    let json = serde_json::json!({
        "data":[{"id":"7","attributes":{"title":"demo"},"relationships":{"firstPost":{"data":{"id":"8"}}}}],
        "included":[{"type":"posts","id":"8","attributes":{"contentHtml":
             "<p>https://pan.baidu.com/s/demo 提取码：a123 https://pan.quark.cn/s/example</p>"}}]
    });
    for (source, expected) in [(DYYJ, 2), (QUARKSOO, 1), (QUARK4K, 1)] {
        let (rows, _) = parse_page(source, json.to_string().as_bytes(), "demo", None)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].unique_id, format!("{}-7", source.id));
        assert_eq!(rows[0].links.len(), expected);
    }
    Ok(())
}
