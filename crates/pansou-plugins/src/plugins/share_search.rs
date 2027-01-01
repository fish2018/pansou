use crate::common::{
    AsyncPlugin, PluginError, SearchContext, bounded_list,
    html::{CHROME_124, HtmlRequest, clean, document},
    sha256_hex, utc_datetime,
};
use async_trait::async_trait;
use dom_query::Document;
use pansou_core::{Record, message_links, parse_link};
use pansou_net::JsonHeaders;
use regex::Regex;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    sync::LazyLock,
};
use tokio::time::timeout_at;
use url::Url;

#[derive(Clone, Copy)]
pub(super) enum ShareSearch {
    Duanjuw,
    Feikuai,
}

impl ShareSearch {
    async fn lookup(self, ctx: &SearchContext, keyword: &str) -> Result<Vec<Record>, PluginError> {
        let (base, url) = match self {
            Self::Duanjuw => {
                let base = Url::parse("https://sm3.cc/")?;
                let mut url = base.join("so/search.php")?;
                url.query_pairs_mut().extend_pairs([
                    ("act", "search"),
                    ("q", keyword),
                    ("page", "1"),
                ]);
                (base, url)
            }
            Self::Feikuai => {
                let base = Url::parse("https://feikuai.in/")?;
                let mut url = base.join("t_search/search_proxy.php")?;
                url.query_pairs_mut().extend_pairs([
                    ("wd", keyword),
                    ("res", "merge"),
                    ("src", "all"),
                    ("title_only", "1"),
                    ("max_total", "60"),
                ]);
                (base, url)
            }
        };
        if matches!(self, Self::Feikuai) {
            let headers = JsonHeaders {
                referer: base.as_str(),
                user_agent: CHROME_124,
                language: "zh-CN,zh;q=0.9",
                send_origin: false,
                no_cache: false,
            };
            let body = ctx.http.request_json(url, headers, None, 2 << 20).await?;
            return feikuai(&body.bytes);
        }
        let body = HtmlRequest {
            base: &base,
            user_agent: CHROME_124,
            cache_control: None,
            max_bytes: 2 << 20,
            retry_ms: &[],
            seconds: 8,
        }
        .fetch(ctx, &url, None)
        .await?;
        duanjuw(&document(&body.bytes, encoding_rs::UTF_8)?)
    }
}

#[async_trait]
impl AsyncPlugin for ShareSearch {
    fn name(&self) -> &str {
        match self {
            Self::Duanjuw => "duanjuw",
            Self::Feikuai => "feikuai",
        }
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let rows = tokio::select! {
            biased;
            _=ctx.cancel.cancelled()=>return Err(PluginError::Cancelled),
            result=timeout_at(ctx.background_deadline,self.lookup(ctx,keyword))=>result.map_err(|_|PluginError::Timeout)??,
        };
        if rows.is_empty() {
            return Ok(());
        }
        ctx.publish(rows).await
    }
}

fn duanjuw(doc: &Document) -> Result<Vec<Record>, PluginError> {
    static BREAK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<br\s*/?>").unwrap_or_else(|e| panic!("{e}")));
    static START: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^\s*[0-9]+\s*[、.．]\s*《").unwrap_or_else(|e| panic!("{e}"))
    });
    let bubble = doc.select_single(".message.system .bubble");
    if bubble.is_empty() {
        return Err(PluginError::Invalid);
    }
    let html = bubble.inner_html();
    let html = BREAK.replace_all(&html, "\n");
    let starts = START
        .find_iter(&html)
        .take(51)
        .map(|m| m.start())
        .collect::<Vec<_>>();
    if starts.is_empty()
        && !["未找到", "没有", "暂无", "未搜索到"]
            .iter()
            .any(|text| bubble.text().contains(text))
    {
        return Err(PluginError::Invalid);
    }
    let mut rows = Vec::new();
    for (i, start) in starts.iter().take(50).enumerate() {
        let fragment =
            Document::from(&html[*start..starts.get(i + 1).copied().unwrap_or(html.len())]);
        let body = fragment.select_single("body");
        let text = body.formatted_text();
        let Some((title, _)) = text
            .split_once('《')
            .and_then(|(_, part)| part.split_once('》'))
        else {
            continue;
        };
        let title = clean(title);
        let anchors = body
            .select("a[href]")
            .iter()
            .take(50)
            .filter_map(|a| Some((a.attr("href")?.to_string(), a.parent().text().to_string())))
            .collect::<Vec<_>>();
        let links = message_links(&text, &anchors, &title);
        if let Some(first) = links.first() {
            rows.push(Record {
                unique_id: format!("duanjuw-{}", sha256_hex(&format!("{title}\n{}", first.url))),
                title,
                content: clean(&text),
                links,
                ..Default::default()
            });
        }
    }
    Ok(rows)
}

