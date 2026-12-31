use crate::common::ZERO_TIME;
use crate::common::html::{HtmlSource, Listing, Options, Row, Search};
use crate::common::{
    PluginError,
    html::{clean, local_date},
};
use dom_query::{Document, Selection};
use pansou_core::{Link, Record, link_type};
use regex::Regex;
use std::{collections::HashSet, sync::LazyLock};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

const RULE: &str = r##"schema_version = 1
id = "dyyjpro"
target = "https://dyyjpro.com/"
method = "GET"
encoding = "UTF-8"
selector = "dom_query@0.30.1"
path = "/"
max_pages = 1
max_attempts = 3
timeout_seconds = 15
max_response_bytes = 4194304
max_detail_bytes = 2097152
max_details = 50
detail_concurrency = 8
empty = "empty_container"
parse_error = "keep_verified_details"
user_agent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36"
container = "article.post-item.item-grid, .no-results, .search-no-results"
items = "article.post-item.item-grid"
anchor = "h2.entry-title a"
content = ["article.post-content", "body"]
output = "dyyjpro"
"##;

pub(super) const SOURCE: HtmlSource = HtmlSource {
    rule: RULE,
    encoding: encoding_rs::UTF_8,
    output: "dyyjpro",
    search: Search::Get(|url, keyword, _| {
        url.query_pairs_mut()
            .append_pair("cat", "")
            .append_pair("s", keyword);
        Ok(())
    }),
    listing: Listing::Rows(|_, item, node, _| {
        let Some(id) = post_id(&item.url) else {
            return Ok(Row::Skip);
        };
        item.row.unique_id = format!("dyyjpro-{id}");
        Ok(Row::Keep(listing(&mut item.row, node)))
    }),
    detail: |plugin, doc, content, item, budget| {
        detail(&plugin.base, doc, &content.first(), item.row, budget)
    },
    options: Options {
        priority: 2,
        detail_seconds: Some(10),
        independent_details: true,
        replay_local_dates: false,
        prepare_replay: |fixture, base| {
            fixture.listing = fixture
                .listing
                .replace("https://dyyjpro.com/", base.as_str());
            Ok(())
        },
        ..Options::DEFAULT
    },
    fixture: include_str!("../../../../tests/fixtures/dyyjpro_go.json"),
};

fn post_id(url: &Url) -> Option<&str> {
    let file = url.path_segments()?.next_back()?;
    let id = file
        .strip_suffix(".html")
        .or_else(|| file.strip_suffix(".htm"))?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

fn listing(row: &mut Record, node: &Selection<'_>) -> Option<String> {
    let category = clean(&node.select_single("span.meta-cat-dot a").text());
    if !category.is_empty() {
        row.tags.push(category);
    }
    let raw = node.select_single("time.pub-date").attr_or("datetime", "");
    OffsetDateTime::parse(raw.trim(), &Rfc3339)
        .ok()
        .and_then(|date| date.format(&Rfc3339).ok())
        .or_else(|| local_date(&raw))
}

static SHARE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"https?://(?:pan\.quark\.cn/[sg]/[a-zA-Z0-9]+(?:\?pwd=[a-zA-Z0-9]+)?",
        r"|pan\.baidu\.com/s/[a-zA-Z0-9_-]+(?:\?pwd=[a-zA-Z0-9]+)?",
        r"|pan\.xunlei\.com/s/[a-zA-Z0-9_-]+|drive\.uc\.cn/s/[a-zA-Z0-9]+",
        r"|(?:www\.)?(?:alipan|aliyundrive|123pan|123684|123865|123685|123592|123912)\.com/s/[a-zA-Z0-9]+)",
        r"|magnet:\?xt=urn:btih:[a-zA-Z0-9]+"
    )).unwrap_or_else(|e|panic!("{e}"))
});
static CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:提取码|密码|pwd|code)\s*[:：=]?\s*([a-z0-9]+)")
        .unwrap_or_else(|e| panic!("{e}"))
});

fn detail(
    base: &Url,
    doc: &Document,
    content: &Selection<'_>,
    mut row: Record,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    let mut seen = HashSet::new();
    let mut evidence = crate::common::media_tags::LinkEvidence::default();
    let mut add = |raw: &str, context: &str, local: Option<&str>| -> Result<(), PluginError> {
        if seen.contains(raw) && (budget.is_none() || local.is_none()) {
            return Ok(());
        }
        let url = Url::parse(raw)?;
        let kind = link_type(&url);
        let password = if kind == "magnet" {
            String::new()
        } else if let Some((_, code)) = url.query_pairs().find(|(key, _)| key == "pwd") {
            code.into_owned()
        } else {
            CODE.captures(context)
                .map(|m| m[1].to_owned())
                .unwrap_or_default()
        };
        if let (Some(budget), Some(raw_spec)) = (&mut budget, local) {
            evidence.observe(raw, &password, budget.read(raw_spec, 512));
        }
        if !seen.insert(raw.to_owned()) {
            return Ok(());
        }
        if seen.len() > 256 {
            return Err(PluginError::Budget);
        }
        row.links.push(Link {
            kind: kind.into(),
            url: raw.into(),
            password,
            datetime: ZERO_TIME.into(),
            ..Default::default()
        });
        Ok(())
    };
    for anchor in content.select("a[href]").iter() {
        let href = anchor.attr_or("href", "");
        if let Some(link) = SHARE.find(&href) {
            let parent = anchor.parent();
            let text = if parent.select("a[href]").length() == 1 {
                parent.text()
            } else {
                anchor.text()
            };
            add(link.as_str(), &text, Some(&text))?;
        }
    }
    let text = content.text();
    let mut matches = SHARE.find_iter(&text).peekable();
    while let Some(link) = matches.next() {
        let end = matches
            .peek()
            .map_or(text.len(), |next| next.start())
            .min(link.end() + 80);
        add(
            link.as_str(),
            &text[link.end()..text.floor_char_boundary(end)],
            None,
        )?;
    }
    if row.links.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(budget) = budget {
        let fallback = (row.links.len() == 1)
            .then(|| budget.read(&row.title, 512))
            .flatten();
        evidence.apply(&mut row.links, fallback);
    }
    row.content = clean(&text);
    if row.content.len() > 300 {
        row.content.truncate(row.content.floor_char_boundary(300));
        row.content.push_str("...");
    }
    for image in [
        doc.select_single("div.archive-hero-bg")
            .attr_or("data-bg", ""),
        content.select_single("img").attr_or("src", ""),
    ] {
        let path = image.trim();
        if path.is_empty() {
            continue;
        }
        let url = if path.starts_with("//") {
            Url::parse(&format!("https:{path}"))
        } else {
            base.join(path)
        };
        if let Ok(url) = url
            && matches!(url.scheme(), "https" | "http")
            && !row.images.iter().any(|other| other == url.as_str())
        {
            row.images.push(url.to_string());
        }
    }
    Ok(vec![row])
}
