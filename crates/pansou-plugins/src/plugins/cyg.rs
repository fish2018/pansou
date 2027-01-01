use crate::common::{
    AsyncPlugin, PluginError, SearchContext, bounded_list,
    html::{CHROME_124, clean, document},
    matches_keywords,
    session::add_link,
    utc_datetime,
};
use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use pansou_core::{Record, parse_link};
use pansou_net::JsonHeaders;
use serde::Deserialize;
use std::{collections::HashSet, time::Duration};
use tokio::{
    sync::Mutex,
    time::{Instant, sleep_until, timeout_at},
};
use url::Url;

// The download endpoint rate limits bursts before a 20-post page finishes.
// Share one clock across searches, without holding the lock during I/O.
const DETAIL_INTERVAL: Duration = Duration::from_millis(350);

#[derive(Default)]
pub(super) struct Cyg {
    next_detail: Mutex<Option<Instant>>,
}

#[derive(Deserialize)]
struct Post {
    id: u64,
    title: Title,
    date_gmt: Option<String>,
}
#[derive(Deserialize)]
struct Title {
    rendered: String,
}
#[derive(Deserialize)]
struct Download {
    url: Option<String>,
    #[serde(rename = "downloadPwd")]
    code: Option<String>,
}

fn posts(bytes: &[u8], keyword: &str) -> Result<Vec<Record>, PluginError> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let posts: Vec<Post> = bounded_list(&mut de)?;
    de.end()?;
    let mut rows = Vec::new();
    let keyword = keyword.to_lowercase();
    let mut seen = HashSet::new();
    for post in posts.into_iter().take(20) {
        if post.id == 0 || post.title.rendered.len() > 4096 || !seen.insert(post.id) {
            continue;
        }
        let doc = document(post.title.rendered.as_bytes(), encoding_rs::UTF_8)?;
        let row = Record {
            message_id: post.id.to_string(),
            unique_id: format!("cyg-{}", post.id),
            title: clean(&doc.select_single("body").text()),
            datetime: utc_datetime(&post.date_gmt.unwrap_or_default().replacen('T', " ", 1)),
            ..Default::default()
        };
        if !row.title.is_empty() && matches_keywords(&row, &keyword) {
            rows.push(row);
        }
    }
    Ok(rows)
}

fn add_downloads(row: &mut Record, bytes: &[u8]) -> Result<(), PluginError> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let links: Vec<Download> = bounded_list(&mut de)?;
    de.end()?;
    for item in links.into_iter().take(32) {
        let Some(raw) = item.url.filter(|s| s.len() <= 2048) else {
            continue;
        };
        let Ok(url) = Url::parse(raw.trim()) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
        {
            continue;
        }
        let Some(mut link) = parse_link(url.as_str(), "") else {
            continue;
        };
        // extractPwd unlocks the archive. Only downloadPwd belongs to the share.
        if link.password.is_empty()
            && let Some(code) = item.code.filter(|s| s.len() <= 32)
        {
            link.password = code.trim().to_owned();
        }
        add_link(&mut row.links, link);
    }
    Ok(())
}

impl Cyg {
    async fn pace_detail(&self) {
        let mut next = self.next_detail.lock().await;
        if let Some(ready) = *next {
            sleep_until(ready).await;
        }
        *next = Some(Instant::now() + DETAIL_INTERVAL);
    }

