use crate::common::{AsyncPlugin, PluginError, SearchContext};
use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use pansou_core::{Record, parse_link};
use serde::Deserialize;
use std::collections::HashSet;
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
    genres: Vec<String>,
    directors: Vec<String>,
    actors: Vec<String>,
    language: String,
    release_label: String,
    imdb_rating: Option<f64>,
    pan_links: Vec<Resource>,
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

fn clean(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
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
        let title = clean(if self.title.is_empty() {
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
    fn independent_details(&self) -> bool {
        true
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let mut url = Url::parse(&format!("{}/api/movies/search", self.base))?;
        url.query_pairs_mut().append_pair("q", keyword);
        let list: List = {
            let body = ctx
                .http
                .get(url, Some(&format!("{}/", self.base)), 8 << 20)
                .await?;
            serde_json::from_slice(&body.bytes)?
        };
        let mut ids = HashSet::new();
        let movies = list
            .movies
            .into_iter()
            .filter(|m| {
                !m.id.trim().is_empty() && !m.title.trim().is_empty() && ids.insert(m.id.clone())
            })
            .take(12);
        let mut details = stream::iter(movies)
            .map(|m| self.detail(ctx, m))
            .buffer_unordered(6);
        let keyword = keyword.to_lowercase();
        let mut error = None;
        while let Some(result) = details.next().await {
            match result {
                Ok(Some(row)) if row.title.to_lowercase().contains(&keyword) => {
                    ctx.publish(vec![row]).await?
                }
                Err(e) => error = Some(e),
                _ => (),
            }
        }
        if let Some(e) = error {
            return Err(e);
        }
        Ok(())
    }
}
