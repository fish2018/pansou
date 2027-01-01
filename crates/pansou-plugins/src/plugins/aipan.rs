use crate::common::{
    AsyncPlugin, PluginError, SearchContext, bounded_list, html::clean, matches_keywords,
};
use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use pansou_core::{Record, parse_link};
use serde::Deserialize;
use std::{collections::HashSet, time::Duration};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

pub struct Aipan {
    pub base: String,
}
impl Default for Aipan {
    fn default() -> Self {
        Self {
            base: "https://www.aipan.me".to_owned(),
        }
    }
}

#[derive(Deserialize)]
struct List {
    movies: Vec<Movie>,
}
#[derive(Deserialize)]
struct Movie {
    id: String,
    title: String,
    #[serde(default)]
    cover: String,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Detail {
    title: String,
    aka: String,
    year: Option<u32>,
    poster_url: String,
    synopsis: String,
    region: String,
    #[serde(deserialize_with = "bounded_list")]
    genres: Vec<String>,
    #[serde(deserialize_with = "bounded_list")]
    directors: Vec<String>,
    #[serde(deserialize_with = "bounded_list")]
    actors: Vec<String>,
    language: String,
    release_label: String,
    imdb_rating: Option<f64>,
    #[serde(deserialize_with = "bounded_list")]
    pan_links: Vec<Resource>,
    #[serde(deserialize_with = "bounded_list")]
    resources: Vec<Resource>,
}
#[derive(Deserialize)]
struct Resource {
    url: String,
    #[serde(default, alias = "title")]
    name: String,
    #[serde(default, rename = "sizeLabel")]
    size: String,
}

impl Detail {
    fn content(&self) -> String {
        let mut parts = Vec::new();
        let names = self
            .resources
            .iter()
            .filter(|r| !r.name.is_empty())
            .map(|r| {
                if r.size.is_empty() {
                    clean(&r.name)
                } else {
                    format!("{} [{}]", clean(&r.name), clean(&r.size))
                }
            })
            .collect::<Vec<_>>();
        for (key, value) in [
            ("别名：", clean(&self.aka)),
            (
                "年份：",
                self.year
                    .filter(|&year| year > 0)
                    .map(|year| year.to_string())
                    .unwrap_or_default(),
            ),
            ("上映：", clean(&self.release_label)),
            ("地区：", clean(&self.region)),
            ("类型：", self.genres.join(", ")),
            ("导演：", self.directors.join(" / ")),
            ("主演：", self.actors.join(" / ")),
            ("语言：", clean(&self.language)),
            (
                "评分：",
                self.imdb_rating
                    .filter(|&score| score > 0.0)
                    .map(|score| format!("{score:.1}"))
                    .unwrap_or_default(),
            ),
            ("", clean(&self.synopsis)),
            ("资源：", names.join("；")),
        ] {
            if !value.is_empty() {
                parts.push(format!("{key}{value}"));
            }
        }
        parts.join(" | ")
    }
    fn record(
        self,
        movie: Movie,
        mut budget: Option<&mut pansou_core::MediaTagBudget>,
    ) -> Result<Option<Record>, PluginError> {
        let title = clean(if self.title.trim().is_empty() {
            &movie.title
        } else {
            &self.title
        });
        if title.len() > 2048 {
            return Err(PluginError::Invalid);
        }
        let mut links = Vec::new();
        let mut evidence = crate::common::media_tags::LinkEvidence::default();
        let mut seen = HashSet::new();
        for item in self.pan_links.iter().chain(&self.resources) {
            let Some(mut link) = parse_link(&item.url.replace("&amp;", "&"), &item.name) else {
                continue;
            };
            if let Some(budget) = &mut budget {
                evidence.observe(&link.url, &link.password, budget.read(&item.name, 512));
            }
            if seen.insert((link.url.clone(), link.password.clone())) {
                link.work_title = title.clone();
                links.push(link);
                if links.len() >= 64 {
                    break;
                }
            }
        }
        if links.is_empty() {
            return Ok(None);
        }
        if let Some(budget) = budget {
            let fallback = (links.len() == 1)
                .then(|| budget.read(&title, 512))
                .flatten();
            evidence.apply(&mut links, fallback);
        }
        let content = self.content();
        let cover = if self.poster_url.is_empty() {
            movie.cover
        } else {
            self.poster_url
        };
        let mut tags = vec!["爱盼".to_owned()];
        tags.extend(self.genres);
        tags.push(self.region);
        if let Some(year) = self.year.filter(|&year| year > 0) {
            tags.push(year.to_string());
        }
        tags.push(self.language);
        let mut unique = HashSet::new();
        tags.retain(|s| !s.is_empty() && unique.insert(s.clone()));
        let id = format!("aipan-{}", movie.id);
        Ok(Some(Record {
            message_id: id.clone(),
            unique_id: id,
            channel: String::new(),
            datetime: OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .map_err(|_| PluginError::Invalid)?,
            title,
            content,
            links,
            tags,
            images: (!cover.is_empty()).then_some(cover).into_iter().collect(),
        }))
    }
}

impl Aipan {
    async fn detail(
        &self,
        ctx: &SearchContext,
        movie: Movie,
    ) -> Result<Option<Record>, PluginError> {
        let mut url = Url::parse(&format!("{}/api/movies/detail", self.base))?;
        url.path_segments_mut()
            .map_err(|_| PluginError::Invalid)?
            .push(&movie.id);
        let referer = format!("{}/movie/{}", self.base, movie.id);
        let body = ctx.http.get(url, Some(&referer), 8 << 20).await?;
        serde_json::from_slice::<Detail>(&body.bytes)?
            .record(movie, ctx.tag_budget().as_deref_mut())
    }
}

#[async_trait]
impl AsyncPlugin for Aipan {
    fn name(&self) -> &str {
        "aipan"
    }
    fn priority(&self) -> u8 {
        2
    }
    fn cache_version(&self) -> &str {
        "2"
    }
    fn skip_service_filter(&self) -> bool {
        true
    }
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            return Ok(());
        }
        let mut url = Url::parse(&format!("{}/api/movies/search", self.base))?;
        url.query_pairs_mut().append_pair("q", keyword);
        let list: List = {
            let referer = format!("{}/", self.base);
            let body = ctx
                .get_with_retry(Duration::from_secs(4), || {
                    ctx.http.get(url.clone(), Some(&referer), 8 << 20)
                })
                .await?;
            serde_json::from_slice(&body.bytes)?
        };
        let mut ids = HashSet::new();
        let movies = list
            .movies
            .into_iter()
            .map(|mut movie| {
                movie.id = movie.id.trim().to_owned();
                movie
            })
            .filter(|movie| {
                !movie.id.is_empty()
                    && !movie.title.trim().is_empty()
                    && ids.insert(movie.id.clone())
            })
            .take(12);
        let mut details = stream::iter(movies)
            .map(|m| self.detail(ctx, m))
            .buffer_unordered(6);
        let keyword = keyword.to_lowercase();
        let mut error = None;
        while let Some(result) = details.next().await {
            match result {
                Ok(Some(row)) if matches_keywords(&row, &keyword) => ctx.publish(vec![row]).await?,
                Err(e) if e.stops_details(true) => return Err(e),
                Err(e) => error = Some(e),
                _ => (),
            }
        }
        error.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        routing::get,
    };
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn retry_list_then_match_alias_and_year_once() -> anyhow::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/api/movies/search",
                get(move |uri: Uri| {
                    assert_eq!(uri.query(), Some("q=immortal+2025"));
                    let attempt = calls.fetch_add(1, Ordering::Relaxed);
                    async move {
                        if attempt == 0 {
                            return (StatusCode::BAD_GATEWAY, Json(json!({})));
                        }
                        let list = json!({"movies":[
                            {"id":" 1 ","title":"凡人修仙传"},
                            {"id":"1","title":"凡人修仙传"},
                            {"id":"2","title":"其他"}
                        ]});
                        (StatusCode::OK, Json(list))
                    }
                }),
            )
            .route(
                "/api/movies/detail/1",
                get(|| async {
                    Json(json!({
                        "aka":"The Immortal Ascension", "year":2025, "actors":null,
                        "panLinks":null, "resources":[{"url":"https://pan.quark.cn/s/example"}]
                    }))
                }),
            )
            .route(
                "/api/movies/detail/2",
                get(|| async {
                    Json(json!({
                        "year":2025, "panLinks":[{"url":"https://pan.quark.cn/s/other"}]
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let plugin = Aipan {
            base: format!("http://{}", listener.local_addr()?),
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context(plugin.name())?;
        plugin.search(&ctx, " immortal 2025 ").await?;
        assert!(plugin.skip_service_filter());
        let rows = messages.try_recv()?.1;
        assert_eq!(rows[0].unique_id, "aipan-1");
        assert_eq!(rows[0].title, "凡人修仙传");
        assert_eq!(rows[0].links.len(), 1);
        assert!(messages.try_recv().is_err());
        assert_eq!(ctx.http.limits().started_attempts(), 4);
        assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn rate_limited_search_is_not_retried() -> anyhow::Result<()> {
        let app = Router::new().route(
            "/api/movies/search",
            get(|| async { StatusCode::TOO_MANY_REQUESTS }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let plugin = Aipan {
            base: format!("http://{}", listener.local_addr()?),
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (ctx, mut messages) = crate::common::test_context(plugin.name())?;
        plugin.search(&ctx, "  ").await?;
        assert!(matches!(
            plugin.search(&ctx, "demo").await,
            Err(PluginError::RateLimited)
        ));
        assert!(messages.try_recv().is_err());
        assert_eq!(ctx.http.limits().started_attempts(), 1);
        server.abort();
        Ok(())
    }
}