    async fn run(&self, ctx: &SearchContext, base: &Url, keyword: &str) -> Result<(), PluginError> {
        let headers = || JsonHeaders {
            referer: base.as_str(),
            user_agent: CHROME_124,
            language: "zh-CN,zh;q=0.9",
            send_origin: false,
            no_cache: false,
        };
        let mut url = base.join("wp-json/wp/v2/posts")?;
        url.query_pairs_mut().extend_pairs([
            ("per_page", "20"),
            ("search", keyword),
            ("search_columns[]", "post_title"),
            ("_fields", "id,title,date_gmt"),
        ]);
        let rows = {
            let body = ctx
                .get_with_retry(Duration::from_secs(4), || {
                    ctx.http
                        .get_json_with_proxy_dns(url.clone(), headers(), 512 << 10)
                })
                .await?;
            posts(&body.bytes, keyword)?
        };
        let mut requests = stream::iter(rows)
            .map(|mut row| async move {
                let mut url = base.join("wp-json/acg-studio/v1/download")?;
                url.query_pairs_mut().append_pair("id", &row.message_id);
                let body = ctx
                    .get_with_retry(Duration::from_secs(3), || async {
                        self.pace_detail().await;
                        ctx.http
                            .get_json_with_proxy_dns(url.clone(), headers(), 256 << 10)
                            .await
                    })
                    .await?;
                add_downloads(&mut row, &body.bytes)?;
                Ok::<_, PluginError>(row)
            })
            .buffer_unordered(3);
        let mut failure = None;
        while let Some(result) = requests.next().await {
            match result {
                Ok(row) if !row.links.is_empty() => ctx.publish(vec![row]).await?,
                Ok(_) => (),
                Err(e) if e.stops_details(true) => return Err(e),
                Err(e) => failure = Some(e),
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[async_trait]
impl AsyncPlugin for Cyg {
    fn name(&self) -> &str {
        "cyg"
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let base = Url::parse("https://www.acgndog.com/")?;
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(ctx.background_deadline,self.run(ctx,&base,keyword)) => result.map_err(|_|PluginError::Timeout)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::Uri, routing::get};
    #[tokio::test]
    async fn detail_spacing_survives_a_cancelled_waiter() {
        let plugin = Cyg::default();
        let start = Instant::now();
        plugin.pace_detail().await;
        let next = *plugin.next_detail.lock().await;
        assert!(next.is_some_and(|t| t >= start + DETAIL_INTERVAL));
        {
            let waiting = plugin.pace_detail();
            tokio::pin!(waiting);
            assert!(futures_util::poll!(&mut waiting).is_pending());
        }
        assert_eq!(*plugin.next_detail.lock().await, next);
        plugin.pace_detail().await;
        assert!(next.is_some_and(|t| Instant::now() >= t));
    }

    #[tokio::test]
    async fn downloads_are_scoped_to_distinct_matching_posts()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let app=Router::new().fallback(get(|uri:Uri|async move{
            match uri.path(){
                "/wp-json/wp/v2/posts"=>{
                    assert!(uri.query().unwrap_or_default().contains("search=a%26b"));
                    r#"[{"id":4,"title":{"rendered":"<b>A&amp;B</b>"},"date_gmt":"2026-11-10T09:08:07"},{"id":5,"title":{"rendered":"Other"}},{"id":4,"title":{"rendered":"A&amp;B"}}]"#
                }
                "/wp-json/acg-studio/v1/download"=>{
                    assert_eq!(uri.query(),Some("id=4"));
                    r#"[{"url":"https://pan.baidu.com/s/first","extractPwd":"archive"},{"url":"https://pan.baidu.com/s/first","downloadPwd":"abcd"},{"url":"https://pan.quark.cn/s/second","extractPwd":"archive"},{"url":"https://example.org/download"}]"#
                }
                _=>panic!("unexpected request"),
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut rx) = crate::common::test_context("cyg")?;
        Cyg::default().run(&ctx, &base, "a&b").await?;
        let (_, rows) = rx.try_recv()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "A&B");
        assert_eq!(rows[0].datetime, "2026-11-10T09:08:07Z");
        assert_eq!(rows[0].links.len(), 2);
        assert_eq!(rows[0].links[0].password, "abcd");
        assert!(rows[0].links[1].password.is_empty());
        assert!(rx.try_recv().is_err());
        assert!(posts(br#"{"error":true}"#, "abc").is_err());
        assert!(add_downloads(&mut Record::default(), b"[] trailing").is_err());
        server.abort();
        Ok(())
    }
    #[tokio::test]
    async fn transient_detail_failure_retries_once_but_rejections_stop()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::http::StatusCode;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        for (status, recover, attempts) in [
            (StatusCode::BAD_GATEWAY, true, 2),
            (StatusCode::SERVICE_UNAVAILABLE, false, 2),
            (StatusCode::NOT_FOUND, false, 1),
            (StatusCode::FORBIDDEN, false, 1),
            (StatusCode::TOO_MANY_REQUESTS, false, 1),
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let hits = count.clone();
            let app = Router::new().fallback(get(move |uri: Uri| {
                let hits = hits.clone();
                async move {
                    if uri.path() == "/wp-json/wp/v2/posts" {
                        return (StatusCode::OK, r#"[{"id":9,"title":{"rendered":"demo"}}]"#);
                    }
                    assert_eq!(uri.query(), Some("id=9"));
                    if hits.fetch_add(1, Ordering::Relaxed) == 1 && recover {
                        (StatusCode::OK, r#"[{"url":"https://pan.quark.cn/s/demo"}]"#)
                    } else {
                        (status, "unavailable")
                    }
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let (ctx, mut rx) = crate::common::test_context("cyg")?;
            let result = Cyg::default().run(&ctx, &base, "demo").await;
            assert_eq!(result.is_ok(), recover);
            assert_eq!(count.load(Ordering::Relaxed), attempts);
            assert_eq!(rx.try_recv().is_ok(), recover);
            assert!(rx.try_recv().is_err());
            server.abort();
        }
        Ok(())
    }
}
