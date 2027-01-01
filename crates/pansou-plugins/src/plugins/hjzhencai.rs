use crate::common::{
    AsyncPlugin, PluginError, SearchContext,
    html::{add_unique, clean},
    paged_vod::{self, Catalog, DETAIL, Entry, Site, internal},
};
use async_trait::async_trait;
use dom_query::{Document, Selection};
use pansou_core::{Link, Record};
use regex::Regex;
use std::{collections::HashSet, sync::LazyLock};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

static MIRRORS: crate::common::mirrors::Mirrors<'static> =
    crate::common::mirrors::Mirrors::new(&[BASE, "https://www.huanjuanwp.shop/"]);
const BASE: &str = "https://www.hjzhencai.top/";
static TEXT_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https?://[A-Za-z0-9./?&=%#_~:+-]+").unwrap_or_else(|e| panic!("{e}"))
});

fn image(node: &Selection<'_>, url: &Url) -> Option<String> {
    for key in ["data-original", "data-src", "src"] {
        let raw = node.attr_or(key, "");
        let raw = raw.trim();
        if !raw.is_empty()
            && !raw.contains("/load.gif")
            && let Ok(src) = url.join(raw)
            && matches!(src.scheme(), "http" | "https")
            && src.username().is_empty()
            && src.password().is_none()
        {
            return Some(src.into());
        }
    }
    None
}
fn entry(card: &Selection<'_>, base: &Url) -> Option<Entry> {
    let anchor = card.select_single(".module-card-item-title a");
    let url = internal(base, &anchor.attr("href")?, &DETAIL)?;
    let title = clean(&anchor.text());
    if title.is_empty() {
        return None;
    }
    let unique_id = format!("hjzhencai-{}", &DETAIL.captures(url.path())?[1]);
    let mut content = Vec::new();
    for node in card
        .select(".module-card-item-class, .module-item-note, .module-info-item-content")
        .iter()
    {
        add_unique(&mut content, clean(&node.text()));
    }
    let mut tags = Vec::new();
    add_unique(
        &mut tags,
        clean(&card.select(".module-card-item-class").text()),
    );
    let images = image(&card.select_single("img"), &url)
        .into_iter()
        .collect();
    Some(Entry {
        url,
        row: Record {
            unique_id,
            title,
            content: content.join(" | "),
            tags,
            images,
            ..Default::default()
        },
    })
}

fn share(raw: &str, nearby: &str) -> Option<Link> {
    paged_vod::share(raw, nearby, false)
}

