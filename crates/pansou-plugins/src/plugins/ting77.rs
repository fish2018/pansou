use crate::common::{
    AsyncPlugin, PluginError, SearchContext,
    html::{CHROME_124, clean, document, local_date},
    matches_keywords,
};
use async_trait::async_trait;
use dom_query::Document;
use pansou_core::{Link, Record, parse_link};
use pansou_net::JsonHeaders;
use serde::Deserialize;
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{Instant, timeout_at},
};
use url::Url;

const WINDOW: Duration = Duration::from_secs(65);
const REQUESTS: usize = 8;
const CACHE_TTL: Duration = Duration::from_secs(180);

#[derive(Default)]
pub(super) struct Ting77 {
    // One queue per plugin, shared by simultaneous searches. Serialize token + redirect
    // so another search for the same resource can reuse the first successful lookup.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    requests: VecDeque<Instant>,
    cache: VecDeque<Cached>,
}
struct Cached {
    id: String,
    drive: &'static str,
    link: Link,
    until: Instant,
}
impl State {
    fn reserve(&mut self, now: Instant) -> Result<(), PluginError> {
        while self
            .requests
            .front()
            .is_some_and(|start| *start + WINDOW <= now)
        {
            self.requests.pop_front();
        }
        if self.requests.len() >= REQUESTS {
            return Err(PluginError::RateLimited);
        }
        self.requests.push_back(now);
        Ok(())
    }
}

struct Entry {
    row: Record,
    drives: Vec<&'static str>,
}
fn listing(doc: &Document, keyword: &str) -> Result<Vec<Entry>, PluginError> {
    let items = doc.select("a.resource-row[href^='/resource/']");
    if items.is_empty() {
        let body = doc.select_single("body").text();
        if ["人机验证", "请登录后", "访问验证", "Just a moment"]
            .iter()
            .any(|s| body.contains(s))
        {
            return Err(PluginError::Protected);
        }
        if ["未找到", "没有找到", "暂无资源", "暂无搜索结果"]
            .iter()
            .any(|s| body.contains(s))
        {
            return Ok(Vec::new());
        }
        return Err(PluginError::Invalid);
    }
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let lower = keyword.to_lowercase();
    for item in items.iter().take(50) {
        let Some(href) = item.attr("href") else {
            continue;
        };
        let Some(id) = href.strip_prefix("/resource/") else {
            continue;
        };
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            continue;
        }
        let text = |selector: &str| clean(&item.select_single(selector).text());
        let title = text(".row-title");
        let drives: Vec<_> = [
            ("quark", ".cloud-badge.quark"),
            ("ali", ".cloud-badge.ali"),
            ("baidu", ".cloud-badge.baidu"),
        ]
        .into_iter()
        .filter_map(|(name, selector)| (!item.select_single(selector).is_empty()).then_some(name))
        .collect();
        if title.is_empty() || drives.is_empty() || !seen.insert(id.to_owned()) {
            continue;
        }
        let mut content = text(".row-desc");
        let size = text(".row-size");
        if !size.is_empty() {
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str("大小: ");
            content.push_str(&size);
        }
        let row = Record {
            unique_id: format!("ting77-{id}"),
            message_id: id.to_owned(),
            title,
            content,
            datetime: local_date(&text(".row-date")).unwrap_or_default(),
            tags: item
                .select(".row-tag")
                .iter()
                .take(16)
                .map(|tag| clean(&tag.text()))
                .filter(|s| !s.is_empty())
                .collect(),
            ..Default::default()
        };
        if matches_keywords(&row, &lower) {
            entries.push(Entry { row, drives });
        }
    }
    if seen.is_empty() {
        return Err(PluginError::Invalid);
    }
    Ok(entries)
}

