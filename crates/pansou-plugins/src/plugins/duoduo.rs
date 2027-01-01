use crate::common::html::{HtmlSource, Listing, Options, Row, Search, escaped};
use crate::common::mirror_catalog::{Downloads, image, serial_info};
use crate::common::{PluginError, ZERO_TIME};
use dom_query::{Document, Selection};
use pansou_core::Record;
use url::Url;

static MIRRORS: crate::common::mirrors::Mirrors<'static> = crate::common::mirrors::Mirrors::new(&[
    "https://tv.214521.xyz/",
    "https://yydsys.de5.net/",
    "https://pan.yydsys.de/",
    "https://tv.yydsys.top/",
    "https://tv.yydsys.cc/",
]);

const RULE: &str = r##"schema_version = 1
id = "duoduo"
target = "https://tv.214521.xyz/"
method = "GET"
encoding = "UTF-8"
selector = "dom_query@0.30.1"
path = "/index.php/vod/search/wd/"
max_pages = 1
max_attempts = 3
timeout_seconds = 8
max_response_bytes = 4194304
max_detail_bytes = 4194304
max_details = 50
detail_concurrency = 8
empty = "empty_container"
parse_error = "keep_verified_details"
user_agent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36"
container = ".module-search-item, .module-search, .module-search-list, .module-empty, .module-null, .search-empty"
items = ".module-search-item"
anchor = ".video-info-header h3 a"
content = ["#download-list"]
output = "duoduo"
"##;

pub(super) const SOURCE: HtmlSource = HtmlSource {
    rule: RULE,
    encoding: encoding_rs::UTF_8,
    output: "duoduo",
    search: Search::Get(|url, keyword, _| {
        let query = escaped(keyword, encoding_rs::UTF_8, true)?;
        url.set_path(&format!("{}{query}.html", url.path()));
        Ok(())
    }),
    listing: Listing::Rows(|plugin, item, node, _| {
        let Some(url) = detail_url(&plugin.base, &item.url, &mut item.row)? else {
            return Ok(Row::Skip);
        };
        item.url = url;
        listing(&mut item.row, node);
        Ok(Row::Keep(Some(ZERO_TIME.to_owned())))
    }),
    detail: |_, doc, content, item, budget| detail(doc, content, item.row, budget),
    options: Options {
        priority: 2,
        mirrors: Some(&MIRRORS),
        title: |anchor| anchor.text().trim().to_owned(),
        detail_seconds: Some(6),
        list_cache_control: Some("max-age=0"),
        independent_details: true,
        prepare_replay: |fixture, _| {
            crate::common::mirror_catalog::replay_passwords(&mut fixture.results)
        },
        replay_local_dates: false,
        ..Options::DEFAULT
    },
    fixture: include_str!("../../../../tests/fixtures/duoduo_go.json"),
};

fn detail_id(url: &Url) -> Option<&str> {
    let (_, file) = url.path().rsplit_once("/vod/detail/id/")?;
    let id = file.strip_suffix(".html")?;
    (!id.is_empty() && id.bytes().all(|v| v.is_ascii_digit())).then_some(id)
}

fn detail_url(base: &Url, url: &Url, row: &mut Record) -> Result<Option<Url>, PluginError> {
    let Some(id) = detail_id(url) else {
        return Ok(None);
    };
    row.unique_id = format!("duoduo-{id}");
    Ok(Some(
        base.join(&format!("/index.php/vod/detail/id/{id}.html"))?,
    ))
}

fn listing(row: &mut Record, node: &Selection<'_>) {
    (row.content, row.tags) = serial_info(node);
    row.images = image(node.select_single(".module-item-pic > img"));
}

fn detail(
    doc: &Document,
    content: &Selection<'_>,
    row: Record,
    budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    // Both sites use the same clipboard and href format, including fragment filtering.
    let row = Downloads::ClipboardAndLinks.parse(doc, content, row, "", budget)?;
    Ok(if row.links.is_empty() {
        Vec::new()
    } else {
        vec![row]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detail_scope_and_untrusted_links() -> Result<(), PluginError> {
        for raw in [
            "https://share.weiyun.com.evil.example/a",
            "https://example.org/?url=https://pan.quark.cn/s/abc",
            "javascript:alert(1)",
            "https://www.jianguoyun.com/p/",
        ] {
            let html = format!(
                r#"<div id="download-list"><div class="module-row-one"><a href="{raw}">test</a></div></div>"#
            );
            let doc = Document::from(html.as_str());
            assert!(
                detail(&doc, &doc.select("#download-list"), Record::default(), None)?.is_empty()
            );
        }
        Ok(())
    }

    #[test]
    fn duoduo_rejects_listings_with_foreign_detail_origins() -> Result<(), PluginError> {
        let plugin = crate::HtmlPlugin::builtin("duoduo")?;
        let page = Document::from(
            r#"<div class="module-search-item"><div class="video-info-header"><h3><a href="https://elsewhere.invalid/vod/detail/id/123.html">仙逆</a></h3></div></div>"#,
        );
        assert!(plugin.list(&page, "仙逆").is_err());
        Ok(())
    }
}
