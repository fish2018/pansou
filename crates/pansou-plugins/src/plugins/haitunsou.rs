use crate::common::{
    AsyncPlugin, PluginError, SearchContext,
    html::{CHROME_124, HtmlRequest, clean_entities, local_timestamp},
    matches_keywords, query_password,
};
use async_trait::async_trait;
use pansou_core::{Link, MediaTagBudget, Record};
use serde::Deserialize;
use std::collections::HashSet;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::timeout_at;
use url::Url;

pub struct Haitunsou;

#[derive(Deserialize)]
struct Items(#[serde(deserialize_with = "crate::common::bounded_list")] Vec<Item>);

#[derive(Default, Deserialize)]
#[serde(default)]
struct Item {
    id: Option<i64>,
    title: Option<String>,
    name: Option<String>,
    is_type: Option<i64>,
    url: Option<String>,
    code: Option<String>,
    times: Option<String>,
}

fn hex_digits(chars: &mut std::str::Chars<'_>, count: usize) -> Result<u16, PluginError> {
    let mut value = 0;
    for _ in 0..count {
        let digit = chars
            .next()
            .and_then(|ch| ch.to_digit(16))
            .ok_or(PluginError::Invalid)?;
        value = value * 16 + digit as u16;
    }
    Ok(value)
}

// Decode only the JS literal. The JSON parser handles the second escape layer.
fn decode_literal(input: &str) -> Result<String, PluginError> {
    let mut chars = input.chars();
    let mut output = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => return Ok(output),
            '\\' => match chars.next().ok_or(PluginError::Invalid)? {
                'x' => output.push(char::from(hex_digits(&mut chars, 2)? as u8)),
                'u' => {
                    let first = hex_digits(&mut chars, 4)?;
                    let mut tail = chars.clone();
                    if (0xd800..=0xdbff).contains(&first)
                        && tail.next() == Some('\\')
                        && tail.next() == Some('u')
                    {
                        let second = hex_digits(&mut tail, 4)?;
                        if (0xdc00..=0xdfff).contains(&second) {
                            output.extend(
                                char::decode_utf16([first, second])
                                    .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)),
                            );
                            chars = tail;
                            continue;
                        }
                    }
                    output
                        .push(char::from_u32(first.into()).unwrap_or(char::REPLACEMENT_CHARACTER));
                }
                '\n' => (),
                '\r' => {
                    if chars.as_str().starts_with('\n') {
                        chars.next();
                    }
                }
                'b' => output.push('\x08'),
                'f' => output.push('\x0c'),
                'n' => output.push('\n'),
                'r' => output.push('\r'),
                't' => output.push('\t'),
                'v' => output.push('\x0b'),
                '0' => output.push('\0'),
                other => output.push(other),
            },
            other => output.push(other),
        }
    }
    Err(PluginError::Invalid)
}

fn timestamp(value: &str) -> Option<String> {
    if value.len() != 10 {
        return None;
    }
    let date = OffsetDateTime::parse(&format!("{value}T00:00:00Z"), &Rfc3339)
        .ok()?
        .date();
    local_timestamp(date.midnight())
}

impl Item {
    fn record(self, budget: Option<&mut MediaTagBudget>) -> Option<Record> {
        let name = clean_entities(self.name.as_deref().unwrap_or_default());
        let original = clean_entities(self.title.as_deref().unwrap_or_default());
        let raw = if original.is_empty() {
            &name
        } else {
            &original
        };
        let value = raw
            .strip_prefix("资源标题：")
            .or_else(|| raw.strip_prefix("资源标题:"))
            .unwrap_or(raw)
            .trim();
        let (title, description) = value
            .split_once("资源描述：")
            .or_else(|| value.split_once("资源描述:"))
            .unwrap_or((value, ""));
        let title = title.trim();
        if title.is_empty() {
            return None;
        }
        let content = [name.as_str(), description.trim(), raw]
            .into_iter()
            .find(|s| !s.is_empty())?;
        let url = Url::parse(self.url?.trim()).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let kind = match url.host_str()? {
            "pan.quark.cn" => "quark",
            "www.aliyundrive.com" | "aliyundrive.com" | "www.alipan.com" | "alipan.com" => "aliyun",
            "pan.baidu.com" => "baidu",
            "drive.uc.cn" => "uc",
            "pan.xunlei.com" => "xunlei",
            _ => return None,
        };
        if ["quark", "aliyun", "baidu", "uc", "xunlei"]
            .get(self.is_type.unwrap_or_default() as usize)
            .is_some_and(|expected| *expected != kind)
        {
            return None;
        }
        let password = self
            .code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| query_password(&url, &["pwd", "password", "code"]));
        let datetime = self
            .times
            .as_deref()
            .and_then(|s| timestamp(s.trim()))
            .unwrap_or_else(|| {
                OffsetDateTime::now_utc()
                    .format(&Rfc3339)
                    .unwrap_or_default()
            });
        let id = if let Some(id) = self.id.filter(|id| *id > 0) {
            id.to_string()
        } else {
            crate::common::sha256_hex(url.as_str())
        };
        let unique_id = format!("haitunsou-{id}");
        let media_tags = budget
            .and_then(|budget| crate::common::media_tags::shared(budget, title, description, &[]))
            .map(|evidence| evidence.tags())
            .unwrap_or_default();
        Some(Record {
            message_id: unique_id.clone(),
            unique_id,
            title: title.into(),
            content: content.into(),
            datetime: datetime.clone(),
            links: vec![Link {
                media_tags,
                kind: kind.into(),
                url: url.into(),
                password,
                datetime,
                work_title: title.into(),
            }],
            tags: vec![kind.into()],
            ..Default::default()
        })
    }
}

