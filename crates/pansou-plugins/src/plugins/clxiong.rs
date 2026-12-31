use crate::common::ZERO_TIME;
use crate::common::html::{HtmlSource, Listing, Options, Row, Search};
use crate::common::{PluginError, html::legacy_id};
use dom_query::{Document, Selection};
use pansou_core::{Link, Record};
use regex::Regex;
use std::sync::LazyLock;
use time::{Date, format_description::well_known::Rfc3339};
use url::Url;

const RULE: &str = r##"schema_version = 1
id = "clxiong"
target = "https://www.cilixiong.org/"
method = "POST"
encoding = "UTF-8"
selector = "dom_query@0.30.1"
path = "/e/search/index.php"
form = "classid=1%2C2&keyboard={keyword}&show=title&tempid=1"
max_pages = 1
max_attempts = 3
timeout_seconds = 30
max_response_bytes = 4194304
max_detail_bytes = 4194304
max_details = 30
max_magnets_per_detail = 1024
detail_concurrency = 5
empty = "empty_container"
parse_error = "keep_verified_details"
user_agent = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36"
container = ".row.row-cols-2.row-cols-lg-4"
items = ".row.row-cols-2.row-cols-lg-4 .col"
anchor = "a[href*='/drama/'], a[href*='/movie/']"
content = [".mv_down"]
output = "clxiong"
"##;

pub(super) const SOURCE: HtmlSource = HtmlSource {
    rule: RULE,
    encoding: encoding_rs::UTF_8,
    output: "clxiong",
    search: Search::Form,
    listing: Listing::Rows(|_, item, node, _| {
        if listing(&mut item.row, node, &item.url) {
            Ok(Row::Keep(None))
        } else {
            Ok(Row::Skip)
        }
    }),
    detail: |plugin, doc, content, item, budget| {
        detail(doc, content, item.row, plugin.magnet_limit(), budget)
    },
    options: Options {
        priority: 2,
        skip_service_filter: true,
        title,
        detail_attempts: Some(1),
        detail_seconds: Some(20),
        retry_ms: [2000, 2000],
        bounded_magnets: true,
        independent_details: true,
        replay_keyword: "流浪地球",
        replay_local_dates: false,
        prepare_replay: |fixture, base| {
            // The summary contains the absolute detail URL at the original origin.
            for row in fixture.results.as_array_mut().ok_or(PluginError::Invalid)? {
                row["content"] = row["content"]
                    .as_str()
                    .ok_or(PluginError::Invalid)?
                    .replace("https://www.cilixiong.org/", base.as_str())
                    .into();
            }
            Ok(())
        },
        ..Options::DEFAULT
    },
    fixture: include_str!("../../../../tests/fixtures/clxiong_go.json"),
};

fn title(anchor: &Selection<'_>) -> String {
    anchor.select_single("h2.h4").text().trim().to_owned()
}

fn listing(row: &mut Record, node: &Selection<'_>, url: &Url) -> bool {
    static POSTER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"url\(['"]?([^'")]+)['"]?\)"#).unwrap_or_else(|e| panic!("{e}"))
    });
    if !(url.path().starts_with("/movie/") || url.path().starts_with("/drama/"))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    let id = url
        .path()
        .rsplit_once('/')
        .and_then(|(_, tail)| tail.strip_suffix(".html"))
        .filter(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()));
    row.unique_id = match id {
        Some(id) => format!("clxiong-{id}"),
        None => format!("clxiong-{}", legacy_id(url.path())),
    };
    let rating = node.select(".rank").text();
    let year = node.select(".small").last().text();
    let style = node.select_single(".card-img").attr_or("style", "");
    let poster = POSTER
        .captures(&style)
        .and_then(|cap| cap.get(1))
        .map_or("", |m| m.as_str());
    row.content = [
        ("评分", rating.trim()),
        ("年份", year.trim()),
        ("海报", poster),
        ("详情页", url.as_str()),
    ]
    .into_iter()
    .filter(|(_, value)| !value.is_empty())
    .map(|(key, value)| format!("{key}: {value}"))
    .collect::<Vec<_>>()
    .join(" | ");
    row.tags = vec!["磁力链接".into(), "影视".into()];
    true
}

fn update_date(raw: &str) -> Option<String> {
    let value = raw.trim().strip_prefix("最后更新于：")?.trim();
    let mut parts = value.split(['-', '/']);
    let year = parts.next()?;
    let month = parts.next()?.parse::<u8>().ok()?;
    let day = parts.next()?.parse().ok()?;
    if year.len() != 4 || parts.next().is_some() {
        return None;
    }
    Date::from_calendar_date(year.parse().ok()?, month.try_into().ok()?, day)
        .ok()?
        .midnight()
        .assume_utc()
        .format(&Rfc3339)
        .ok()
}

