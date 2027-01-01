use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME,
    html::{CHROME_91, clean, document, legacy_id},
    matches_keywords, utc_datetime,
};
use async_trait::async_trait;
use dom_query::{Document, Selection};
use encoding_rs::UTF_8;
use pansou_core::{Link, Record};
use regex::Regex;
use std::{sync::LazyLock, time::Duration};
use tokio::{
    sync::Mutex,
    time::{Instant, timeout, timeout_at},
};
use url::Url;

pub struct U3c3 {
    origins: [Url; 2],
    cached: Mutex<Option<Form>>,
}

#[derive(Clone)]
struct Form {
    origin: usize,
    value: String,
    expires: Instant,
}

async fn page<T>(
    ctx: &SearchContext,
    base: &Url,
    url: &Url,
    budget: Duration,
    parse: impl FnOnce(&Document) -> Result<T, PluginError>,
) -> Result<T, PluginError> {
    let request = ctx.get_with_retry(Duration::from_secs(6), || {
        ctx.http
            .get_routed_html(url.clone(), base, CHROME_91, 4 << 20, true, None)
    });
    let body = timeout(budget, request)
        .await
        .map_err(|_| PluginError::Timeout)??;
    let doc = document(&body.bytes, UTF_8)?;
    if !doc
        .select_single("form#challenge-form, .cf-turnstile, .g-recaptcha, input[name='captcha']")
        .is_empty()
    {
        return Err(PluginError::Protected);
    }
    parse(&doc)
}

fn search_field(doc: &Document) -> Result<String, PluginError> {
    static FIELD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?m)^\s*var\s+nmefafej\s*=\s*"([^"\r\n]+)""#)
            .unwrap_or_else(|error| panic!("{error}"))
    });
    let input = doc
        .select_single("input[name='search2']")
        .attr_or("value", "");
    if (6..=512).contains(&input.len()) {
        return Ok(input.to_string());
    }
    for script in doc.select("script").iter() {
        let text = script.text();
        if let Some(value) = FIELD.captures(&text).and_then(|c| c.get(1))
            && (6..=512).contains(&value.len())
        {
            return Ok(value.as_str().to_owned());
        }
    }
    Err(PluginError::Invalid)
}

fn datetime(raw: &str) -> String {
    match raw.len() {
        10 => utc_datetime(&format!("{raw} 00:00:00")),
        // Go's time.Parse uses year zero for an omitted year.
        11 => utc_datetime(&format!("0000-{raw}:00")),
        _ => utc_datetime(raw),
    }
}

fn record(row: &Selection<'_>) -> Option<Record> {
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("<[^>]*>").unwrap_or_else(|error| panic!("{error}")));
    let cell = row.select("td:nth-child(2)");
    if cell.text().contains("[置顶]") {
        return None;
    }
    let title = clean(&TAG.replace_all(&cell.select("a").text(), ""));
    if title.is_empty() {
        return None;
    }
    let links: Vec<_> = row
        .select("td:nth-child(3) a[href^='magnet:']")
        .iter()
        .filter_map(|node| node.attr("href"))
        .filter(|value| value.starts_with("magnet:?"))
        .map(|value| Link {
            url: value.to_string(),
            kind: "magnet".into(),
            datetime: ZERO_TIME.into(),
            ..Default::default()
        })
        .collect();
    if links.is_empty() {
        return None;
    }
    let category = row.select_single("td:nth-child(1) a").attr_or("title", "");
    let size = row.select("td:nth-child(4)").text();
    let date = row.select("td:nth-child(5)").text();
    let content = [
        ("分类", category.as_ref()),
        ("大小", size.trim()),
        ("时间", date.trim()),
    ]
    .into_iter()
    .filter(|(_, value)| !value.is_empty())
    .map(|(label, value)| format!("{label}: {value}"))
    .collect::<Vec<_>>()
    .join(" | ");
    let id = legacy_id(&format!("u3c3-{title}-{}", size.trim()));
    Some(Record {
        unique_id: format!("u3c3-{id}"),
        title,
        content,
        links,
        datetime: datetime(date.trim()),
        tags: vec!["种子".into(), "磁力链接".into()],
        ..Default::default()
    })
}

