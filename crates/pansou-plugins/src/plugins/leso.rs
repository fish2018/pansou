use crate::common::html::{HtmlSource, Listing, Options, Row, Search};
use crate::common::{
    PluginError,
    html::{clean, date_from_fields},
};
use crate::common::{ZERO_TIME, query_password};
use dom_query::Selection;
use pansou_core::{Link, Record, link_type};
use regex::Regex;
use std::{collections::HashSet, sync::LazyLock};
use url::Url;

const RULE: &str = r##"schema_version = 1
id = "leso"
target = "https://www.leso.cc/"
method = "POST"
encoding = "UTF-8"
selector = "dom_query@0.30.1"
path = "/search.php?searchsubmit=yes"
form = "mod=forum&searchsubmit=yes&srchtxt={keyword}"
max_pages = 1
max_attempts = 1
timeout_seconds = 20
max_response_bytes = 6291456
max_detail_bytes = 8388608
max_details = 30
detail_concurrency = 6
empty = "empty_container"
parse_error = "keep_verified_details"
user_agent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36"
container = ".slst, #threadlist"
items = ".slst li.pbw"
anchor = "h3 a"
content = ["td[id^='postmessage_'], td.t_f", "body"]
output = "leso"
"##;

pub(super) const SOURCE: HtmlSource = HtmlSource {
    rule: RULE,
    encoding: encoding_rs::UTF_8,
    output: "leso",
    search: Search::Form,
    listing: Listing::Rows(|_, item, node, href| {
        let Some(id) = thread_id(href) else {
            return Ok(Row::Skip);
        };
        item.row.message_id.clone_from(&id);
        item.row.unique_id = id;
        Ok(Row::Keep(date(&clean(&node.text()))))
    }),
    detail: |plugin, _, content, item, budget| {
        let content = content.first();
        let mut row = item.row;
        row.images = plugin.images(&content.select_single("img"));
        detail(&content, row, budget)
    },
    options: Options {
        limits: (6 << 20, 8 << 20),
        independent_details: true,
        unique_ids: true,
        https_images: true,
        ..Options::DEFAULT
    },
    fixture: include_str!("../../../../tests/fixtures/leso_go.json"),
};

fn thread_id(href: &str) -> Option<String> {
    static ID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:tid=|thread-)([0-9]+)").unwrap_or_else(|e| panic!("{e}")));
    Some(format!("leso-{}", &ID.captures(href)?[1]))
}

fn date(text: &str) -> Option<String> {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(20[0-9]{2})[-/]([0-9]{1,2})[-/]([0-9]{1,2})(?: ([0-9]{1,2}):([0-9]{2}))?")
            .unwrap_or_else(|e| panic!("{e}"))
    });
    date_from_fields(DATE.captures(text)?)
}

fn password(text: &str) -> String {
    static CODE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:提取码|密码|访问码|提取密码|pwd|passcode|code)\s*[:：=]?\s*([0-9a-z]{3,12})",
        )
        .unwrap_or_else(|e| panic!("{e}"))
    });
    if let Some(code) = CODE.captures(text) {
        return code[1].into();
    }
    Url::parse(text.trim())
        .map(|url| query_password(&url, &["pwd", "passcode", "code"]))
        .unwrap_or_default()
}