fn detail(
    doc: &Document,
    section: &Selection<'_>,
    mut base: Record,
    limit: usize,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    for node in doc.select(".mv_detail p").iter() {
        if let Some(date) = update_date(&node.text()) {
            base.datetime = date;
        }
    }
    // The original plugin gives every file its own record and note. Bound the
    // duplication of long titles and poster URLs before cloning the base row.
    let mut remaining = 4usize << 20;
    let fixed = base.payload_bytes() + Link::PAYLOAD_SIZE + 64;
    let mut rows = Vec::new();
    for anchor in section.select("a[href^='magnet:']").iter() {
        let Some(href) = anchor.attr("href") else {
            continue;
        };
        if !href.starts_with("magnet:?") {
            continue;
        }
        if rows.len() >= limit {
            return Err(PluginError::Budget);
        }
        let name = anchor.text();
        remaining = remaining
            .checked_sub(fixed + href.len() + name.len())
            .ok_or(PluginError::Budget)?;
        let mut row = base.clone();
        row.title.push('-');
        row.title.push_str(name.trim());
        if !rows.is_empty() {
            row.message_id = format!("-{}", rows.len() + 1);
            row.unique_id.push_str(&row.message_id);
        }
        row.links.push(Link {
            media_tags: budget
                .as_deref_mut()
                .map(|budget| budget.read(name.trim(), 512).unwrap_or_default().tags())
                .unwrap_or_default(),
            url: href.to_string(),
            kind: "magnet".into(),
            datetime: ZERO_TIME.into(),
            ..Default::default()
        });
        rows.push(row);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AsyncPlugin, HtmlPlugin};
    use axum::{
        Router,
        http::Uri,
        response::Redirect,
        routing::{get, post},
    };
    use serde_json::Value;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn a_later_invalid_detail_cannot_mask_budget_exhaustion()
    -> Result<(), Box<dyn std::error::Error>> {
        let listing = r#"<div class="row row-cols-2 row-cols-lg-4">
            <div class="col"><a href="/movie/1.html"><h2 class="h4">电影 A</h2></a></div>
            <div class="col"><a href="/movie/2.html"><h2 class="h4">电影 B</h2></a></div>
        </div>"#;
        let app = Router::new()
            .route("/e/search/index.php", post(move || async move { listing }))
            .route("/movie/1.html", get(|| async { "<".repeat(32_769) }))
            .route("/movie/2.html", get(|| async { "<h1>unavailable</h1>" }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let rule = RULE
            .replace("https://www.cilixiong.org/", &base)
            .replace("detail_concurrency = 5", "detail_concurrency = 1");
        let plugin = HtmlPlugin::compile("clxiong", Some(&rule))?;
        let (ctx, mut messages) = crate::common::test_context(plugin.name())?;
        assert!(matches!(
            plugin.search(&ctx, "电影").await,
            Err(PluginError::Budget)
        ));
        assert!(messages.try_recv().is_err());
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn redirected_form_and_file_records_match_go() -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture: Value = serde_json::from_str(SOURCE.fixture)?;
        let listing = fixture["listing"]
            .as_str()
            .ok_or(PluginError::Invalid)?
            .to_owned();
        let detail = fixture["detail"]
            .as_str()
            .ok_or(PluginError::Invalid)?
            .to_owned();
        let app = Router::new()
            .route("/e/search/index.php", post(|body:String| async move {
                assert_eq!(body,"classid=1%2C2&keyboard=%E6%B5%81%E6%B5%AA%E5%9C%B0%E7%90%83&show=title&tempid=1");
                Redirect::to("result/?searchid=7549")
            }))
            .route("/e/search/result/",get(move |uri:Uri| async move {
                assert_eq!(uri.query(),Some("searchid=7549"));listing
            }))
            .route("/movie/4466.html",get(move ||async move {detail}));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let rule = RULE.replace("https://www.cilixiong.org/", &base);
        let plugin = HtmlPlugin::compile("clxiong", Some(&rule))?;
        plugin.replay()?;
        let (ctx, mut messages) = crate::common::test_context(plugin.name())?;
        plugin.search(&ctx, "流浪地球").await?;
        let (_, rows) = messages.try_recv()?;
        for row in fixture["results"]
            .as_array_mut()
            .ok_or(PluginError::Invalid)?
        {
            row["content"] = row["content"]
                .as_str()
                .ok_or(PluginError::Invalid)?
                .replace("https://www.cilixiong.org/", &base)
                .into();
        }
        crate::common::compare_fixture(rows, fixture["results"].take())?;
        assert_eq!(ctx.http.limits().available_attempts(), 1);
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        assert!(plugin.independent_details() && plugin.skip_service_filter());
        server.abort();
        Ok(())
    }
}
