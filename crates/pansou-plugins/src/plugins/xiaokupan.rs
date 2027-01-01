use crate::common::{
    AsyncPlugin, PluginError, SearchContext, bounded_list,
    html::{CHROME_124, clean},
    session::format_time,
    sha256_hex,
};
use async_trait::async_trait;
use pansou_core::{Record, parse_link};
use pansou_net::JsonHeaders;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    sync::Mutex,
    time::{Instant, timeout_at},
};
use url::Url;

#[derive(Default)]
pub(super) struct Xiaokupan {
    route: Mutex<Option<(Instant, String)>>,
}

// Only decode the subset of Seroval used by search results. Never execute scripts.
#[derive(Deserialize)]
struct Node {
    t: u8,
    i: Option<u32>,
    #[serde(default)]
    s: Value,
    p: Option<Fields>,
    #[serde(default, deserialize_with = "bounded_list")]
    a: Vec<Node>,
}
#[derive(Deserialize)]
struct Fields {
    #[serde(deserialize_with = "bounded_list")]
    k: Vec<String>,
    #[serde(deserialize_with = "bounded_list")]
    v: Vec<Node>,
}
struct Tree<'a>(HashMap<u32, &'a Node>);
impl<'a> Tree<'a> {
    fn index(root: &'a Node) -> Result<Self, PluginError> {
        let mut stack = vec![root];
        let mut refs = HashMap::new();
        let mut count = 0;
        while let Some(node) = stack.pop() {
            count += 1;
            if count > 32768 {
                return Err(PluginError::Budget);
            }
            if let Some(id) = node.i
                && refs.insert(id, node).is_some()
            {
                return Err(PluginError::Invalid);
            }
            if let Some(p) = &node.p {
                if p.k.len() != p.v.len() {
                    return Err(PluginError::Invalid);
                }
                stack.extend(&p.v);
            }
            stack.extend(&node.a);
        }
        Ok(Self(refs))
    }
    fn resolve(&self, mut node: &'a Node) -> Option<&'a Node> {
        for _ in 0..16 {
            if node.t != 4 {
                return Some(node);
            }
            node = self.0.get(&u32::try_from(node.s.as_u64()?).ok()?)?;
        }
        None
    }
    fn field(&self, node: &'a Node, key: &str) -> Option<&'a Node> {
        let props = self.resolve(node)?.p.as_ref()?;
        let i = props.k.iter().position(|k| k == key)?;
        self.resolve(props.v.get(i)?)
    }
    fn text(&self, node: &'a Node, key: &str) -> &'a str {
        self.field(node, key)
            .filter(|v| v.t == 1)
            .and_then(|v| v.s.as_str())
            .unwrap_or_default()
            .trim()
    }
    fn row(&self, node: &'a Node, kind: &str) -> Option<Record> {
        let url = self.text(node, "url");
        if url.len() > 4096 {
            return None;
        }
        let mut link = parse_link(url, "")?;
        if link.kind != kind {
            return None;
        }
        if !matches!(kind, "magnet" | "ed2k") {
            let url = Url::parse(url).ok()?;
            if !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
                return None;
            }
        }
        let mut title = clean(self.text(node, "note"));
        for suffix in ["投稿链接:", "投稿链接：", "链接:", "链接："] {
            if let Some(value) = title.strip_suffix(suffix) {
                title = value.trim_end().to_owned();
                break;
            }
        }
        if title.is_empty() || title.len() > 4096 {
            return None;
        }
        if link.password.is_empty() {
            link.password = self.text(node, "password").chars().take(64).collect();
        }
        link.work_title.clone_from(&title);
        link.datetime =
            format_time(OffsetDateTime::parse(self.text(node, "datetime"), &Rfc3339).ok());
        let mut tags = vec![link.kind.clone()];
        let source = self.text(node, "source");
        if !source.is_empty() && source.len() <= 256 {
            tags.push(clean(source));
        }
        let images = self
            .field(node, "images")
            .into_iter()
            .flat_map(|n| &n.a)
            .take(6)
            .filter_map(|item| self.resolve(item)?.s.as_str())
            .filter(|s| s.len() <= 2048 && s.starts_with("https://"))
            .map(str::to_owned)
            .collect();
        let id = format!("xiaokupan-{}", sha256_hex(url));
        Some(Record {
            unique_id: id.clone(),
            message_id: id,
            content: title.clone(),
            title,
            datetime: link.datetime.clone(),
            links: vec![link],
            images,
            tags,
            ..Default::default()
        })
    }
}
fn parse(body: &[u8]) -> Result<Vec<Record>, PluginError> {
    let root: Node = serde_json::from_slice(body)?;
    let tree = Tree::index(&root)?;
    let groups = ["result", "searchResults", "merged_by_type"]
        .into_iter()
        .try_fold(&root, |node, key| tree.field(node, key))
        .and_then(|n| n.p.as_ref())
        .ok_or(PluginError::Invalid)?;
    let mut rows = vec![];
    let mut seen = HashSet::new();
    let mut count = 0;
    for (kind, node) in groups.k.iter().zip(&groups.v) {
        let values = tree
            .resolve(node)
            .filter(|n| n.t == 9)
            .ok_or(PluginError::Invalid)?;
        for item in &values.a {
            count += 1;
            if count > 1024 {
                return Err(PluginError::Budget);
            }
            if let Some(row) = tree.row(item, kind)
                && seen.insert(row.unique_id.clone())
            {
                rows.push(row);
                if rows.len() >= 80 {
                    return Ok(rows);
                }
            }
        }
    }
    if rows.is_empty() && count > 0 {
        return Err(PluginError::Invalid);
    }
    Ok(rows)
}
fn route_id(script: &str) -> Result<String, PluginError> {
    static ROUTE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b[a-f0-9]{64}\b").unwrap_or_else(|e| panic!("{e}")));
    let (before, _) = script.split_once("/s/$query").ok_or(PluginError::Invalid)?;
    let start = before.ceil_char_boundary(before.len().saturating_sub(2048));
    ROUTE
        .find_iter(&before[start..])
        .last()
        .map(|v| v.as_str().to_owned())
        .ok_or(PluginError::Invalid)
}
impl Xiaokupan {
    async fn route(
        &self,
        ctx: &SearchContext,
        base: &Url,
        stale: Option<&str>,
    ) -> Result<String, PluginError> {
        let mut route = self.route.lock().await;
        if let Some((until, id)) = route.as_ref()
            && *until > Instant::now()
            && stale != Some(id.as_str())
        {
            return Ok(id.clone());
        }
        *route = None;
        let fetch = |url: Url| {
            ctx.http
                .get_routed_html(url, base, CHROME_124, 4 << 20, true, None)
        };
        let home = fetch(base.clone()).await?;
        static ASSET: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"/assets/index-[A-Za-z0-9_-]+\.js").unwrap_or_else(|e| panic!("{e}"))
        });
        let html = std::str::from_utf8(&home.bytes).map_err(|_| PluginError::Invalid)?;
        let asset_url = base.join(ASSET.find(html).ok_or(PluginError::Invalid)?.as_str())?;
        drop(home);
        let asset = fetch(asset_url).await?;
        let id = route_id(std::str::from_utf8(&asset.bytes).map_err(|_| PluginError::Invalid)?)?;
        *route = Some((Instant::now() + Duration::from_secs(1800), id.clone()));
        Ok(id)
    }
    async fn query(
        ctx: &SearchContext,
        base: &Url,
        keyword: &str,
        id: &str,
    ) -> Result<Vec<Record>, PluginError> {
        let query = json!({"t":10,"i":1,"p":{"k":["query"],"v":[{"t":1,"s":keyword}]},"o":0});
        let payload =
            json!({"t":{"t":10,"i":0,"p":{"k":["data"],"v":[query]},"o":0},"f":63,"m":[]});
        let mut url = base.join(&format!("_serverFn/{id}"))?;
        url.query_pairs_mut()
            .append_pair("payload", &payload.to_string());
        let mut referer = base.clone();
        referer
            .path_segments_mut()
            .map_err(|_| PluginError::Invalid)?
            .extend(["s", keyword]);
        let headers = JsonHeaders {
            referer: referer.as_str(),
            user_agent: CHROME_124,
            language: "zh-CN,zh;q=0.9",
            send_origin: true,
            no_cache: false,
        };
        let body = ctx.http.get_server_fn(url, headers, 4 << 20).await?;
        parse(&body.bytes)
    }
    async fn run(&self, ctx: &SearchContext, base: &Url, keyword: &str) -> Result<(), PluginError> {
        let id = self.route(ctx, base, None).await?;
        let rows = match Self::query(ctx, base, keyword, &id).await {
            Err(PluginError::Network(pansou_net::Error::Http(e)))
                if e.status().is_some_and(|s| s.as_u16() == 404) =>
            {
                let new = self.route(ctx, base, Some(&id)).await?;
                if new == id {
                    return Err(PluginError::Invalid);
                }
                Self::query(ctx, base, keyword, &new).await?
            }
            other => other?,
        };
        if !rows.is_empty() {
            ctx.publish(rows).await?;
        }
        Ok(())
    }
}
#[async_trait]
impl AsyncPlugin for Xiaokupan {
    fn name(&self) -> &str {
        "xiaokupan"
    }
    fn priority(&self) -> u8 {
        2
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let base = Url::parse("https://xiaokupan.com/")?;
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(ctx.background_deadline, self.run(ctx, &base, keyword)) => result.map_err(|_|PluginError::Timeout)?,
        }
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
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;
    const GO: &str = include_str!("../../../../tests/fixtures/xiaokupan_go.json");