pub(super) struct Yunsou;

impl Yunsou {
    async fn run(ctx: &SearchContext, base: &Url, keyword: &str) -> Result<(), PluginError> {
        let mut seen = HashSet::new();
        let mut pages = 1;
        for page in 1..=10 {
            let mut url = base.clone();
            let file = if page == 1 {
                format!("{keyword}.html")
            } else {
                format!("{keyword}-{page}.html")
            };
            url.path_segments_mut()
                .map_err(|_| PluginError::Invalid)?
                .extend(["s", &file]);
            // The public results page accepts a plain PanSou GET. No synthetic referrer.
            let mut rows = {
                let body = ctx.http.get(url, None, 2 << 20).await?;
                let doc = document(&body.bytes, encoding_rs::UTF_8)?;
                if page == 1 {
                    pages = doc
                        .select_single("el-pagination")
                        .attr(":total")
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(0)
                        .div_ceil(10)
                        .clamp(1, 10);
                }
                yunsou(&doc)?
            };
            rows.retain(|row| seen.len() < 100 && seen.insert(row.unique_id.clone()));
            if rows.is_empty() {
                break;
            }
            ctx.publish(rows).await?;
            if page >= pages || seen.len() == 100 {
                break;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl AsyncPlugin for Yunsou {
    fn name(&self) -> &str {
        "yunsou"
    }
    fn priority(&self) -> u8 {
        2
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let base = Url::parse("https://wpys.cc/")?;
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(ctx.background_deadline, Self::run(ctx, &base, keyword)) => {
                result.map_err(|_| PluginError::Timeout)?
            }
        }
    }
}

fn yunsou(doc: &Document) -> Result<Vec<Record>, PluginError> {
    static COPY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"copyText\([^,]+,\s*'[^']*',\s*'([^']+)',\s*'([^']*)'")
            .unwrap_or_else(|e| panic!("{e}"))
    });
    let list = doc.select_single(".listBox");
    if list.is_empty() {
        return Err(PluginError::Invalid);
    }
    let mut rows = Vec::new();
    let cards = list.select(".list .item");
    for card in cards.iter().take(50) {
        let title = clean(
            &card
                .attr("data-title")
                .unwrap_or_else(|| card.select_single(".title").text()),
        );
        if title.is_empty() {
            continue;
        }
        let link = card.select("*").iter().find_map(|button| {
            let event = button
                .attr("onclick")
                .or_else(|| button.attr("@click.stop"))?;
            let params = COPY.captures(&event)?;
            let mut link = parse_link(&params[1], "")?;
            let password = params[2].trim();
            if link.password.is_empty() && !password.is_empty() && password.len() <= 32 {
                link.password = password.into();
            }
            Some(link)
        });
        if let Some(mut link) = link {
            let date = card.select_single(".type.time").text();
            link.datetime = utc_datetime(&format!("{} 00:00:00", date.trim()));
            rows.push(Record {
                unique_id: format!("yunsou-{}", sha256_hex(&link.url)),
                title,
                datetime: link.datetime.clone(),
                links: vec![link],
                ..Default::default()
            });
        }
    }
    if !cards.is_empty() && rows.is_empty() {
        return Err(PluginError::Invalid);
    }
    Ok(rows)
}