fn listing(doc: &Document, keyword: &str) -> Result<Vec<Record>, PluginError> {
    if doc.select_single("tbody").is_empty() {
        return Err(PluginError::Invalid);
    }
    let candidates = doc.select("tbody tr.default");
    if candidates.length() > 512 {
        return Err(PluginError::Budget);
    }
    let keyword = keyword.to_lowercase();
    Ok(candidates
        .iter()
        .filter_map(|row| record(&row))
        .filter(|row| matches_keywords(row, &keyword))
        .collect())
}

impl U3c3 {
    pub fn new() -> Result<Self, url::ParseError> {
        Ok(Self {
            origins: [
                Url::parse("https://u3c3u3c3.u3c3u3c3u3c3.com/")?,
                Url::parse("https://u3c3.com/")?,
            ],
            cached: Mutex::new(None),
        })
    }

    async fn form(&self, ctx: &SearchContext) -> Result<Form, PluginError> {
        // Only one refresh at a time. Keep the origin and its form
        // value together, and release the lock before any keyword request.
        let mut cached = self.cached.lock().await;
        if let Some(form) = cached.as_ref().filter(|f| Instant::now() < f.expires) {
            return Ok(form.clone());
        }
        let first = cached.as_ref().map_or(0, |form| form.origin);
        let mut last_error = PluginError::Invalid;
        for origin in [first, 1 - first] {
            let base = &self.origins[origin];
            // A stalled homepage must leave time for the other origin and
            // the keyword request, even with a short custom plugin timeout.
            let remaining = ctx
                .background_deadline
                .saturating_duration_since(Instant::now());
            let budget = if origin == first {
                remaining * 3 / 5
            } else {
                remaining / 2
            };
            if budget.is_zero() {
                return Err(PluginError::Timeout);
            }
            let budget = budget.min(Duration::from_secs(10));
            match page(ctx, base, base, budget, search_field).await {
                Ok(value) => {
                    let form = Form {
                        origin,
                        value,
                        expires: Instant::now() + Duration::from_secs(3600),
                    };
                    *cached = Some(form.clone());
                    return Ok(form);
                }
                Err(error) if error.stops_details(true) => return Err(error),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    }

    async fn run(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let form = self.form(ctx).await?;
        let base = &self.origins[form.origin];
        let mut url = base.clone();
        url.query_pairs_mut()
            .append_pair("search2", &form.value)
            .append_pair("search", keyword);
        let rows = page(ctx, base, &url, Duration::from_secs(15), |doc| {
            listing(doc, keyword)
        })
        .await?;
        if !rows.is_empty() {
            ctx.publish(rows).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl AsyncPlugin for U3c3 {
    fn name(&self) -> &str {
        "u3c3"
    }
    fn priority(&self) -> u8 {
        5
    }
    fn skip_service_filter(&self) -> bool {
        true
    }

    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(ctx.background_deadline, self.run(ctx, keyword)) => result.map_err(|_| PluginError::Timeout)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::{HeaderMap, Uri},
        routing::get,
    };
    use serde_json::Value;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    #[test]
    fn distinguishes_empty_tables_and_invalid_pages() -> Result<(), PluginError> {
        assert!(listing(&Document::from("<table><tbody></tbody></table>"), "4K")?.is_empty());
        assert!(listing(&Document::from("<h1>Error</h1>"), "4K").is_err());
        assert!(
            search_field(&Document::from(
                r#"<script>// var nmefafej = "ignored";</script>"#
            ))
            .is_err()
        );
        assert_eq!(
            search_field(&Document::from("<input name='search2' value='sample'>"))?,
            "sample"
        );
        assert_eq!(datetime("2026-01-02 03:04:05"), "2026-01-02T03:04:05Z");
        assert_eq!(datetime("02-30 10:23"), ZERO_TIME);
        Ok(())
    }

    #[tokio::test]
    async fn slow_home_leaves_time_for_backup_but_access_restrictions_stop()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let app = Router::new()
            .route(
                "/delayed",
                get(|uri: Uri| async move {
                    if uri.query().is_some() {
                        return "<table><tbody></tbody></table>";
                    }
                    tokio::time::sleep(Duration::from_millis(650)).await;
                    "<input name='search2' value='sample'>"
                }),
            )
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    ""
                }),
            )
            .route(
                "/limited",
                get(|| async { axum::http::StatusCode::TOO_MANY_REQUESTS }),
            )
            .route(
                "/verification",
                get(|| async { "<form id='challenge-form'></form>" }),
            )
            .route(
                "/good",
                get(|uri: Uri| async move {
                    if let Some(query) = uri.query() {
                        assert_eq!(query, "search2=sample&search=test");
                        "<table><tbody></tbody></table>"
                    } else {
                        "<input name='search2' value='sample'>"
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        for (path, attempts) in [
            ("delayed", 2),
            ("slow", 3),
            ("limited", 1),
            ("verification", 1),
        ] {
            let plugin = U3c3 {
                origins: [base.join(path)?, base.join("good")?],
                cached: Mutex::new(None),
            };
            let (mut ctx, _messages) = crate::common::test_context(plugin.name())?;
            ctx.background_deadline = Instant::now() + Duration::from_millis(1500);
            let result = plugin.search(&ctx, "test").await;
            match path {
                "limited" => assert!(matches!(result, Err(PluginError::RateLimited))),
                "verification" => assert!(matches!(result, Err(PluginError::Protected))),
                _ => result?,
            }
            assert_eq!(ctx.http.limits().started_attempts(), attempts);
        }
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn shares_homepage_across_keywords_and_refreshes_the_active_origin()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/u3c3_go.json"))?;
        let html = fixture["listing"]
            .as_str()
            .ok_or(PluginError::Invalid)?
            .to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let backup = base.join("alternate")?;
        let referer = backup.to_string();
        let misses = Arc::new(AtomicUsize::new(0));
        let homes = Arc::new(AtomicUsize::new(0));
        let misses_count = misses.clone();
        let homes_count = homes.clone();
        let app = Router::new()
            .route("/", get(move || async move {
                misses_count.fetch_add(1, Ordering::Relaxed);
                "<html></html>"
            }))
            .route("/alternate", get(move |uri: Uri, headers: HeaderMap| async move {
                assert_eq!(headers["referer"], referer);
                if let Some(query) = uri.query() {
                    assert!(query.starts_with("search2=sample%2Bvalue&search="));
                    return html;
                }
                homes_count.fetch_add(1, Ordering::Relaxed);
                "<script>\n// var nmefafej = \"unused\";\nvar nmefafej = \"sample+value\";\n</script>".to_owned()
            }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let plugin = U3c3 {
            origins: [base, backup],
            cached: Mutex::new(None),
        };
        let (ctx, mut messages) = crate::common::test_context(plugin.name())?;
        let (first, second) = tokio::join!(
            plugin.search(&ctx, "星空 4k"),
            plugin.search(&ctx, "4k Anime")
        );
        first?;
        second?;
        let mut results = [messages.try_recv()?.1, messages.try_recv()?.1];
        results.sort_by_key(Vec::len);
        let [filtered, all] = results;
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].unique_id, all[0].unique_id);
        // Parsing preserves Go's year zero. Publication fills it with the batch clock.
        let mut expected: Vec<Record> = serde_json::from_value(fixture["results"].clone())?;
        for row in &mut expected {
            row.fill_plugin_datetime(ZERO_TIME);
        }
        assert_eq!(all, expected);
        assert_eq!(homes.load(Ordering::Relaxed), 1);
        plugin
            .cached
            .lock()
            .await
            .as_mut()
            .ok_or(PluginError::Invalid)?
            .expires = Instant::now();
        plugin.search(&ctx, "absent").await?;
        assert!(messages.try_recv().is_err());
        assert_eq!(misses.load(Ordering::Relaxed), 1);
        assert_eq!(homes.load(Ordering::Relaxed), 2);
        assert_eq!(ctx.http.limits().available_attempts(), 1);
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        let _held = plugin.cached.lock().await;
        ctx.cancel.cancel();
        assert!(matches!(
            plugin.search(&ctx, "4K").await,
            Err(PluginError::Cancelled)
        ));
        server.abort();
        Ok(())
    }
}
