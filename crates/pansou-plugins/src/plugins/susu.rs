use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME, bounded_list,
    html::{CHROME_124, HtmlRequest, numeric_html_id},
    query_password, utc_datetime,
};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use dom_query::Document;
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record, link_type};
use pansou_net::JsonHeaders;
use serde::Deserialize;
use std::{collections::HashSet, time::Duration};
use tokio::{
    sync::Semaphore,
    time::{sleep, timeout, timeout_at},
};
use url::Url;

pub struct Susu;
const CONCURRENCY: usize = 4;
const MAX_POSTS: usize = 20;
const MAX_BUTTONS: usize = 16;

fn listing(doc: &Document, base: &Url, keyword: &str) -> Result<Vec<Record>, PluginError> {
    let items = doc.select(".post-list-item");
    if items.is_empty() && doc.select_single(".post-list, .no-results").is_empty() {
        return Err(PluginError::Invalid);
    }
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let keyword = keyword.to_lowercase();
    for item in items.iter() {
        let anchor = item.select_single(".post-info h2 a");
        let title = anchor.text();
        let lower = title.to_lowercase();
        if title.trim().is_empty() || !keyword.split_whitespace().all(|word| lower.contains(word)) {
            continue;
        }
        let id = item
            .attr("id")
            .and_then(|raw| raw.strip_prefix("item-").map(str::to_owned))
            .or_else(|| {
                let url = base.join(&anchor.attr("href")?).ok()?;
                numeric_html_id(&url).map(str::to_owned)
            });
        let Some(id) =
            id.filter(|id| (1..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        if rows.len() >= MAX_POSTS {
            return Err(PluginError::Budget);
        }
        let date = item
            .select_single(".list-footer time.b2timeago")
            .attr_or("datetime", "");
        rows.push(Record {
            unique_id: format!("susu-{id}"),
            title: title.trim().to_owned(),
            datetime: utc_datetime(&date),
            content: item.select(".post-excerpt").text().trim().to_owned(),
            tags: item
                .select(".post-list-cat-item")
                .iter()
                .map(|node| node.text().trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
            ..Default::default()
        });
    }
    Ok(rows)
}

#[derive(Deserialize)]
struct Groups(#[serde(deserialize_with = "bounded_list")] Vec<Group>);
#[derive(Deserialize)]
struct Group {
    #[serde(default, deserialize_with = "bounded_list")]
    button: Vec<serde::de::IgnoredAny>,
}
#[derive(Deserialize)]
struct Detail {
    button: Button,
}
#[derive(Deserialize)]
struct Button {
    url: String,
    #[serde(default)]
    name: String,
    attr: Option<Attributes>,
}
#[derive(Deserialize)]
struct Attributes {
    tq: Option<String>,
}

fn download_url(value: String) -> Result<String, PluginError> {
    if value.len() > 32 * 1024 {
        return Err(PluginError::Invalid);
    }
    if value.starts_with("https://") || value.starts_with("http://") {
        return Ok(value);
    }
    // Some public button responses carry data.url in a base64url JSON envelope.
    #[derive(Deserialize)]
    struct Payload {
        data: Download,
    }
    #[derive(Deserialize)]
    struct Download {
        url: String,
    }
    let mut fields = value.split('.');
    let payload = fields.nth(1).ok_or(PluginError::Invalid)?;
    if fields.next().is_none() || fields.next().is_some() {
        return Err(PluginError::Invalid);
    }
    let raw = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| PluginError::Invalid)?;
    Ok(serde_json::from_slice::<Payload>(&raw)?.data.url)
}

fn link(button: Button) -> Result<Link, PluginError> {
    let raw = download_url(button.url)?;
    let raw = raw.trim();
    if raw.len() > 8192 {
        return Err(PluginError::Invalid);
    }
    let url = Url::parse(raw)?;
    if !matches!(url.scheme(), "https" | "http") || !url.has_host() {
        return Err(PluginError::Invalid);
    }
    let mut kind = link_type(&url);
    if kind == "others" {
        let name = button.name.to_lowercase();
        for (label, disk) in [
            ("百度", "baidu"),
            ("阿里", "aliyun"),
            ("迅雷", "xunlei"),
            ("夸克", "quark"),
            ("天翼", "tianyi"),
            ("115", "115"),
            ("uc", "uc"),
            ("移动", "mobile"),
            ("彩云", "mobile"),
            ("123", "123"),
            ("pikpak", "pikpak"),
        ] {
            if name.contains(label) {
                kind = disk;
                break;
            }
        }
    }
    let mut password = query_password(&url, &["pwd", "password", "passcode", "code"]);
    if password.is_empty()
        && let Some(code) = button.attr.and_then(|a| a.tq)
    {
        password = code.trim().to_owned();
    }
    if password.len() > 256 {
        return Err(PluginError::Invalid);
    }
    Ok(Link {
        kind: kind.into(),
        url: raw.to_owned(),
        password,
        datetime: ZERO_TIME.into(),
        ..Default::default()
    })
}

struct Downloads<'a> {
    ctx: &'a SearchContext,
    base: &'a Url,
    slots: Semaphore,
}

impl Downloads<'_> {
    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        path: String,
        form: String,
    ) -> Result<T, PluginError> {
        let url = self.base.join(&format!("?rest_route=/b2/v1/{endpoint}"))?;
        let referer = self.base.join(&path)?;
        let headers = JsonHeaders {
            referer: referer.as_str(),
            user_agent: CHROME_124,
            language: "zh-CN,zh;q=0.9,en;q=0.8",
            send_origin: true,
            no_cache: false,
        };
        let fetch = || async {
            // Posts and individual buttons share one limit. No parent holds a
            // permit or a response while waiting for child requests.
            let _slot = self
                .slots
                .acquire()
                .await
                .map_err(|_| PluginError::Cancelled)?;
            self.ctx
                .http
                .post_form(url.clone(), headers, &form, 2 << 20)
                .await
                .map_err(PluginError::from)
        };
        let request = async {
            let response = match fetch().await {
                Err(PluginError::Network(pansou_net::Error::Http(error)))
                    if error.status().is_none() =>
                {
                    sleep(Duration::from_millis(500)).await;
                    fetch().await?
                }
                response => response?,
            };
            if response.status != 200 {
                return Err(PluginError::Invalid);
            }
            Ok(serde_json::from_slice(&response.bytes)?)
        };
        timeout(Duration::from_secs(20), request)
            .await
            .map_err(|_| PluginError::Timeout)?
    }

    async fn button(
        &self,
        id: &str,
        group: usize,
        button: usize,
    ) -> Result<(Link, Option<pansou_core::MediaEvidence>), PluginError> {
        let path = format!("download?post_id={id}&index={group}&i={button}");
        let form = format!("guest=&i={button}&index={group}&post_id={id}");
        let data: Detail = self.post("getDownloadPageData", path, form).await?;
        let evidence = self
            .ctx
            .tag_budget()
            .and_then(|mut budget| budget.read(&data.button.name, 512));
        Ok((link(data.button)?, evidence))
    }

    async fn post_links(&self, mut row: Record) -> Result<(), PluginError> {
        let id = row
            .unique_id
            .strip_prefix("susu-")
            .ok_or(PluginError::Invalid)?;
        let groups: Groups = self
            .post(
                "getDownloadData",
                format!("{id}.html"),
                format!("guest=&post_id={id}"),
            )
            .await?;
        let mut slots = Vec::new();
        for (group, items) in groups.0.into_iter().enumerate() {
            if slots.len() + items.button.len() > MAX_BUTTONS {
                return Err(PluginError::Budget);
            }
            slots.extend((0..items.button.len()).map(|i| (group, i)));
        }
        let mut failure = None;
        let mut tags = crate::common::media_tags::LinkEvidence::default();
        {
            let mut results = stream::iter(slots)
                .map(|(group, i)| self.button(id, group, i))
                .buffered(CONCURRENCY);
            while let Some(result) = results.next().await {
                match result {
                    Ok((link, evidence)) => {
                        if self.ctx.media_tags.is_some() {
                            tags.observe(&link.url, &link.password, evidence);
                        }
                        if !row.links.contains(&link) {
                            row.links.push(link);
                        }
                    }
                    Err(error @ (PluginError::Cancelled | PluginError::Budget)) => {
                        return Err(error);
                    }
                    Err(PluginError::RateLimited) => {
                        failure = Some(PluginError::RateLimited);
                        break;
                    }
                    Err(error) => failure = Some(error),
                }
            }
        }
        if row.links.is_empty() {
            return Err(failure.unwrap_or(PluginError::Invalid));
        }
        if let Some(mut budget) = self.ctx.tag_budget() {
            let fallback = (row.links.len() == 1)
                .then(|| budget.read(&row.title, 512))
                .flatten();
            tags.apply(&mut row.links, fallback);
        }
        self.ctx.publish(vec![row]).await?;
        failure.map_or(Ok(()), Err)
    }
}