#[derive(Deserialize)]
struct FeikuaiResponse {
    data: BTreeMap<String, FeikuaiGroup>,
}
#[derive(Deserialize)]
#[serde(transparent)]
struct FeikuaiGroup(#[serde(deserialize_with = "bounded_list")] Vec<FeikuaiItem>);
#[derive(Deserialize)]
struct FeikuaiItem {
    url: String,
    title: Option<String>,
    ingest_title: Option<String>,
    note: Option<String>,
    desc: Option<String>,
    password: Option<String>,
    datetime: Option<String>,
}
fn feikuai(bytes: &[u8]) -> Result<Vec<Record>, PluginError> {
    let payload: FeikuaiResponse = serde_json::from_slice(bytes)?;
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for item in payload.data.into_values().flat_map(|group| group.0) {
        let title = [item.title, item.ingest_title, item.note]
            .into_iter()
            .flatten()
            .map(|value| clean(&value))
            .find(|value| !value.is_empty());
        let (Some(title), Some(mut link)) = (title, parse_link(&item.url, "")) else {
            continue;
        };
        if !seen.insert(link.url.clone()) {
            continue;
        }
        if let Some(password) = item.password.as_deref().filter(|v| !v.trim().is_empty()) {
            link.password = password.trim().into();
        }
        link.datetime = item.datetime.unwrap_or_default();
        rows.push(Record {
            unique_id: format!("feikuai-{}", sha256_hex(&link.url)),
            title,
            content: item.desc.unwrap_or_default(),
            datetime: link.datetime.clone(),
            links: vec![link],
            ..Default::default()
        });
        if rows.len() == 60 {
            break;
        }
    }
    Ok(rows)
}

#[cfg(test)]
#[test]
fn listings_preserve_title_and_share_associations() -> Result<(), PluginError> {
    let listing = Document::from(
        r#"<div class="message system"><div class="bubble">1、《<b>短剧</b>一》<br>https://pan.quark.cn/s/first<br>2、《短剧二》<br>https://pan.baidu.com/s/second?pwd=code</div></div>"#,
    );
    let rows = duanjuw(&listing)?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].title, "短剧二");
    assert_eq!(rows[1].links[0].password, "code");
    let listing = Document::from(
        r#"<div class="listBox"><div class="list"><div class="item" data-title="有空格 的标题"><button @click.stop="copyText($event,'标题','https://pan.quark.cn/s/demo','abc1')">复制</button></div></div></div>"#,
    );
    assert_eq!(yunsou(&listing)?[0].links[0].password, "abc1");
    let rows=feikuai(br#"{"data":{"quark":[{"url":"https://pan.quark.cn/s/demo","title":"","ingest_title":"Demo","password":"1234"}]}}"#)?;
    assert_eq!(rows[0].title, "Demo");
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn yunsou_public_pages_encode_keywords_and_remove_duplicates()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        Router,
        http::{HeaderMap, Uri},
        routing::get,
    };
    let app = Router::new().fallback(get(|uri: Uri, headers: HeaderMap| async move {
        assert!(headers["user-agent"].to_str().is_ok_and(|s| s.contains("PanSou/")));
        assert!(!headers.contains_key("referer"));
        let links = match uri.path() {
            "/s/a%2Fb%3Fc.html" => vec!["first"],
            "/s/a%2Fb%3Fc-2.html" => vec!["first", "second"],
            _ => panic!("unexpected page"),
        };
        let items = links.into_iter().map(|slug| format!(
            r#"<div class="item" data-title="a/b?c"><button @click.stop="copyText($event,'a/b?c','https://pan.baidu.com/s/{slug}?pwd=abcd','xxxx')"></button></div>"#
        )).collect::<String>();
        format!(r#"<div class="listBox"><div class="list">{items}</div><el-pagination :total="11"></el-pagination></div>"#)
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let (ctx, mut rx) = crate::common::test_context("yunsou")?;
    Yunsou::run(&ctx, &base, "a/b?c").await?;
    for slug in ["first", "second"] {
        let (_, rows) = rx.try_recv()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].links[0].password, "abcd");
        assert!(rows[0].links[0].url.contains(slug));
    }
    assert!(rx.try_recv().is_err());
    assert!(
        yunsou(&Document::from(
            r#"<div class="listBox"><div class="list"><div class="item">changed</div></div></div>"#
        ))
        .is_err()
    );
    server.abort();
    Ok(())
}
