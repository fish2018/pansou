use crate::PluginError;
use crate::common::html::local_timestamp;
use crate::common::html::{HtmlSource, Listing, Options, Row, Search, add_detail_link};
use dom_query::Selection;
use pansou_core::Record;
use regex::Regex;
use std::sync::LazyLock;
use time::{Date, OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

const RULE: &str = r##"schema_version = 1
id = "jutoushe"
target = "https://1.star2.cn/"
method = "GET"
encoding = "UTF-8"
selector = "dom_query@0.30.1"
path = "/search/"
max_pages = 1
max_attempts = 3
timeout_seconds = 30
max_response_bytes = 4194304
max_detail_bytes = 6291456
max_details = 50
detail_concurrency = 6
empty = "empty_container"
parse_error = "fail_batch"
user_agent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36"
container = "ul.erx-list"
items = "ul.erx-list li.item"
anchor = ".a a.main"
content = [".dlipp-cont-bd"]
output = "jutoushe"
"##;

pub(super) const SOURCE: HtmlSource = HtmlSource {
    rule: RULE,
    encoding: encoding_rs::UTF_8,
    output: "jutoushe",
    search: Search::Param("keyword"),
    listing: Listing::Rows(|_, item, node, href| Ok(Row::Keep(listing(&mut item.row, href, node)))),
    detail: |_, _, content, item, budget| detail(content, item.row, budget),
    options: Options {
        priority: 1,
        title: |anchor| anchor.text().trim().to_owned(),
        detail_attempts: Some(1),
        detail_seconds: Some(15),
        ..Options::DEFAULT
    },
    fixture: include_str!("../../../../tests/fixtures/jutoushe_go.json"),
};

fn listing(row: &mut Record, href: &str, node: &Selection<'_>) -> Option<String> {
    static ID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"/[^/]+/([0-9]+)\.html").unwrap_or_else(|e| panic!("{e}")));
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("【([^】]+)】").unwrap_or_else(|e| panic!("{e}")));
    let id = ID
        .captures(href)
        .map_or_else(|| href.replace('/', "_"), |m| m[1].to_owned());
    row.unique_id = format!("jutoushe-{id}");
    row.content = format!("剧透社影视资源：{}", row.title);
    row.tags = TAG
        .captures_iter(&row.title)
        .take(64)
        .map(|m| m[1].to_owned())
        .collect();
    if row.tags.is_empty() {
        row.tags.push("影视资源".into());
    }
    jutoushe_date(node.select_single(".i span.time").text().trim())
}

fn jutoushe_date(raw: &str) -> Option<String> {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"([0-9]{4})年([0-9]{1,2})月([0-9]{1,2})日").unwrap_or_else(|e| panic!("{e}"))
    });
    if raw.len() == 10 {
        let date = format!("{raw}T00:00:00Z");
        OffsetDateTime::parse(&date, &Rfc3339).ok()?;
        return Some(date);
    }
    let fields = DATE.captures(raw)?;
    let date = Date::from_calendar_date(
        fields[1].parse().ok()?,
        fields[2].parse::<u8>().ok()?.try_into().ok()?,
        fields[3].parse().ok()?,
    )
    .ok()?;
    local_timestamp(date.midnight())
}

fn detail(
    content: &Selection<'_>,
    mut row: Record,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    let mut evidence = crate::common::media_tags::LinkEvidence::default();
    for anchor in content.select("a.dlipp-dl-btn[href]").iter() {
        let href = anchor.attr_or("href", "");
        let href = href.trim();
        let before = row.links.len();
        add_detail_link(&mut row.links, href, &[], |url: &Url| {
            if matches!(url.host_str(), Some("pan.baidu.com" | "www.pan.baidu.com")) {
                href.split_once("pwd=")
                    .and_then(|(_, rest)| rest.split('&').next())
                    .unwrap_or_default()
                    .to_owned()
            } else {
                String::new()
            }
        })?;
        if let (Some(budget), Some(link)) = (&mut budget, row.links.get(before)) {
            evidence.observe(
                &link.url,
                &link.password,
                budget.read(anchor.text().trim(), 512),
            );
        }
    }
    if let Some(budget) = budget {
        let fallback = (row.links.len() == 1)
            .then(|| budget.read(&row.title, 512))
            .flatten();
        evidence.apply(&mut row.links, fallback);
    }
    if row.links.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![row])
}