#[derive(Deserialize)]
struct Ticket {
    code: i32,
    data: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct Token {
    token: String,
    ts: String,
}
fn token(bytes: &[u8]) -> Result<Token, PluginError> {
    let reply: Ticket = serde_json::from_slice(bytes)?;
    match reply.code {
        0 => reply
            .data
            .and_then(|value| serde_json::from_value::<Token>(value).ok())
            .filter(|data| {
                !data.token.is_empty()
                    && data.token.len() <= 2048
                    && !data.ts.is_empty()
                    && data.ts.len() <= 64
            })
            .ok_or(PluginError::Invalid),
        401 | 403 | 428 => Err(PluginError::Protected),
        429 => Err(PluginError::RateLimited),
        _ => Err(PluginError::Invalid),
    }
}
fn share(target: &Url, drive: &str) -> Result<Link, PluginError> {
    let expected = if drive == "ali" { "aliyun" } else { drive };
    if !matches!(target.scheme(), "http" | "https")
        || !target.username().is_empty()
        || target.password().is_some()
        || target.port().is_some()
        || target.as_str().len() > 4096
    {
        return Err(PluginError::Invalid);
    }
    parse_link(target.as_str(), "")
        .filter(|link| link.kind == expected)
        .ok_or(PluginError::Invalid)
}

impl Ting77 {
    async fn resolve(
        &self,
        ctx: &SearchContext,
        base: &Url,
        id: &str,
        drive: &'static str,
    ) -> Result<Link, PluginError> {
        let mut state = self.state.lock().await;
        let now = Instant::now();
        state.cache.retain(|item| item.until > now);
        if let Some(item) = state
            .cache
            .iter()
            .find(|item| item.drive == drive && item.id == id)
        {
            return Ok(item.link.clone());
        }
        let referer = base.join(&format!("resource/{id}"))?;
        let headers = JsonHeaders {
            referer: referer.as_str(),
            user_agent: CHROME_124,
            language: "zh-CN,zh;q=0.9",
            send_origin: false,
            no_cache: true,
        };
        let mut url = base.join("api/link/token")?;
        url.query_pairs_mut()
            .extend_pairs([("id", id), ("type", drive)]);
        state.reserve(now)?;
        let body = ctx
            .http
            .get_json_with_proxy_dns(url, headers, 512 << 10)
            .await?;
        let ticket = token(&body.bytes)?;
        let mut url = base.join("go")?;
        url.query_pairs_mut().extend_pairs([
            ("id", id),
            ("type", drive),
            ("token", &ticket.token),
            ("ts", &ticket.ts),
        ]);
        let target = ctx.http.redirect_target(url, &referer, CHROME_124).await?;
        let link = share(&target, drive)?;
        if state.cache.len() >= 24 {
            state.cache.pop_front();
        }
        state.cache.push_back(Cached {
            id: id.to_owned(),
            drive,
            link: link.clone(),
            until: Instant::now() + CACHE_TTL,
        });
        Ok(link)
    }

