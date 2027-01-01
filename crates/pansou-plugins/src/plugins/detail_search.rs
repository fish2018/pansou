use crate::common::{
    AsyncPlugin, PluginError, SearchContext,
    html::{CHROME_124, HtmlRequest, clean, document},
    matches_keywords,
    paged_vod::{Catalog, Entry, Site, internal},
    session::add_link,
};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use dom_query::{Document, Selection};
use futures_util::{StreamExt, stream};
use pansou_core::{MediaTagBudget, Record, parse_link};
use regex::Regex;
use serde::Deserialize;
use std::{collections::HashSet, sync::LazyLock};
use tokio::time::timeout_at;
use url::Url;

#[derive(Clone, Copy)]
pub(super) enum DetailSearch {
    Diduan,
    Xiaozhang,
    Hdmoli,
    Sousou,
    Clmao,
    Zxzj,
}

static MOVIE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/movie/index([0-9]+)\.html$"));
static DOC: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/doc/([A-Za-z0-9_-]+)$"));
static TORRENT: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/information/([A-Za-z0-9_-]+)$"));
static SHOW: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/voddetail/([0-9]+)\.html$"));
static LINE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/vodplay/[0-9]+-[0-9]+-[0-9]+\.html$"));

fn pattern(regex: &str) -> Regex {
    Regex::new(regex).unwrap_or_else(|e| panic!("{e}"))
}

fn entry(anchor: &Selection<'_>, base: &Url, id: &str, path: &Regex) -> Option<Entry> {
    let url = internal(base, &anchor.attr("href")?, path)?;
    let title = clean(&anchor.text());
    if title.is_empty() {
        return None;
    }
    let raw_id = &path.captures(url.path())?[1];
    let row = Record {
        unique_id: format!("{id}-{raw_id}"),
        title,
        ..Default::default()
    };
    Some(Entry { url, row })
}

fn hdmoli(
    doc: &Document,
    item: Entry,
    _: Option<&mut MediaTagBudget>,
) -> Result<Record, PluginError> {
    let mut row = item.row;
    if doc.select_single(".resource-option[data-url]").is_empty() {
        return Err(PluginError::Invalid);
    }
    for node in doc.select(".resource-option[data-url]").iter().take(32) {
        if let Some(link) = parse_link(&node.attr_or("data-url", ""), &node.text()) {
            add_link(&mut row.links, link);
        }
    }
    Ok(row)
}

fn sousou(
    doc: &Document,
    item: Entry,
    _: Option<&mut MediaTagBudget>,
) -> Result<Record, PluginError> {
    let mut row = item.row;
    let main = doc.select_single(".resource-box");
    if main.is_empty() {
        return Err(PluginError::Invalid);
    }
    let title = clean(&main.select_single("h1").text());
    if !title.is_empty() {
        row.title = title;
    }
    row.content = clean(&main.select_single(".resource-files").text());
    for anchor in doc.select("a.jump-link[href]").iter().take(32) {
        if let Some(link) = parse_link(&anchor.attr_or("href", ""), &anchor.text()) {
            add_link(&mut row.links, link);
        }
    }
    Ok(row)
}

