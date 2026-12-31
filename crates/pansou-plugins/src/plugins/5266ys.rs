use crate::common::html::{HtmlPlugin, HtmlSource, Listing, Options, Row, Search, local_date};

const RULE: &str = r##"schema_version = 1
id = "5266ys"
target = "https://www.5266ys.net/"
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
container = ".listBox"
items = ".listBox li"
anchor = "h3 a"
content = [".contentinfo", ".mainleft", "body"]
output = "magnet"
form = "show=title%2Csmalltext&tempid=1&tbname=article&keyboard={keyword}&submit="
fallback_content = "来源：66影视"
"##;

pub(super) const SOURCE: HtmlSource = HtmlSource {
    rule: RULE,
    encoding: encoding_rs::GB18030,
    output: "magnet",
    search: Search::Form,
    listing: Listing::Rows(|_, _, node, _| Ok(Row::Keep(local_date(&node.text())))),
    detail: HtmlPlugin::magnet_detail,
    options: Options::MAGNET,
    fixture: include_str!("../../../../tests/fixtures/5266ys_go.json"),
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{PluginError, html::escaped};
    use dom_query::Document;
    use encoding_rs::GBK;

    #[test]
    fn empty_container_differs_from_invalid_html_or_encoding() -> Result<(), PluginError> {
        let plugin = HtmlPlugin::builtin("5266ys")?;
        assert!(
            plugin
                .list(&Document::from("<ul class=listBox></ul>"), "")?
                .is_empty()
        );
        for html in [
            "<p>error</p>",
            "<ul class=listBox><li>broken</li></ul>",
            "<ul class=listBox><li><a href='https://other.invalid/1.htm'>other</a></li></ul>",
        ] {
            assert!(matches!(
                plugin.list(&Document::from(html), ""),
                Err(PluginError::Invalid)
            ));
        }
        assert!(matches!(
            plugin.document(&[0x81]),
            Err(PluginError::Invalid)
        ));
        assert!(matches!(
            plugin.document(&vec![b'<'; 32_769]),
            Err(PluginError::Budget)
        ));
        assert!(matches!(
            escaped("🐾", GBK, false),
            Err(PluginError::Invalid)
        ));
        Ok(())
    }
}