    #[test]
    fn references_are_bounded_and_cannot_forge_a_drive() -> Result<(), PluginError> {
        let mut v: Value = serde_json::from_str(GO)?;
        let groups = &mut v["p"]["v"][0]["p"]["v"][0]["p"]["v"][1]["p"];
        let items = groups["v"][0]["a"]
            .as_array_mut()
            .ok_or(PluginError::Invalid)?;
        items.push(json!({"t":4,"s":5}));
        items.push(json!({"t":4,"i":18,"s":18}));
        groups["k"][1] = json!("quark");
        let rows = parse(&serde_json::to_vec(&v)?)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "仙逆 4K");
        assert!(parse(br#"{"t":10,"p":{"k":["result"],"v":[]}}"#).is_err());
        assert!(route_id("no search route").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn reads_current_route_then_replays_go_results() -> Result<(), Box<dyn std::error::Error>>
    {
        let homes = Arc::new(AtomicUsize::new(0));
        let count = homes.clone();
        let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
            let count = count.clone();
            async move {
                match uri.path() {
                    "/" => {
                        count.fetch_add(1, Ordering::Relaxed);
                        (
                            StatusCode::OK,
                            "<script type='module' src='/assets/index-demo.js'></script>"
                                .to_owned(),
                        )
                    }
                    "/assets/index-demo.js" => (
                        StatusCode::OK,
                        format!("const fn=search('{}'),route='/s/$query';", "b".repeat(64)),
                    ),
                    path if path == format!("/_serverFn/{}", "a".repeat(64)) => {
                        (StatusCode::NOT_FOUND, String::new())
                    }
                    path if path == format!("/_serverFn/{}", "b".repeat(64)) => {
                        let payload =
                            url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
                                .find(|(k, _)| k == "payload")
                                .and_then(|(_, val)| serde_json::from_str::<Value>(&val).ok());
                        if headers.get("x-tsr-serverFn").is_some_and(|v| v == "true")
                            && payload
                                .is_some_and(|v| v["t"]["p"]["v"][0]["p"]["v"][0]["s"] == "仙逆")
                        {
                            (StatusCode::OK, GO.to_owned())
                        } else {
                            (StatusCode::BAD_REQUEST, String::new())
                        }
                    }
                    _ => (StatusCode::BAD_REQUEST, String::new()),
                }
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let source = Xiaokupan::default();
        *source.route.lock().await =
            Some((Instant::now() + Duration::from_secs(60), "a".repeat(64)));
        let (ctx, mut rx) = crate::common::test_context(source.name())?;
        for _ in 0..2 {
            source.run(&ctx, &base, "仙逆").await?;
            let rows = rx.try_recv()?.1;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].title, "仙逆 4K");
            assert_eq!(rows[0].links[0].kind, "quark");
            assert_eq!(rows[0].links[0].work_title, rows[0].title);
            assert_eq!(rows[0].images, ["https://example.com/poster.jpg"]);
            assert_eq!(rows[1].links[0].password, "6666");
            assert_eq!(rows[1].tags, ["baidu", "web:test"]);
        }
        assert_eq!(homes.load(Ordering::Relaxed), 1);
        server.abort();
        Ok(())
    }
}