fn detail(
    content: &Selection<'_>,
    mut row: Record,
    budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i)https?://(?:(?:pan\.baidu\.com/s|pan\.quark\.cn/[sg]|"#,
            r#"(?:www\.)?(?:aliyundrive|alipan)\.com/s|pan\.xunlei\.com/s|drive\.uc\.cn/s|"#,
            r#"(?:www\.)?123(?:pan|684|865|685|592|912)\.com/s)/[0-9a-z_-]+(?:\?[^\s<>"]*)?|"#,
            r#"cloud\.189\.cn/(?:t|web/share)[^\s<>"]*|(?:www\.)?115\.com/[a-z0-9/?=&._-]+)"#,
            r#"|(?:magnet:\?|ed2k://)[^\s<>"']+"#
        ))
        .unwrap_or_else(|e| panic!("{e}"))
    });
    row.content = clean(&content.text());
    // Discuz stores some shares only in href attributes and others in visible text.
    let raw = format!("{}\n{}", content.inner_html(), row.content);
    let text = html_escape::decode_html_entities(&raw);
    let mut seen = HashSet::new();
    let mut bytes = row.payload_bytes();
    for found in LINK.find_iter(&text) {
        let raw = found
            .as_str()
            .trim_end_matches(|c| ".,;，。；)）]】".contains(c));
        if !seen.insert(raw) {
            continue;
        }
        let kind = if raw.starts_with(['e', 'E']) {
            let Some(link) = pansou_core::parse_link(raw, "") else {
                continue;
            };
            link.kind
        } else {
            let Ok(parsed) = Url::parse(raw) else {
                continue;
            };
            link_type(&parsed).into()
        };
        let start = text.ceil_char_boundary(found.start().saturating_sub(100));
        let end = text.floor_char_boundary((found.end() + 100).min(text.len()));
        bytes += raw.len() + row.title.len() + Link::PAYLOAD_SIZE;
        if row.links.len() >= 256 || bytes > 4 << 20 {
            return Err(PluginError::Budget);
        }
        row.links.push(Link {
            media_tags: Default::default(),
            kind,
            url: raw.into(),
            password: password(&text[start..end]),
            work_title: row.title.clone(),
            datetime: ZERO_TIME.into(),
        });
    }
    if row.links.is_empty() {
        return Err(PluginError::Invalid);
    }
    if let Some(budget) = budget {
        let mut evidence = crate::common::media_tags::LinkEvidence::default();
        let post = content.is("td.t_f, td[id^='postmessage_']");
        if post {
            for anchor in content.select("a[href]").iter().take(512) {
                if anchor.ancestors(None).is("blockquote, .quote, .sign") {
                    continue;
                }
                let url = anchor.attr_or("href", "");
                if seen.contains(url.as_ref()) {
                    evidence.observe(&url, "", budget.read(&anchor.text(), 512));
                }
            }
        }
        let fallback =
            (post && row.links.len() == 1 && !pansou_core::restricted_media_scope(&row.content))
                .then(|| budget.read(&row.title, 512))
                .flatten();
        evidence.apply_by_url(&mut row.links, fallback);
    }
    if row.content.len() > 600 {
        row.content.truncate(row.content.floor_char_boundary(600));
        row.content.push_str("...");
    }
    Ok(vec![row])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AsyncPlugin, HtmlPlugin};
    use axum::{
        Router,
        http::{HeaderMap, Uri},
        response::Redirect,
        routing::{get, post},
    };
    use dom_query::Document;
    use serde_json::Value;
    use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn discuz_redirect_and_first_post_match_go() -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value = serde_json::from_str(SOURCE.fixture)?;
        let listing = fixture["html"]
            .as_str()
            .ok_or(PluginError::Invalid)?
            .to_owned();
        let post_body = fixture["detail"]
            .as_str()
            .ok_or(PluginError::Invalid)?
            .to_owned();
        let app = Router::new()
            .route(
                "/search.php",
                post(|uri: Uri, headers: HeaderMap, body: String| async move {
                    assert_eq!(uri.query(), Some("searchsubmit=yes"));
                    assert_eq!(headers["content-type"], "application/x-www-form-urlencoded");
                    assert_eq!(
                        body,
                        "mod=forum&searchsubmit=yes&srchtxt=%E4%BB%99%E9%80%86"
                    );
                    Redirect::to("/search.php?searchid=5")
                })
                .get(move |uri: Uri| async move {
                    assert_eq!(uri.query(), Some("searchid=5"));
                    listing
                }),
            )
            .route(
                "/forum.php",
                get(move |uri: Uri| async move {
                    assert_eq!(uri.query(), Some("mod=viewthread&tid=42"));
                    post_body
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let rule = RULE.replace(
            "https://www.leso.cc/",
            &format!("http://{}/", listener.local_addr()?),
        );
        let plugin = HtmlPlugin::compile("leso", Some(&rule))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context("leso")?;
        plugin.search(&ctx, "仙逆").await?;
        let mut results = messages.try_recv()?.1;
        assert!(messages.try_recv().is_err());
        results[0].datetime = OffsetDateTime::parse(&results[0].datetime, &Rfc3339)?
            .replace_offset(UtcOffset::UTC)
            .format(&Rfc3339)?;
        crate::common::compare_fixture(results, fixture["results"].clone())?;
        assert_eq!(ctx.http.limits().available_attempts(), 1);
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        let doc = Document::from("<p>帖子不存在</p>");
        assert!(matches!(
            detail(&doc.select("body"), Record::default(), None),
            Err(PluginError::Invalid)
        ));
        server.abort();
        Ok(())
    }
}
