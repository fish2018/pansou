use crate::common::{
    PluginError,
    html::{
        HtmlPlugin, HtmlSource, Item, Listing, Options, Search, clean, local_date, numeric_html_id,
    },
};
use dom_query::{Document, Matcher};
use pansou_core::Record;
use std::collections::HashSet;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

const RULE: &str = r##"schema_version = 1
id = "dygang"
target = "https://www.dygang.tv/"
method = "POST"
encoding = "GB18030"
selector = "dom_query@0.30.1"
path = "/e/search/index.php"
max_pages = 1
max_attempts = 1
timeout_seconds = 20
max_response_bytes = 4194304
max_detail_bytes = 6291456
max_details = 50
max_magnets_per_detail = 1024
detail_concurrency = 8
empty = "empty_container"
parse_error = "fail_batch"
user_agent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36"
container = "table"
items = "a.classlinkclass"
anchor = "a[href]"
content = ["#dede_content", "body"]
output = "magnet"
form = "tempid=1&tbname=article&keyboard={keyword}&show=title%2Csmalltext&Submit="
fallback_content = "来源：电影港"
"##;

pub(super) const SOURCE: HtmlSource = HtmlSource {
    rule: RULE,
    encoding: encoding_rs::GB18030,
    output: "magnet",
    search: Search::Form,
    listing: Listing::Custom(list),
    detail: HtmlPlugin::magnet_detail,
    options: Options::MAGNET,
    fixture: include_str!("../../../../tests/fixtures/dygang_go.json"),
};

fn list(
    doc: &Document,
    base: &Url,
    container: &Matcher,
    selectors: [&Matcher; 2],
    max_details: usize,
) -> Result<Vec<Item>, PluginError> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for selector in selectors {
        let anchors = doc.select_matcher(selector);
        for anchor in anchors.iter() {
            let href = anchor.attr_or("href", "");
            let Ok(url) = base.join(href.trim()) else {
                continue;
            };
            if url.origin() != base.origin()
                || numeric_html_id(&url).is_none()
                || seen.contains(&url)
            {
                continue;
            }
            let title = clean(&anchor.text());
            if title.is_empty() {
                continue;
            }
            seen.insert(url.clone());
            let datetime = local_date(&anchor.parent().parent().text()).unwrap_or_else(|| {
                OffsetDateTime::now_utc()
                    .format(&Rfc3339)
                    .unwrap_or_default()
            });
            items.push(Item {
                url,
                row: Record {
                    title,
                    datetime,
                    ..Default::default()
                },
            });
            if items.len() == max_details {
                break;
            }
        }
        if !items.is_empty() {
            return Ok(items);
        }
    }
    if doc.select_single_matcher(container).is_empty() {
        return Err(PluginError::Invalid);
    }
    Ok(items)
}

#[test]
fn dygang_fallback_uses_numeric_detail_pages_only() -> Result<(), PluginError> {
    let plugin = HtmlPlugin::builtin("dygang")?;
    let doc = Document::from(
        "<div><a class=classlinkclass href='/index.html'>首页</a><a href='/film/43.htm'>猫狗</a><a href='https://other.invalid/7.html'>other</a></div>",
    );
    let mut items = plugin.list(&doc, "")?;
    assert_eq!(items.len(), 1);
    let details = Document::from("<div id=dede_content></div><a href='magnet:?dn=item'></a>");
    let rows = plugin.detail(&details, items.remove(0))?;
    assert_eq!(rows[0].unique_id, "dygang-43-0");
    assert_eq!(rows[0].content, "来源：电影港");
    assert!(plugin.list(&Document::from("<p>error</p>"), "").is_err());
    Ok(())
}
