use crate::common::{
    PluginError,
    html::{HtmlSource, Listing, Options, Row, Search, add_detail_link},
};
use dom_query::{Document, Selection};
use pansou_core::Record;
use regex::Regex;
use std::sync::LazyLock;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const RULE: &str = r##"schema_version = 1
id = "kkv"
target = "http://kkv.q-23.cn/"
method = "GET"
encoding = "UTF-8"
selector = "dom_query@0.30.1"
path = "/"
max_pages = 1
max_attempts = 3
timeout_seconds = 30
max_response_bytes = 4194304
max_detail_bytes = 6291456
max_details = 10
detail_concurrency = 3
empty = "empty_container"
parse_error = "fail_batch"
user_agent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36"
container = "article.post, .no-results"
items = "article.post"
anchor = ".entry-header h2.entry-title a"
content = [".entry-content"]
output = "kkv"
"##;

pub(super) const SOURCE: HtmlSource = HtmlSource {
    rule: RULE,
    encoding: encoding_rs::UTF_8,
    output: "kkv",
    search: Search::Param("s"),
    listing: Listing::Rows(|_, item, _, href| {
        let Some(id) = id(href) else {
            return Ok(Row::Skip);
        };
        item.row.unique_id = id;
        Ok(Row::Keep(Some(String::new())))
    }),
    detail: |_, doc, content, item, budget| detail(doc, content, item.row, budget),
    options: Options {
        title: |anchor| anchor.text().trim().to_owned(),
        filter_by_title: true,
        replay_local_dates: false,
        prepare_replay: |fixture, base| {
            fixture.listing = fixture
                .listing
                .replace("http://kkv.q-23.cn/", base.as_str());
            Ok(())
        },
        ..Options::DEFAULT
    },
    fixture: include_str!("../../../../tests/fixtures/kkv_go.json"),
};

fn id(href: &str) -> Option<String> {
    let (_, query) = href.split_once("?p=")?;
    let len = query.bytes().take_while(u8::is_ascii_digit).count();
    (len > 0).then(|| format!("kkv-{}", &query[..len]))
}

fn paragraph_password(text: &str) -> &str {
    static PATTERNS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
        ["提取码", "密码", "pwd"].map(|label| {
            Regex::new(&format!(r"{label}[：:]\s*([a-zA-Z0-9]{{4}})"))
                .unwrap_or_else(|e| panic!("{e}"))
        })
    });
    PATTERNS
        .iter()
        .find_map(|pattern| pattern.captures(text)?.get(1).map(|m| m.as_str()))
        .unwrap_or_default()
}

fn detail(
    doc: &Document,
    content: &Selection<'_>,
    mut row: Record,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    const ALIASES: &[&str] = &[
        "115cdn.com",
        "anxia.com",
        "123684.com",
        "123685.com",
        "123912.com",
        "123pan.cn",
        "123592.com",
    ];
    let title = doc.select_single(".entry-header h1.entry-title").text();
    if !title.trim().is_empty() {
        row.title = title.trim().to_owned();
    }
    let updated = doc.select_single("time.updated").attr_or("datetime", "");
    row.datetime = OffsetDateTime::parse(&updated, &Rfc3339)
        .unwrap_or_else(|_| OffsetDateTime::now_utc())
        .format(&Rfc3339)
        .unwrap_or_default();
    let paragraphs = content.select("p");
    row.content = paragraphs.first().text().trim().to_owned();
    if row.content.len() > 200 {
        row.content.truncate(row.content.floor_char_boundary(200));
        row.content.push_str("...");
    }

    let mut evidence = crate::common::media_tags::LinkEvidence::default();
    for paragraph in paragraphs.iter() {
        let text = paragraph.text();
        let fallback = paragraph_password(&text);
        let anchors = paragraph.select("a[href]");
        let scoped = anchors.length() == 1;
        let local = budget
            .as_deref_mut()
            .and_then(|budget| scoped.then(|| budget.read(&text, 512)).flatten());
        for anchor in anchors.iter() {
            let before = row.links.len();
            add_detail_link(
                &mut row.links,
                anchor.attr_or("href", "").trim(),
                ALIASES,
                |url| {
                    url.query_pairs()
                        .find(|(k, _)| k == "pwd")
                        .filter(|(_, v)| v.len() == 4)
                        .map_or_else(|| fallback.to_owned(), |(_, v)| v.into_owned())
                },
            )?;
            if let (Some(_), Some(link)) = (budget.as_ref(), row.links.get(before)) {
                evidence.observe(&link.url, &link.password, if scoped { local } else { None });
            }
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

#[test]
fn kkv_filters_before_limit_and_scopes_passwords() -> Result<(), PluginError> {
    let plugin = crate::HtmlPlugin::builtin("kkv")?;
    let list=(0..15).map(|i|format!("<article class=post><header class=entry-header><h2 class=entry-title><a href='/?p={i}'>Cat {i}</a></h2></header></article>")).collect::<String>();
    let doc = Document::from(list.as_str());
    assert!(plugin.list(&doc, "unrelated")?.is_empty());
    assert_eq!(plugin.list(&doc, "cat")?.len(), 10);
    let mut items = plugin.list(&doc, "cat 14")?;
    assert_eq!(items.len(), 1);
    let doc = Document::from(
        "<div class=entry-content><p>密码:1234 提取码：abcd <a href='https://pan.baidu.com/s/1'>1</a></p><p><a href='https://pan.baidu.com/s/2'>2</a><a href='https://other.invalid/pan.baidu.com'>3</a></p></div>",
    );
    let rows = plugin.detail(&doc, items.remove(0))?;
    assert_eq!(rows[0].unique_id, "kkv-14");
    assert_eq!(rows[0].links.len(), 2);
    assert_eq!(rows[0].links[0].password, "abcd");
    assert_eq!(rows[0].links[1].password, "");
    assert!(
        plugin
            .list(&Document::from("<div class=no-results></div>"), "cat")?
            .is_empty()
    );
    assert!(
        plugin
            .list(&Document::from("<div>failed</div>"), "cat")
            .is_err()
    );
    Ok(())
}