fn decode(
    page: &str,
    keyword: &str,
    mut budget: Option<&mut MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    let encoded = ["const list = JSON.parse('", "let listItems = JSON.parse('"]
        .into_iter()
        .find_map(|marker| page.split_once(marker))
        .ok_or(PluginError::Invalid)?
        .1;
    let Items(items) = serde_json::from_str(&decode_literal(encoded)?)?;
    let keyword = keyword.to_lowercase();
    let mut seen = HashSet::new();
    Ok(items
        .into_iter()
        .filter_map(|item| item.record(budget.as_deref_mut()))
        .filter(|row| {
            let link = &row.links[0];
            seen.insert((link.url.clone(), link.password.clone()))
                && matches_keywords(row, &keyword)
        })
        .collect())
}

impl Haitunsou {
    async fn run(ctx: &SearchContext, keyword: &str, base: Url) -> Result<(), PluginError> {
        let keyword = clean_entities(keyword);
        if keyword.is_empty() {
            return Ok(());
        }
        let mut url = base.clone();
        url.path_segments_mut()
            .map_err(|_| PluginError::Invalid)?
            .push("s")
            .push(&format!("{keyword}.html"));
        let request = HtmlRequest {
            base: &base,
            user_agent: CHROME_124,
            cache_control: Some("no-cache"),
            max_bytes: 3 << 20,
            retry_ms: &[],
            seconds: 25,
        };
        let body = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(PluginError::Cancelled),
            result = timeout_at(ctx.background_deadline, request.fetch(ctx,&url,None)) => result.map_err(|_| PluginError::Timeout)??,
        };
        let rows = decode(
            std::str::from_utf8(&body.bytes).map_err(|_| PluginError::Invalid)?,
            &keyword,
            ctx.tag_budget().as_deref_mut(),
        )?;
        drop(body);
        if !rows.is_empty() {
            ctx.publish(rows).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl AsyncPlugin for Haitunsou {
    fn name(&self) -> &str {
        "haitunsou"
    }
    fn priority(&self) -> u8 {
        2
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        Self::run(ctx, keyword, Url::parse("https://www.haitunsou.com/")?).await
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
    use std::sync::atomic::Ordering;
    use tokio::net::TcpListener;

    #[test]
    fn literal_and_page_boundaries() -> Result<(), PluginError> {
        assert_eq!(decode_literal(r"A\x42\u4ed9\uD83D\uDE00\''")?, "AB仙😀'");
        assert_eq!(decode_literal("a\\\r\nb\\\nc'")?, "abc");
        assert!(decode("let listItems = JSON.parse('[]')", "x", None)?.is_empty());
        for text in [
            "error",
            "const list = JSON.parse('[]",
            r"const list = JSON.parse('\xzz')",
            r"const list = JSON.parse('\u12')",
            "const list = JSON.parse('[')",
        ] {
            assert!(decode(text, "x", None).is_err());
        }
        let oversized = format!("const list = JSON.parse('[{}{{}}]')", "{},".repeat(512));
        assert!(decode(&oversized, "x", None).is_err());
        assert!(timestamp("2026-02-29").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn embedded_search_matches_go() -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/haitunsou_go.json"))?;
        let html = fixture["html"]
            .as_str()
            .ok_or(PluginError::Invalid)?
            .to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let referer = base.to_string();
        let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
            assert_eq!(uri.path(), "/s/%E4%BB%99%E9%80%86.html");
            assert_eq!(headers["cache-control"], "no-cache");
            assert_eq!(headers["referer"], referer);
            let body = html.clone();
            async move { body }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context("haitunsou")?;
        Haitunsou::run(&ctx, " 仙逆 ", base.clone()).await?;
        let (_, results) = messages.try_recv()?;
        assert_eq!(results.len(), 6);
        for (row, expected) in results.iter().zip(
            fixture["results"]
                .as_array_mut()
                .ok_or(PluginError::Invalid)?,
        ) {
            assert_eq!(
                row.datetime.get(..19),
                expected["datetime"].as_str().and_then(|s| s.get(..19))
            );
            expected["datetime"] = row.datetime.clone().into();
            expected["links"][0]["datetime"] = row.datetime.clone().into();
        }
        crate::common::compare_fixture(results, fixture["results"].clone())?;
        ctx.remaining_bytes.store(0, Ordering::Relaxed);
        assert!(matches!(
            Haitunsou::run(&ctx, "仙逆", base).await,
            Err(PluginError::Budget)
        ));
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        assert!(messages.try_recv().is_err());
        server.abort();
        Ok(())
    }
}