    async fn run(&self, ctx: &SearchContext, base: &Url, keyword: &str) -> Result<(), PluginError> {
        let mut url = base.join("search")?;
        url.query_pairs_mut().append_pair("q", keyword);
        let entries = {
            let body = ctx
                .http
                .get_routed_html(url, base, CHROME_124, 4 << 20, true, Some("no-cache"))
                .await?;
            listing(&document(&body.bytes, encoding_rs::UTF_8)?, keyword)?
        };
        let mut failure = None;
        for Entry { mut row, drives } in entries {
            for drive in drives {
                match self.resolve(ctx, base, &row.message_id, drive).await {
                    Ok(mut link) => {
                        link.work_title.clone_from(&row.title);
                        link.datetime.clone_from(&row.datetime);
                        row.links.push(link);
                    }
                    Err(e) if e.stops_details(true) => {
                        if !row.links.is_empty() {
                            ctx.publish(vec![row]).await?;
                        }
                        return Err(e);
                    }
                    Err(e) => failure = Some(e),
                }
            }
            if !row.links.is_empty() {
                ctx.publish(vec![row]).await?;
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[async_trait]
impl AsyncPlugin for Ting77 {
    fn name(&self) -> &str {
        "ting77"
    }
    fn priority(&self) -> u8 {
        2
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let base = Url::parse("https://sou.77ting.top/")?;
        tokio::select! {
            biased;
            _=ctx.cancel.cancelled()=>Err(PluginError::Cancelled),
            result=timeout_at(ctx.background_deadline,self.run(ctx,&base,keyword))=>result.map_err(|_|PluginError::Timeout)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::{HeaderMap, StatusCode, Uri, header},
        response::{IntoResponse, Redirect},
        routing::get,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    #[test]
    fn sliding_window_and_invalid_responses() -> Result<(), PluginError> {
        let mut state = State::default();
        let now = Instant::now();
        for n in 0..8 {
            state.reserve(now + Duration::from_secs(n))?;
        }
        assert!(matches!(
            state.reserve(now + Duration::from_secs(64)),
            Err(PluginError::RateLimited)
        ));
        state.reserve(now + WINDOW)?;
        assert!(matches!(
            state.reserve(now + WINDOW),
            Err(PluginError::RateLimited)
        ));
        assert!(matches!(
            token(br#"{"code":429,"data":{}}"#),
            Err(PluginError::RateLimited)
        ));
        assert!(matches!(
            token(br#"{"code":428}"#),
            Err(PluginError::Protected)
        ));
        assert!(token(br#"{"code":0,"data":{"ts":"123","token":""}}"#).is_err());
        for bogus in [
            "https://pan.baidu.com/s/demo",
            "https://pan.quark.cn.example.org/s/demo",
            "https://pan.quark.cn:9090/s/demo",
            "https://name@pan.quark.cn/s/demo",
            "https://pan.quark.cn/login",
        ] {
            assert!(share(&Url::parse(bogus)?, "quark").is_err());
        }
        assert_eq!(
            share(&Url::parse("https://www.alipan.com/s/demo")?, "ali")?.kind,
            "aliyun"
        );
        assert!(matches!(
            listing(&Document::from("<p>人机验证</p>"), "demo"),
            Err(PluginError::Protected)
        ));
        assert!(listing(&Document::from("<p>暂无资源</p>"), "demo")?.is_empty());
        assert!(listing(&Document::from("<a class='resource-row' href='/resource/../other'><i class='cloud-badge quark'></i><b class='row-title'>demo</b></a>"),"demo").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn resolves_two_drives_and_reuses_shares() -> Result<(), Box<dyn std::error::Error>> {
        let tokens = Arc::new(AtomicUsize::new(0));
        let calls = tokens.clone();
        let app=Router::new().fallback(get(move |uri:Uri, headers:HeaderMap| {
            let calls=calls.clone();
            async move {
                let query=uri.query().unwrap_or_default();
                if uri.path()=="/search" && query=="q=A+%26+B" {
                    return r#"<a class="resource-row" href="/resource/ref-1"><h2 class="row-title">A &amp; B</h2><p class="row-desc">demo</p><span class="row-size">1GB</span><i class="cloud-badge baidu"></i><i class="cloud-badge quark"></i><span class="row-date">2026-12-31</span><b class="row-tag">4K</b></a>
                    <a class="resource-row" href="/resource/ref-2"><h2 class="row-title">Other</h2><i class="cloud-badge quark"></i></a>"#.into_response();
                }
                if !headers.get(header::REFERER).and_then(|v|v.to_str().ok()).is_some_and(|v|v.ends_with("/resource/ref-1")) {return StatusCode::BAD_REQUEST.into_response();}
                match (uri.path(),query) {
                    ("/api/link/token","id=ref-1&type=quark"|"id=ref-1&type=baidu")=>{
                        calls.fetch_add(1,Ordering::Relaxed);
                        r#"{"code":0,"data":{"token":"ab+c","ts":"123"}}"#.into_response()
                    }
                    ("/go","id=ref-1&type=quark&token=ab%2Bc&ts=123")=>Redirect::to("https://pan.quark.cn/s/demo").into_response(),
                    ("/go","id=ref-1&type=baidu&token=ab%2Bc&ts=123")=>Redirect::to("https://pan.baidu.com/s/test?pwd=a1b2").into_response(),
                    _=>StatusCode::BAD_REQUEST.into_response(),
                }
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let source = Ting77::default();
        let (ctx, mut rx) = crate::common::test_context(source.name())?;
        let (a, b) = tokio::join!(
            source.run(&ctx, &base, "A & B"),
            source.run(&ctx, &base, "A & B")
        );
        a?;
        b?;
        for _ in 0..2 {
            let rows = rx.try_recv()?.1;
            assert_eq!(rows.len(), 1);
            let row = &rows[0];
            assert_eq!(row.unique_id, "ting77-ref-1");
            assert!(row.content.contains("大小: 1GB"));
            assert_eq!(row.tags, ["4K"]);
            assert_eq!(row.links.len(), 2);
            assert_eq!(row.links[0].work_title, "A & B");
            assert_eq!(row.links[1].password, "a1b2");
            assert_eq!(row.links[1].datetime, row.datetime);
        }
        assert_eq!(tokens.load(Ordering::Relaxed), 2);
        server.abort();
        Ok(())
    }
}
