use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME,
    html::{CHROME_91, document},
    matches_keywords,
};
use async_trait::async_trait;
use dom_query::{Document, Selection};
use pansou_core::{Link, Record};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

pub struct Nyaa;

fn record(row: &Selection<'_>) -> Option<Record> {
    // A comment counter can link to the same post immediately before its title.
    let title_link = row.select_single("td[colspan='2'] a[href*='/view/']:not([href*='#'])");
    let href = title_link.attr("href")?;
    let path = href.split_once("/view/")?.1;
    let id = path
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .filter(|s| !s.is_empty())?;
    let title = title_link.text();
    let title = if title.trim().is_empty() {
        title_link.attr_or("title", "").to_string()
    } else {
        title.trim().to_owned()
    };
    let url = row
        .select_single("td.text-center a[href^='magnet:']")
        .attr("href")?;
    let category = row.select_single("td:nth-child(1) a").attr_or("title", "");
    let date = row
        .select_single("td.text-center[data-timestamp]")
        .attr("data-timestamp")
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|ts| *ts > 0)
        .and_then(|ts| OffsetDateTime::from_unix_timestamp(ts).ok())
        .unwrap_or_else(OffsetDateTime::now_utc);
    let cells = row.select("td.text-center");
    let mut content = Vec::with_capacity(5);
    let mut tags = Vec::with_capacity(4);
    if !category.is_empty() {
        content.push(format!("分类: {category}"));
        tags.push(category.to_string());
    }
    if let Some(cell) = cells.iter().nth(1) {
        let size = cell.text();
        if !size.trim().is_empty() {
            content.push(format!("大小: {}", size.trim()));
        }
    }
    let mut counts = cells.iter().skip(cells.length().saturating_sub(3));
    for label in ["做种", "下载", "完成"] {
        let count = if cells.length() >= 6 {
            counts.next()?.text().trim().to_owned()
        } else {
            "0".into()
        };
        content.push(format!("{label}: {count}"));
        tags.push(format!("{label}:{count}"));
    }
    Some(Record {
        unique_id: format!("nyaa-{id}"),
        title,
        tags,
        content: content.join(" | "),
        datetime: date.format(&Rfc3339).ok()?,
        links: vec![Link {
            kind: "magnet".into(),
            url: url.to_string(),
            datetime: ZERO_TIME.into(),
            ..Default::default()
        }],
        ..Default::default()
    })
}

fn listing(doc: &Document, term: &str) -> Result<Vec<Record>, PluginError> {
    let body = doc.select("table.torrent-list tbody");
    if body.is_empty() && doc.select_single(".alert-info, .alert-warning").is_empty() {
        return Err(PluginError::Invalid);
    }
    let rows = body.select("tr");
    if rows.length() > 512 {
        return Err(PluginError::Budget);
    }
    let term = term.to_lowercase();
    Ok(rows
        .iter()
        .filter_map(|row| record(&row))
        .filter(|row| matches_keywords(row, &term))
        .collect())
}

async fn run(ctx: &SearchContext, base: &Url, keyword: &str) -> Result<(), PluginError> {
    let keyword = ctx
        .ext
        .get("title_en")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(keyword);
    let mut url = base.clone();
    url.query_pairs_mut()
        .append_pair("f", "0")
        .append_pair("c", "0_0")
        .append_pair("q", keyword);
    // Resolve the fixed catalog hostname at the configured SOCKS proxy, as for
    // TG. Tracker checks keep their independent, pinned address handling.
    let rows = {
        let body = ctx
            .get_with_retry(std::time::Duration::from_secs(6), || {
                ctx.http
                    .get_routed_html(url.clone(), base, CHROME_91, 4 << 20, true, None)
            })
            .await?;
        listing(&document(&body.bytes, encoding_rs::UTF_8)?, keyword)?
    };
    if !rows.is_empty() {
        ctx.publish(rows).await?;
    }
    Ok(())
}

#[async_trait]
impl AsyncPlugin for Nyaa {
    fn name(&self) -> &str {
        "nyaa"
    }
    fn skip_service_filter(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let base = Url::parse("https://nyaa.si/")?;
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = tokio::time::timeout_at(ctx.background_deadline, run(ctx, &base, keyword)) => result.map_err(|_| PluginError::Timeout)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::Uri, routing::get};
    use std::sync::Arc;

    #[tokio::test]
    async fn configured_socks_proxy_resolves_catalog_host() -> Result<(), Box<dyn std::error::Error>>
    {
        use pansou_net::{Http, ProxyConfig};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let (mut ctx, _messages) = crate::common::test_context("nyaa")?;
        ctx.http = Arc::new(Http::with_proxy(
            1,
            &pansou_core::Budget::from_env(1, true),
            ProxyConfig::new(format!("socks5://{}", proxy.local_addr()?), String::new()),
        )?);
        let base = Url::parse("https://catalog.invalid/")?;
        // Stop at the proxy handshake. No DNS lookup or outbound connection is needed.
        let handshake = async {
            let (mut socket, _) = proxy.accept().await?;
            let mut greeting = [0; 3];
            socket.read_exact(&mut greeting).await?;
            assert_eq!(greeting, [5, 1, 0]);
            socket.write_all(&[5, 0]).await?;
            let mut connect = [0; 5];
            socket.read_exact(&mut connect).await?;
            assert_eq!(connect[..4], [5, 1, 0, 3]);
            let mut host = vec![0; usize::from(connect[4])];
            socket.read_exact(&mut host).await?;
            assert_eq!(host, b"catalog.invalid");
            assert_eq!(socket.read_u16().await?, 443);
            Ok::<_, std::io::Error>(())
        };
        tokio::select! {
            result = handshake => result?,
            result = run(&ctx, &base, "demo") => panic!("missing proxy handshake: {result:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn matches_english_query_and_go_magnets() -> Result<(), Box<dyn std::error::Error>> {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/nyaa_go.json"))?;
        let listing_html = fixture["listing"]
            .as_str()
            .ok_or(PluginError::Invalid)?
            .replacen(
                r#"<a href="/view/42""#,
                r#"<a href="/view/42#comments">8</a><a href="/view/42""#,
                1,
            );
        let app = Router::new().route(
            "/",
            get(move |uri: Uri| async move {
                assert_eq!(uri.query(), Some("f=0&c=0_0&q=A+%26+B"));
                listing_html
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (mut ctx, mut messages) = crate::common::test_context("nyaa")?;
        Arc::make_mut(&mut ctx.ext).insert("title_en".into(), "A & B".into());
        run(&ctx, &base, "另一个").await?;
        crate::common::compare_fixture(messages.try_recv()?.1, fixture["results"].clone())?;
        assert_eq!(ctx.http.limits().started_attempts(), 1);
        assert!(listing(&Document::from("<h1>Error</h1>"), "").is_err());
        assert!(
            listing(
                &Document::from("<table class='torrent-list'><tbody></tbody></table>"),
                ""
            )?
            .is_empty()
        );
        ctx.cancel.cancel();
        assert!(matches!(
            Nyaa.search(&ctx, "test").await,
            Err(PluginError::Cancelled)
        ));
        server.abort();
        Ok(())
    }
}
