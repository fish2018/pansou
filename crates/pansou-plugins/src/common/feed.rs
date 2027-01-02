use super::{PluginError, SearchContext, matches_keywords};
use pansou_core::Record;
use pansou_net::{Body, JsonHeaders};
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout_at};
use url::Url;

pub(crate) async fn get_json(
    ctx: &SearchContext,
    base: &str,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Body, PluginError> {
    let mut url = Url::parse(base)?.join(path)?;
    url.query_pairs_mut().extend_pairs(query);
    let headers = JsonHeaders {
        referer: base,
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36",
        language: "zh-CN,zh;q=0.9",
        send_origin: false,
        no_cache: false,
    };
    let body = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Err(PluginError::Cancelled),
        _ = tokio::time::sleep_until(ctx.background_deadline) => return Err(PluginError::Timeout),
        result = ctx.http.request_json(url, headers, None, 4 << 20) => result?,
    };
    if body.status != 200 {
        return Err(PluginError::Invalid);
    }
    Ok(body)
}

pub(crate) async fn search(
    ctx: &SearchContext,
    keyword: &str,
    url: Url,
    headers: JsonHeaders<'_>,
    post_body: Option<Vec<u8>>,
    decode: impl Fn(&[u8]) -> Result<Vec<Record>, PluginError> + Send + Sync,
) -> Result<(), PluginError> {
    let deadline = ctx
        .background_deadline
        .min(Instant::now() + Duration::from_secs(30));
    let run = async {
        for attempt in 0..3 {
            let result = ctx
                .http
                .request_json(url.clone(), headers, post_body.clone(), 4 << 20)
                .await;
            let error = match result {
                Ok(body) if body.status == 200 => {
                    let mut rows = decode(&body.bytes)?;
                    drop(body);
                    let keyword = keyword.to_lowercase();
                    rows.retain(|row| matches_keywords(row, &keyword));
                    if !rows.is_empty() {
                        ctx.publish(rows).await?;
                    }
                    return Ok(());
                }
                Ok(_) => PluginError::Invalid,
                Err(error @ pansou_net::Error::Http(_)) => error.into(),
                Err(error) => return Err(error.into()),
            };
            if attempt == 2 {
                return Err(error);
            }
            sleep(Duration::from_millis(200 << attempt)).await;
        }
        Err(PluginError::Invalid)
    };
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
        result = timeout_at(deadline, run) => result.map_err(|_| PluginError::Timeout)?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AsyncPlugin, IkanTv, Meitizy, common::test_context};
    use axum::{
        Json, Router,
        body::Bytes,
        http::{HeaderMap, Method, StatusCode, Uri},
        routing::any,
    };
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn get_and_post_replay_go_results_after_retries() -> Result<(), Box<dyn std::error::Error>>
    {
        for (name, raw) in [
            (
                "ikantv",
                include_str!("../../../../tests/fixtures/ikantv_go.json"),
            ),
            (
                "meitizy",
                include_str!("../../../../tests/fixtures/meitizy_go.json"),
            ),
        ] {
            let fixture: Value = serde_json::from_str(raw)?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = format!("http://{}/search", listener.local_addr()?);
            let attempts = Arc::new(AtomicUsize::new(0));
            let state = (attempts.clone(), fixture["response"].clone());
            let app = Router::new().route(
                "/search",
                any(
                    move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                        let (count, response) = state.clone();
                        async move {
                            assert_eq!(headers["accept"], "application/json, text/plain, */*");
                            if name == "ikantv" {
                                assert_eq!(method, Method::GET);
                                assert_eq!(
                                    uri.query(),
                                    Some("kw=Cat+%E7%8B%97&limit=50&title_en=A+%26+B")
                                );
                                assert_eq!(headers["referer"], "https://api.naspt.vip/");
                                assert!(!headers.contains_key("origin"));
                            } else {
                                assert_eq!(method, Method::POST);
                                assert_eq!(headers["content-type"], "application/json");
                                assert_eq!(headers["referer"], "https://video.451024.xyz/");
                                assert_eq!(headers["origin"], "https://video.451024.xyz");
                                assert_eq!(
                                    serde_json::from_slice::<Value>(&body).ok(),
                                    Some(json!({"title":"Cat 狗","page":1,"size":10}))
                                );
                            }
                            match count.fetch_add(1, Ordering::SeqCst) {
                                0 => (StatusCode::BAD_GATEWAY, Json(Value::Null)),
                                1 => (StatusCode::NO_CONTENT, Json(Value::Null)),
                                2 => (StatusCode::OK, Json(response)),
                                3 => (StatusCode::OK, Json(json!({"code":0,"data":null}))),
                                4 => (StatusCode::OK, Json(json!({"error":"invalid"}))),
                                _ => (StatusCode::SERVICE_UNAVAILABLE, Json(Value::Null)),
                            }
                        }
                    },
                ),
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let (mut ctx, mut messages) = test_context(name)?;
            Arc::make_mut(&mut ctx.ext).insert("title_en".into(), json!("  A & B  "));
            let run = || async {
                match name {
                    "ikantv" => IkanTv::run(&ctx, "Cat 狗", &endpoint).await,
                    _ => Meitizy::run(&ctx, "Cat 狗", &endpoint).await,
                }
            };
            run().await?;
            let (_, results) = messages.try_recv()?;
            crate::common::compare_fixture(results, fixture["results"].clone())?;
            run().await?;
            assert!(run().await.is_err());
            assert_eq!(attempts.load(Ordering::SeqCst), 5);
            assert!(run().await.is_err());
            assert_eq!(attempts.load(Ordering::SeqCst), 8);
            assert!(messages.try_recv().is_err());
            assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
            ctx.cancel.cancel();
            assert!(matches!(run().await, Err(PluginError::Cancelled)));
            assert_eq!(attempts.load(Ordering::SeqCst), 8);
            server.abort();
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_search_skips_network() -> Result<(), PluginError> {
        let (ctx, _messages) = test_context("cancelled")?;
        ctx.cancel.cancel();
        for plugin in [&IkanTv as &dyn AsyncPlugin, &Meitizy] {
            assert!(matches!(
                plugin.search(&ctx, "fixture").await,
                Err(PluginError::Cancelled)
            ));
        }
        Ok(())
    }
}