async fn run(ctx: &SearchContext, base: &Url, keyword: &str) -> Result<(), PluginError> {
    let mut url = base.clone();
    url.query_pairs_mut()
        .append_pair("type", "post")
        .append_pair("s", keyword);
    let rows = HtmlRequest {
        base,
        user_agent: CHROME_124,
        cache_control: None,
        max_bytes: 4 << 20,
        retry_ms: &[500],
        seconds: 30,
    }
    .parse_page(ctx, &url, |doc| listing(doc, base, keyword))
    .await?;
    let downloads = Downloads {
        ctx,
        base,
        slots: Semaphore::new(CONCURRENCY),
    };
    let mut posts = stream::iter(rows)
        .map(|row| downloads.post_links(row))
        .buffer_unordered(CONCURRENCY);
    let mut failure = None;
    while let Some(result) = posts.next().await {
        match result {
            Err(
                error @ (PluginError::Cancelled | PluginError::Budget | PluginError::RateLimited),
            ) => return Err(error),
            Err(error) => failure = Some(error),
            Ok(()) => (),
        }
    }
    failure.map_or(Ok(()), Err)
}

#[async_trait]
impl AsyncPlugin for Susu {
    fn name(&self) -> &str {
        "susu"
    }
    fn priority(&self) -> u8 {
        1
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let base = Url::parse("https://susuifa.com/")?;
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(ctx.background_deadline, run(ctx, &base, keyword)) => result.map_err(|_| PluginError::Timeout)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::Uri, routing::get};
    use serde_json::Value;

