use crate::common::{
    AsyncPlugin, PluginError, SearchContext,
    html::clean,
    paged_vod::{Catalog, Entry, Site, internal},
    session::add_link,
};
use async_trait::async_trait;
use dom_query::{Document, Selection};
use pansou_core::{MediaTagBudget, Record, parse_link};
use regex::Regex;
use std::sync::LazyLock;
use url::Url;

static BOOK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/book/([0-9]+)\.html$").unwrap_or_else(|e| panic!("{e}")));

fn entry(card: &Selection<'_>, base: &Url) -> Option<Entry> {
    let anchor = card.select_single(".item-title a");
    let url = internal(base, &anchor.attr("href")?, &BOOK)?;
    let title = clean(&anchor.text());
    if title.is_empty() {
        return None;
    }
    let id = BOOK.captures(url.path())?[1].to_owned();
    let image = card.select_single(".item-image img");
    let images = image
        .attr("data-src")
        .or_else(|| image.attr("src"))
        .and_then(|raw| base.join(&raw).ok())
        .filter(|url| {
            matches!(url.scheme(), "https" | "http")
                && url.username().is_empty()
                && url.password().is_none()
        })
        .map(String::from)
        .into_iter()
        .collect();
    let row = Record {
        unique_id: format!("xuexizhinan-{id}"),
        message_id: id,
        title,
        images,
        content: clean(&card.select_single(".item-body .text-muted").text()),
        ..Default::default()
    };
    Some(Entry { url, row })
}

fn detail(
    doc: &Document,
    entry: Entry,
    _: Option<&mut MediaTagBudget>,
) -> Result<Record, PluginError> {
    let main = doc.select_single(".site-content");
    if main.is_empty() {
        return Err(PluginError::Invalid);
    }
    let mut row = entry.row;
    for anchor in main.select(".site-go a[href]").iter() {
        let href = anchor.attr_or("href", "");
        if let Some(link) = parse_link(&href, &anchor.text()) {
            add_link(&mut row.links, link);
        }
    }
    Ok(row)
}

pub(super) struct Guide(Catalog);
impl Guide {
    pub fn new(bytes: usize) -> Self {
        static SITE: Site = Site {
            base: "https://4kzn.com/",
            mirrors: None,
            first_page: |kw| format!("/?post_type=book&s={kw}"),
            marker: ".posts-row, .no-results, .search-no-results",
            items: "article.book-item",
            entry,
            detail,
            max_pages: 1,
            max_entries: 16,
            max_bytes: 2 << 20,
            retry_ms: &[],
            concurrency: 2,
            allow_private_details: false,
            follow_referer: true,
        };
        Self(Catalog::new(&SITE, bytes))
    }
}
#[async_trait]
impl AsyncPlugin for Guide {
    fn name(&self) -> &str {
        "xuexizhinan"
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        self.0.search(ctx, keyword).await
    }
}

#[cfg(test)]
#[test]
fn guide_uses_book_links_and_ignores_recommendations() -> Result<(), PluginError> {
    let base = Url::parse("https://4kzn.com/")?;
    let listing = Document::from(
        r#"<article class="book-item"><h3 class="item-title"><a href="/book/123.html">电影</a></h3></article>"#,
    );
    let item = entry(&listing.select_single("article"), &base).ok_or(PluginError::Invalid)?;
    let doc = Document::from(
        r#"<div class="site-content"><div class="site-go"><a href="https://pan.quark.cn/s/demo">夸克</a></div></div><div class="site-go"><a href="https://pan.baidu.com/s/other">相关推荐</a></div>"#,
    );
    let row = detail(&doc, item, None)?;
    assert_eq!(row.unique_id, "xuexizhinan-123");
    assert_eq!(row.links.len(), 1);
    assert_eq!(row.links[0].kind, "quark");
    Ok(())
}