fn links(
    doc: &Document,
    title: &str,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Link>, PluginError> {
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut tags = crate::common::media_tags::LinkEvidence::default();
    let mut remaining = 4usize << 20;
    for wrap in doc.select(".down-wrap").iter() {
        let nodes = wrap.select(".down-src, .down-card");
        if nodes.length() > 1024 {
            return Err(PluginError::Budget);
        }
        let nodes = nodes.iter().collect::<Vec<_>>();
        let mut group_tags = None;
        for group in nodes.split_inclusive(|node| node.has_class("down-src")) {
            let heading = group.last().filter(|node| node.has_class("down-src"));
            let cards = &group[..group.len() - usize::from(heading.is_some())];
            for card in cards {
                let label = clean(&card.select(".down-card-name").text());
                let include =
                    !label.is_empty() && label != title && (label != "第1集" || cards.len() > 1);
                let text = card.text();
                let nearby = clean(&TEXT_URL.replace_all(&text, " "));
                let local = budget
                    .as_deref_mut()
                    .and_then(|budget| budget.read(&label, 512))
                    .map(|local| group_tags.map_or(local, |group| local.with_fallback(group)));
                let mut add = |raw: &str| -> Result<(), PluginError> {
                    let Some(mut link) = share(raw, &nearby) else {
                        return Ok(());
                    };
                    if budget.is_some() {
                        tags.observe(&link.url, &link.password, local);
                    }
                    if !seen.insert((link.url.clone(), link.password.clone())) {
                        return Ok(());
                    }
                    if rows.len() >= 512 {
                        return Err(PluginError::Budget);
                    }
                    remaining = remaining
                        .checked_sub(
                            title.len() + label.len() + link.url.len() + Link::PAYLOAD_SIZE,
                        )
                        .ok_or(PluginError::Budget)?;
                    link.work_title = if include {
                        format!("{title} {label}")
                    } else {
                        title.into()
                    };
                    rows.push(link);
                    Ok(())
                };
                let anchors = card.select("a[href]");
                for a in anchors.iter() {
                    add(&a.attr_or("href", ""))?;
                }
                if anchors.is_empty() {
                    for m in TEXT_URL.find_iter(&text) {
                        add(m.as_str())?;
                    }
                }
            }
            group_tags = budget
                .as_deref_mut()
                .and_then(|budget| budget.read(heading?.text().trim(), 64));
        }
    }
    if let Some(budget) = budget {
        let fallback = (rows.len() == 1).then(|| budget.read(title, 512)).flatten();
        tags.apply(&mut rows, fallback);
    }
    Ok(rows)
}

fn detail(
    doc: &Document,
    entry: Entry,
    budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Record, PluginError> {
    if doc
        .select_single(".module-info-main, .down-wrap")
        .is_empty()
    {
        return Err(PluginError::Invalid);
    }
    let mut row = entry.row;
    let title = clean(&doc.select_single(".module-info-heading h1").text());
    if !title.is_empty() {
        row.title = title;
    }
    let mut parts = Vec::new();
    add_unique(&mut parts, std::mem::take(&mut row.content));
    add_unique(
        &mut parts,
        clean(
            &doc.select_single(".module-info-introduction-content")
                .text(),
        ),
    );
    let mut date = None;
    for field in doc.select(".module-info-main .module-info-item").iter() {
        let label = clean(&field.select(".module-info-item-title").text());
        let label = label.trim_end_matches([':', '：']);
        let value = clean(&field.select(".module-info-item-content").text());
        if label == "更新" {
            let stamp = match value.len() {
                10 => format!("{value}T00:00:00+08:00"),
                19 => format!("{}+08:00", value.replace(' ', "T")),
                _ => continue,
            };
            if let Ok(parsed) = OffsetDateTime::parse(&stamp, &Rfc3339) {
                date = Some(parsed);
            }
        } else if !label.is_empty() && !value.is_empty() {
            add_unique(&mut parts, format!("{label}：{value}"));
        }
    }
    row.datetime = date
        .unwrap_or_else(OffsetDateTime::now_utc)
        .format(&Rfc3339)
        .unwrap_or_default();
    parts.push(format!("来源：{}", entry.url));
    row.content = parts.join("\n");
    for node in doc.select(".module-info-tag a").iter() {
        add_unique(&mut row.tags, clean(&node.text()));
    }
    if let Some(poster) = image(&doc.select_single(".module-info-poster img"), &entry.url) {
        row.images = vec![poster];
    }
    row.links = links(doc, &row.title, budget)?;
    Ok(row)
}

pub struct Hjzhencai(Catalog);

impl Hjzhencai {
    pub fn new(bytes: usize) -> Self {
        static SITE: Site = Site {
            base: BASE,
            mirrors: Some(&MIRRORS),
            first_page: |kw| format!("/index.php/vod/search.html?wd={kw}"),
            marker: ".module-heading-search, .module-card-item",
            items: ".module-card-item",
            entry,
            detail,
            max_pages: 3,
            max_entries: 48,
            max_bytes: 2 << 20,
            retry_ms: &[],
            concurrency: 3,
            allow_private_details: false,
            follow_referer: false,
        };
        Self(Catalog::new(&SITE, bytes))
    }
}

#[async_trait]
impl AsyncPlugin for Hjzhencai {
    fn name(&self) -> &str {
        "hjzhencai"
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        self.0.search(ctx, keyword).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::{HeaderMap, StatusCode, Uri},
        routing::get,
    };
    use serde_json::Value;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    #[test]
    fn captured_pages_match_go() -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/hjzhencai_go.json"))?;
        let base = Url::parse(BASE)?;
        let doc = Document::from(fixture["search"].as_str().ok_or(PluginError::Invalid)?);
        let mut items = doc
            .select(".module-card-item")
            .iter()
            .filter_map(|card| entry(&card, &base))
            .collect::<Vec<_>>();
        assert_eq!(items.len(), 3);
        assert_eq!(items[2].row.unique_id, "hjzhencai-6524");
        let page = Document::from(fixture["detail"].as_str().ok_or(PluginError::Invalid)?);
        let row = detail(&page, items.remove(0), None)?;
        crate::common::compare_fixture(vec![row], fixture["results"].clone())?;
        Ok(())
    }

    #[test]
    fn scoped_codes_and_episode_titles() -> Result<(), PluginError> {
        let doc = Document::from(
            r#"<a href="https://pan.quark.cn/s/ad">outside</a><div class="down-wrap">
        <div class="down-src">夸克</div>
        <div class="down-card"><span class="down-card-name">第1集</span><a href="https://pan.quark.cn/s/first?"></a><a href="https://pan.quark.cn/s/first"></a>提取码：abcd</div>
        <div class="down-card"><span class="down-card-name">第2集</span><a href="https://pan.quark.cn/s/second?z=2&amp;pwd=1234"></a>提取码：abcd</div>
        <div class="down-src">天翼</div>
        <div class="down-card"><span class="down-card-name">第1集</span>https://cloud.189.cn/web/share?code=shareID</div></div>"#,
        );
        let rows = links(&doc, "作品", None)?;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].password, "abcd");
        assert_eq!(rows[0].work_title, "作品 第1集");
        assert_eq!(rows[1].url, "https://pan.quark.cn/s/second?pwd=1234&z=2");
        assert_eq!(rows[1].password, "1234");
        assert_eq!(rows[2].work_title, "作品");
        assert_eq!(rows[2].password, "");
        for raw in [
            "https://pan.quark.cn/s/a?pwd=%xx",
            "https://pan.quark.cn@bad.example/s/x",
            "https://cloud.189.cn/web/share?code=",
            "https://pan.quark.cn:443/s/abc",
            "https://pan.quark.cn/s/",
            "https://pan.baidu.com.bad.example/s/x",
        ] {
            assert!(share(raw, "").is_none(), "{raw}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn partial_pages_cache_only_successful_details_and_respect_refresh()
    -> Result<(), Box<dyn std::error::Error>> {
        let counts = Arc::new([const { AtomicUsize::new(0) }; 6]);
        let calls = counts.clone();
        let app=Router::new().fallback(get(move|uri:Uri,headers:HeaderMap|{
            let path=uri.path();
            let index=match path {
                "/index.php/vod/search.html"=>0,
                "/vod/search/page/2"=>1,
                "/vod/detail/id/1.html"=>2,
                "/vod/detail/id/2.html"=>3,
                "/vod/detail/id/3.html"=>4,
                "/vod/detail/id/4.html"=>5,
                _=>panic!("unexpected target {uri}"),
            };
            calls[index].fetch_add(1,Ordering::Relaxed);
            if index==0{assert_eq!(uri.query(),Some("wd=movie+%26+test"));}
            if index>1 {assert!(headers["referer"].to_str().unwrap_or_default().ends_with("/index.php/vod/search.html?wd=movie+%26+test"));}
            async move {
                if index<2 {
                    let ids=if index==0 {vec![1,2]}else{vec![1,3,4]};
                    let mut html=ids.into_iter().map(|id|format!(r#"<div class="module-card-item"><div class="module-card-item-title"><a href="/vod/detail/id/{id}.html">movie &amp; test</a></div></div>"#)).collect::<String>();
                    html.push_str(r#"<div id="page"><a class="page-next" title="尾页" href="/vod/search/page/99"></a><a class="page-next" title="下一页" href="/vod/search/page/2"></a></div>"#);
                    return (StatusCode::OK,html);
                }
                if index==3{return (StatusCode::SERVICE_UNAVAILABLE,String::new());}
                if index==5{return (StatusCode::OK,"<div class=module-info-main></div>".into());}
                (StatusCode::OK,format!(r#"<div class="down-wrap"><div class="down-card"><a href="https://pan.quark.cn/s/{index}"></a></div></div>"#))
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let plugin = Hjzhencai::new(1 << 20);
        let (mut ctx, mut messages) = crate::common::test_context(plugin.name())?;
        for refresh in [false, false, true] {
            Arc::make_mut(&mut ctx.ext).insert("refresh".into(), Value::from(refresh));
            assert!(matches!(
                plugin.0.run(&ctx, "movie & test", &base).await,
                Err(PluginError::Network(_))
            ));
            let mut rows = [messages.try_recv()?.1, messages.try_recv()?.1];
            rows.sort_by(|a, b| a[0].unique_id.cmp(&b[0].unique_id));
            assert_eq!(rows[0][0].links[0].url, "https://pan.quark.cn/s/2");
            rows[0][0].links.clear();
            assert_eq!(rows[1][0].unique_id, "hjzhencai-3");
            assert!(messages.try_recv().is_err());
        }
        assert_eq!(
            counts.each_ref().map(|v| v.load(Ordering::Relaxed)),
            [3, 3, 2, 3, 2, 3]
        );
        assert_eq!(ctx.http.limits().available_attempts(), 1);
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        assert_eq!(plugin.0.slots.available_permits(), 3);
        server.abort();
        Ok(())
    }
}