    #[tokio::test]
    async fn replays_go_forms_buttons_and_partial_failure() -> Result<(), Box<dyn std::error::Error>>
    {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/susu_go.json"))?;
        for partial in [false, true] {
            let html = fixture["listing"]
                .as_str()
                .ok_or(PluginError::Invalid)?
                .to_owned();
            let groups = fixture["groups"].clone();
            let mut buttons = fixture["buttons"].clone();
            if partial {
                buttons["0:1"]["button"]["url"] = "malformed".into();
            }
            let app = Router::new().route(
                "/",
                get(move |uri: Uri| async move {
                    assert_eq!(uri.query(), Some("type=post&s=demo+4k"));
                    html
                })
                .post(move |uri: Uri, body: String| async move {
                    if uri.query() == Some("rest_route=/b2/v1/getDownloadData") {
                        assert_eq!(body, "guest=&post_id=628");
                        return Json(groups);
                    }
                    assert_eq!(uri.query(), Some("rest_route=/b2/v1/getDownloadPageData"));
                    let fields = url::form_urlencoded::parse(body.as_bytes())
                        .collect::<std::collections::HashMap<_, _>>();
                    let (group, button) = (&fields["index"], &fields["i"]);
                    assert_eq!(body, format!("guest=&i={button}&index={group}&post_id=628"));
                    Json(buttons[format!("{group}:{button}")].clone())
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let (ctx, mut messages) = crate::common::test_context("susu")?;
            let result = run(&ctx, &base, "demo 4k").await;
            let mut rows = messages.try_recv()?.1;
            assert_eq!(rows.len(), 1);
            rows[0].links.sort_by(|a, b| a.url.cmp(&b.url));
            let mut expected = fixture["results"].clone();
            if partial {
                assert!(matches!(result, Err(PluginError::Invalid)));
                expected[0]["links"]
                    .as_array_mut()
                    .ok_or(PluginError::Invalid)?
                    .pop();
            } else {
                result?;
            }
            crate::common::compare_fixture(rows, expected)?;
            assert_eq!(ctx.http.limits().started_attempts(), 5);
            assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
            ctx.cancel.cancel();
            assert!(matches!(
                Susu.search(&ctx, "test").await,
                Err(PluginError::Cancelled)
            ));
            server.abort();
        }
        Ok(())
    }
}
