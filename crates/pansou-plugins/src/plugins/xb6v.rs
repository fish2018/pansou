use crate::common::html::{HtmlSource, Listing, Options, Row, Search, numeric_html_id};
use time::{Date, format_description::well_known::Rfc3339, macros::format_description};

const RULE: &str = r##"schema_version = 1
id = "xb6v"
target = "https://www.66ss.org/"
method = "POST"
encoding = "UTF-8"
selector = "dom_query@0.30.1"
path = "/e/search/so.php"
form = "show=title&tempid=1&tbname=article&mid=1&dopost=search&submit=&keyboard={keyword}"
max_pages = 1
max_attempts = 1
timeout_seconds = 12
max_response_bytes = 1048576
max_detail_bytes = 2097152
max_details = 30
max_magnets_per_detail = 1024
detail_concurrency = 4
empty = "empty_container"
parse_error = "keep_verified_details"
user_agent = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36"
container = "ul#post_container"
items = "ul#post_container li.post"
anchor = "h2 a[rel=bookmark]"
content = ["#post_content"]
output = "magnet"
fallback_content = "来源：6v电影"
"##;

pub(super) const SOURCE: HtmlSource = HtmlSource {
    rule: RULE,
    encoding: encoding_rs::UTF_8,
    output: "magnet",
    search: Search::Form,
    listing: Listing::Rows(|_, item, node, _| {
        if numeric_html_id(&item.url).is_none() {
            return Ok(Row::Skip);
        }
        let date = node.select_single(".info_date").text();
        let date = Date::parse(date.trim(), format_description!("[year]-[month]-[day]"))
            .ok()
            .and_then(|day| day.midnight().assume_utc().format(&Rfc3339).ok());
        Ok(Row::Keep(date))
    }),
    detail: |plugin, _, content, item, budget| plugin.scoped_magnet_detail(content, item, budget),
    options: Options {
        bounded_magnets: true,
        independent_details: true,
        replay_keyword: "星球",
        replay_local_dates: false,
        ..Options::DEFAULT
    },
    fixture: include_str!("../../../../tests/fixtures/xb6v.json"),
};