fn clmao(
    doc: &Document,
    item: Entry,
    _: Option<&mut MediaTagBudget>,
) -> Result<Record, PluginError> {
    static PAYLOAD: LazyLock<Regex> =
        LazyLock::new(|| pattern(r#"atob\(["']([A-Za-z0-9+/=]+)["']\)"#));
    let script = doc.select("script").text();
    let decoded = PAYLOAD
        .captures(&script)
        .and_then(|caps| STANDARD.decode(&caps[1]).ok());
    let decoded_doc = decoded.as_ref().map(|bytes| {
        Document::from(
            percent_encoding::percent_decode(bytes)
                .decode_utf8_lossy()
                .as_ref(),
        )
    });
    let doc = decoded_doc.as_ref().unwrap_or(doc);
    let mut row = item.row;
    let title = clean(&doc.select_single("h1.Information_title").text());
    if !title.is_empty() {
        row.title = title;
    }
    row.content = clean(&doc.select_single(".Information_l_content").text());
    for anchor in doc.select("a[href^='magnet:']").iter().take(24) {
        if let Some(mut link) = parse_link(&anchor.attr_or("href", ""), "") {
            let url = Url::parse(&link.url)?;
            let hash = url
                .query_pairs()
                .find(|(k, _)| k == "xt")
                .and_then(|(_, v)| v.strip_prefix("urn:btih:").map(str::to_ascii_lowercase));
            if let Some(hash) = hash.filter(|hash| {
                (hash.len() == 40 && hash.bytes().all(|v| v.is_ascii_hexdigit()))
                    || (hash.len() == 32
                        && hash
                            .bytes()
                            .all(|v| v.is_ascii_lowercase() || (b'2'..=b'7').contains(&v)))
            }) {
                link.url = format!("magnet:?xt=urn:btih:{hash}");
                link.work_title = row.title.clone();
                add_link(&mut row.links, link);
            }
        }
    }
    if row.links.is_empty() && doc.select_single("h1.Information_title").is_empty() {
        return Err(PluginError::Invalid);
    }
    Ok(row)
}

fn add_anchors(row: &mut Record, scope: Selection<'_>) {
    for anchor in scope.iter().take(64) {
        let nearby = anchor.parent();
        let label = if nearby.select("a[href]").length() == 1 {
            nearby.text()
        } else {
            anchor.text()
        };
        if let Some(mut link) = parse_link(&anchor.attr_or("href", ""), &label) {
            link.work_title.clone_from(&row.title);
            add_link(&mut row.links, link);
        }
    }
}

fn diduan_entry(card: &Selection<'_>, base: &Url) -> Option<Entry> {
    static PATH: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/movie/([A-Za-z0-9_%-]+)/?$"));
    // Cards in the recommendations section have the same classes as real hits.
    let mut parent = card.parent();
    for _ in 0..5 {
        if parent.is_empty() || parent.is("html, body") {
            break;
        }
        let heading = parent.select_single("h2");
        if !heading.is_empty() {
            if !heading.text().trim().starts_with("影视") {
                return None;
            }
            let mut item = entry(&card.select_single("h3 a[href]"), base, "diduan", &PATH)?;
            item.row.content = clean(&card.select_single("h3").parent().text());
            if let Some(src) = card.select_single("img").attr("src")
                && let Ok(url) = base.join(&src)
                && matches!(url.scheme(), "http" | "https")
            {
                item.row.images.push(url.into());
            }
            return Some(item);
        }
        parent = parent.parent();
    }
    None
}

fn diduan(
    doc: &Document,
    item: Entry,
    _: Option<&mut MediaTagBudget>,
) -> Result<Record, PluginError> {
    static URL: LazyLock<Regex> =
        LazyLock::new(|| pattern(r#"(?i)atob\(\s*['"]([A-Za-z0-9+/=_-]{1,8192})['"]\s*\)"#));
    let mut row = item.row;
    add_anchors(&mut row, doc.select(".entry a[href], main p a[href]"));
    for caps in URL.captures_iter(&doc.html()).take(64) {
        let value = caps[1].replace('-', "+").replace('_', "/");
        if let Ok(bytes) = STANDARD.decode(value)
            && let Ok(raw) = std::str::from_utf8(&bytes)
            && let Some(mut link) = parse_link(raw, "")
        {
            link.work_title.clone_from(&row.title);
            add_link(&mut row.links, link);
        }
    }
    if row.links.is_empty() && doc.select_single("main h1, article .entry").is_empty() {
        return Err(PluginError::Invalid);
    }
    Ok(row)
}

const DIDUAN_SITE: Site = Site {
    base: "https://ddys.io/",
    mirrors: None,
    first_page: |kw| format!("/search?q={kw}"),
    marker: ".movie-card, .search-empty",
    items: ".movie-card",
    entry: diduan_entry,
    detail: diduan,
    max_pages: 1,
    max_entries: 12,
    max_bytes: 2 << 20,
    retry_ms: &[],
    concurrency: 2,
    allow_private_details: false,
    follow_referer: true,
};
static DIDUAN: LazyLock<Catalog> = LazyLock::new(|| Catalog::new(&DIDUAN_SITE, 0));

#[cfg(test)]
static LIBVIO: LazyLock<Catalog> = LazyLock::new(|| {
    static PATH: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/detail/([0-9]+)\.html$"));
    Catalog::new(
        &Site {
            base: "https://libvio.host/",
            first_page: |kw| format!("/search/-------------.html?wd={kw}&submit="),
            marker: "ul.stui-vodlist, .stui-pannel_empty",
            items: "ul.stui-vodlist li",
            entry: |card, base| {
                let heading = card.select_single(".stui-vodlist__detail h4 a");
                let href = heading
                    .attr("href")
                    .filter(|value| !value.trim().is_empty())
                    .or_else(|| {
                        card.select_single("a.stui-vodlist__thumb[href]")
                            .attr("href")
                    })?;
                let url = internal(base, &href, &PATH)?;
                let mut title = clean(&heading.text());
                if title.is_empty() {
                    title = clean(&heading.attr("title")?);
                }
                if title.is_empty() {
                    return None;
                }
                let row = Record {
                    unique_id: format!("libvio-{}", &PATH.captures(url.path())?[1]),
                    title,
                    ..Default::default()
                };
                Some(Entry { url, row })
            },
            detail: |doc, item, _| {
                if doc
                    .select_single(".netdisk-panel, .stui-content__detail")
                    .is_empty()
                {
                    return Err(PluginError::Invalid);
                }
                let mut row = item.row;
                add_anchors(&mut row, doc.select(".netdisk-panel a.netdisk-item[href]"));
                Ok(row)
            },
            ..DIDUAN_SITE
        },
        0,
    )
});

static XIAOZHANG: LazyLock<Catalog> = LazyLock::new(|| {
    static PATH: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/subject/([0-9]+)\.html$"));
    const BASE: &str = "https://binhd.com/";
    static MIRRORS: crate::common::mirrors::Mirrors<'static> =
        crate::common::mirrors::Mirrors::new(&[BASE, "https://xzys.fun/"]);
    static SITE: Site = Site {
        base: BASE,
        mirrors: Some(&MIRRORS),
        first_page: |kw| format!("/search.html?keyword={kw}"),
        marker: ".list-boxes, .container.tc-main .col-md-9",
        items: ".list-boxes",
        entry: |card, base| {
            let mut item = entry(
                &card.select_single("a.text_title_p[href]"),
                base,
                "xiaozhang",
                &PATH,
            )?;
            item.row.content = clean(&card.select_single("p.text_p").text());
            item.row.datetime =
                crate::common::html::local_date(&card.select_single(".list-actions span").text())
                    .unwrap_or_default();
            Some(item)
        },
        detail: |doc, item, _| {
            if doc
                .select_single("h1.articl_title, .article-infobox")
                .is_empty()
            {
                return Err(PluginError::Invalid);
            }
            let mut row = item.row;
            add_anchors(&mut row, doc.select("p a[href]"));
            Ok(row)
        },
        ..DIDUAN_SITE
    };
    Catalog::new(&SITE, 0)
});

static HDMOLI: LazyLock<Catalog> = LazyLock::new(|| {
    Catalog::new(
        &Site {
            base: "https://www.hdmoli.com/",
            mirrors: None,
            first_page: |kw| format!("/search.php?searchkey={kw}&submit="),
            marker: "#searchList, .myui-panel-box .myui-page",
            items: "#searchList > li",
            entry: |card, base| {
                entry(
                    &card.select_single(".detail h4.title a"),
                    base,
                    "hdmoli",
                    &MOVIE,
                )
            },
            detail: hdmoli,
            max_pages: 1,
            max_entries: 12,
            max_bytes: 2 << 20,
            retry_ms: &[],
            concurrency: 2,
            allow_private_details: false,
            follow_referer: true,
        },
        0,
    )
});
static SOUSOU: LazyLock<Catalog> = LazyLock::new(|| {
    Catalog::new(
        &Site {
            base: "https://www.panso.vip/",
            mirrors: None,
            first_page: |kw| format!("/search?q={kw}"),
            marker: ".search-content",
            items: ".search-item",
            entry: |card, base| {
                entry(
                    &card.select_single("a.search-item-title[href]"),
                    base,
                    "sousou",
                    &DOC,
                )
            },
            detail: sousou,
            max_pages: 1,
            max_entries: 12,
            max_bytes: 2 << 20,
            retry_ms: &[],
            concurrency: 3,
            allow_private_details: false,
            follow_referer: true,
        },
        0,
    )
});
static CLMAO: LazyLock<Catalog> = LazyLock::new(|| {
    Catalog::new(
        &Site {
            base: "https://clm64.top/",
            mirrors: None,
            first_page: |encoded| format!("/search?word={encoded}&sort=time"),
            marker: "#Search_list_wrapper, .Search_tip",
            items: "#Search_list_wrapper li",
            entry: |card, base| {
                entry(
                    &card.select_single("a.SearchListTitle_result_title[href]"),
                    base,
                    "clmao",
                    &TORRENT,
                )
            },
            detail: clmao,
            max_pages: 1,
            max_entries: 16,
            max_bytes: 2 << 20,
            retry_ms: &[],
            concurrency: 2,
            allow_private_details: false,
            follow_referer: true,
        },
        0,
    )
});

fn zxzj_lines(doc: &Document, base: &Url, row: &mut Record) -> Result<Vec<Url>, PluginError> {
    if doc.select_single(".stui-content__detail").is_empty() {
        return Err(PluginError::Invalid);
    }
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    for head in doc.select(".stui-vodlist__head").iter() {
        let label = head.select_single("h3").text();
        if !["网盘", "磁力", "迅雷", "百度", "夸克", "阿里"]
            .iter()
            .any(|key| label.contains(key))
        {
            continue;
        }
        let mut line = head.next_sibling();
        while !line.is_empty() && !line.is(".stui-vodlist__head, .stui-content__playlist") {
            line = line.next_sibling();
        }
        if !line.has_class("stui-content__playlist") {
            continue;
        }
        for anchor in line.select("a[href]").iter().take(8) {
            let href = anchor.attr_or("href", "");
            if let Some(link) = parse_link(&href, &anchor.text()) {
                add_link(&mut row.links, link);
            } else if let Some(url) = internal(base, &href, &LINE)
                && seen.insert(url.clone())
            {
                urls.push(url);
            }
            if urls.len() + row.links.len() >= 8 {
                return Ok(urls);
            }
        }
    }
    Ok(urls)
}

fn zxzj_share(data: &[u8]) -> Result<Option<pansou_core::Link>, PluginError> {
    static PLAYER: LazyLock<Regex> = LazyLock::new(|| pattern(r"var\s+player_aaaa\s*=\s*"));
    #[derive(Deserialize)]
    struct Player {
        url: String,
    }
    let data = std::str::from_utf8(data).map_err(|_| PluginError::Invalid)?;
    let start = PLAYER.find(data).ok_or(PluginError::Invalid)?.end();
    let player = Player::deserialize(&mut serde_json::Deserializer::from_str(&data[start..]))?;
    Ok(parse_link(&player.url, ""))
}

async fn zxzj_detail(
    ctx: &SearchContext,
    base: &Url,
    mut item: Entry,
) -> Result<Record, PluginError> {
    let request = HtmlRequest {
        base,
        user_agent: CHROME_124,
        cache_control: None,
        max_bytes: 2 << 20,
        retry_ms: &[],
        seconds: 10,
    };
    let urls = {
        let body = request.fetch(ctx, &item.url, None).await?;
        let doc = document(&body.bytes, encoding_rs::UTF_8)?;
        zxzj_lines(&doc, base, &mut item.row)?
    };
    let mut failure = None;
    for url in urls {
        match request
            .fetch(ctx, &url, None)
            .await
            .and_then(|body| zxzj_share(&body.bytes))
        {
            Ok(Some(link)) => add_link(&mut item.row.links, link),
            Ok(None) => (),
            Err(error) if error.stops_details(true) => return Err(error),
            Err(error) => failure = Some(error),
        }
    }
    if item.row.links.is_empty()
        && let Some(error) = failure
    {
        return Err(error);
    }
    Ok(item.row)
}

async fn zxzj(ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
    let base = Url::parse("https://www.zxzj.run/")?;
    let mut url = base.join("vodsearch/-------------.html")?;
    url.query_pairs_mut()
        .extend_pairs([("wd", keyword), ("submit", "")]);
    let request = HtmlRequest {
        base: &base,
        user_agent: CHROME_124,
        cache_control: None,
        max_bytes: 2 << 20,
        retry_ms: &[],
        seconds: 8,
    };
    let items = {
        let body = request.fetch(ctx, &url, None).await?;
        let doc = document(&body.bytes, encoding_rs::UTF_8)?;
        if doc
            .select_single("ul.stui-vodlist, .stui-screen")
            .is_empty()
        {
            return Err(PluginError::Invalid);
        }
        let lower = keyword.to_lowercase();
        let mut ids = HashSet::new();
        doc.select("ul.stui-vodlist .stui-vodlist__detail h4.title a")
            .iter()
            .filter_map(|anchor| entry(&anchor, &base, "zxzj", &SHOW))
            .filter(|item| {
                matches_keywords(&item.row, &lower) && ids.insert(item.row.unique_id.clone())
            })
            .take(10)
            .collect::<Vec<_>>()
    };
    let mut jobs = stream::iter(items)
        .map(|item| zxzj_detail(ctx, &base, item))
        .buffer_unordered(3);
    let mut failure = None;
    while let Some(result) = jobs.next().await {
        match result {
            Ok(row) if !row.links.is_empty() => ctx.publish(vec![row]).await?,
            Ok(_) => (),
            Err(error) if error.stops_details(true) => return Err(error),
            Err(error) => failure = Some(error),
        }
    }
    failure.map_or(Ok(()), Err)
}

#[async_trait]
impl AsyncPlugin for DetailSearch {
    fn name(&self) -> &str {
        match self {
            Self::Diduan => "diduan",
            Self::Xiaozhang => "xiaozhang",
            Self::Hdmoli => "hdmoli",
            Self::Sousou => "sousou",
            Self::Clmao => "clmao",
            Self::Zxzj => "zxzj",
        }
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        match self {
            Self::Diduan => DIDUAN.search(ctx, keyword).await,
            Self::Xiaozhang => XIAOZHANG.search(ctx, keyword).await,
            Self::Hdmoli => HDMOLI.search(ctx, keyword).await,
            Self::Sousou => SOUSOU.search(ctx, keyword).await,
            Self::Clmao => {
                CLMAO
                    .search_encoded(ctx, keyword, &STANDARD.encode(keyword))
                    .await
            }
            Self::Zxzj => tokio::select! {
                biased;
                _=ctx.cancel.cancelled()=>Err(PluginError::Cancelled),
                result=timeout_at(ctx.background_deadline,zxzj(ctx,keyword))=>result.map_err(|_|PluginError::Timeout)?,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libvio_uses_heading_title_and_thumbnail_detail_href() -> Result<(), PluginError> {
        let site = LIBVIO.site();
        let base = Url::parse(site.base)?;
        let listing = r#"<ul class="stui-vodlist"><li>
            <a class="stui-vodlist__thumb" href="/detail/42.html">10集全</a>
            <div class="stui-vodlist__detail"><h4><a title="仙逆 4K"></a></h4></div>
        </li></ul>"#;
        let parse =
            |html: &str| (site.entry)(&Document::from(html).select_single(site.items), &base);
        let item = parse(listing).ok_or(PluginError::Invalid)?;
        assert_eq!(item.row.title, "仙逆 4K");
        assert_eq!(item.row.unique_id, "libvio-42");
        assert!(parse(&listing.replace("/detail/", "https://elsewhere.test/detail/")).is_none());
        Ok(())
    }

    #[test]
    fn public_details_reject_foreign_links_and_recommendations() -> Result<(), PluginError> {
        let b64 = STANDARD.encode("https://pan.baidu.com/s/test?pwd=demo");
        let script = format!("<script>const link=atob('{b64}');</script>");
        for (catalog, listing, body, expected) in [
            (
                &*DIDUAN,
                r#"<section><header><h2>影视</h2></header><div class='movie-card'><h3><a href='/movie/demo'>demo</a></h3></div></section>"#,
                script.as_str(),
                "diduan-demo",
            ),
            (
                &*LIBVIO,
                r#"<ul class='stui-vodlist'><li><div class='stui-vodlist__detail'><h4><a href='/detail/42.html'>demo</a></h4></div></li></ul>"#,
                r#"<div class='netdisk-panel'><a class='netdisk-item' href='https://pan.baidu.com/s/demo?pwd=demo'>下载</a></div><a href='https://pan.quark.cn/s/external'>其他</a>"#,
                "libvio-42",
            ),
            (
                &*XIAOZHANG,
                r#"<div class='list-boxes'><a class='text_title_p' href='/subject/24.html'>demo</a></div>"#,
                r#"<h1 class='articl_title'>demo</h1><p><a href='https://pan.baidu.com/s/demo'>百度</a> 提取码：demo</p>"#,
                "xiaozhang-24",
            ),
        ] {
            let site = catalog.site();
            let base = Url::parse(site.base)?;
            let parse =
                |html: &str| (site.entry)(&Document::from(html).select_single(site.items), &base);
            let item = parse(listing).ok_or(PluginError::Invalid)?;
            assert_eq!(item.row.unique_id, expected);
            let row = (site.detail)(&Document::from(body), item, None)?;
            assert_eq!(row.links.len(), 1);
            assert_eq!(row.links[0].password, "demo");
            assert!(parse(&listing.replace("href='/", "href='https://elsewhere.test/")).is_none());
            if expected == "diduan-demo" {
                assert!(parse(&listing.replace("影视", "推荐")).is_none());
            }
            assert!(
                (site.detail)(
                    &Document::from("<h1>verification</h1>"),
                    parse(listing).ok_or(PluginError::Invalid)?,
                    None
                )
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn only_share_playlists_are_followed() -> Result<(), PluginError> {
        let base = Url::parse("https://www.zxzj.run/")?;
        let doc = Document::from(
            r#"<div class="stui-content__detail"></div>
            <div class="stui-vodlist__head"><h3>迅雷</h3></div>
            <div class="stui-vodlist__head"><h3>播放线路</h3></div>
            <ul class="stui-content__playlist"><li><a href="/vodplay/1-1-1.html">播放</a></li></ul>
            <div class="stui-vodlist__head"><h3>百度网盘</h3></div><span></span>
            <ul class="stui-content__playlist"><li><a href="/vodplay/1-2-1.html">合集</a>
            <a href="https://example.org/vodplay/1-2-2.html">其他站点</a></li></ul>"#,
        );
        let urls = zxzj_lines(&doc, &base, &mut Record::default())?;
        assert_eq!(urls, [base.join("/vodplay/1-2-1.html")?]);
        let link = zxzj_share(br#"<script>var player_aaaa={"vod_data":{"title":"a;b"},"url":"https:\/\/pan.baidu.com\/s\/test?pwd=abcd"};</script>"#)?.ok_or(PluginError::Invalid)?;
        assert_eq!(link.kind, "baidu");
        assert_eq!(link.password, "abcd");
        assert!(zxzj_share(b"invalid template").is_err());
        Ok(())
    }

    #[test]
    fn catalog_results_are_scoped_to_resource_links() -> Result<(), PluginError> {
        for (catalog, listing, body, id, kind) in [
            (
                &*HDMOLI,
                r#"<li><div class="detail"><h4 class="title"><a href="/movie/index42.html">demo</a></h4></div></li>"#,
                r#"<a class="resource-option" data-url="https://pan.quark.cn/s/test">夸克</a>"#,
                "hdmoli-42",
                "quark",
            ),
            (
                &*SOUSOU,
                r#"<li><a class="search-item-title" href="/doc/abc">demo</a></li>"#,
                r#"<div class="resource-box"><h1>demo</h1><a class="jump-link" href="https://www.alipan.com/s/test">阿里</a></div>"#,
                "sousou-abc",
                "aliyun",
            ),
            (
                &*CLMAO,
                r#"<li><a class="SearchListTitle_result_title" href="/information/abc">demo</a></li>"#,
                r#"<a href="magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=a">A</a><a href="magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567">B</a>"#,
                "clmao-abc",
                "magnet",
            ),
        ] {
            let site = catalog.site();
            let doc = Document::from(listing);
            let base = Url::parse(site.base)?;
            let entry =
                || (site.entry)(&doc.select_single("li"), &base).ok_or(PluginError::Invalid);
            let row = (site.detail)(&Document::from(body), entry()?, None)?;
            assert_eq!(row.unique_id, id);
            assert_eq!(row.links.len(), 1);
            assert_eq!(row.links[0].kind, kind);
            assert!((site.detail)(&Document::from("invalid"), entry()?, None).is_err());
        }
        Ok(())
    }
}
