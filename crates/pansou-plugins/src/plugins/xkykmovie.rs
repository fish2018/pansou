use crate::common::{AsyncPlugin, PluginError, SearchContext, ZERO_TIME, feed, utc_datetime};
use async_trait::async_trait;
use pansou_core::{Link, MediaEvidence, MediaTagBudget, Record};
use regex::Regex;
use serde::Deserialize;
use std::{collections::HashSet, sync::LazyLock, sync::atomic::Ordering};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

const BASE: &str = "https://xkykmovie.com/";

#[derive(Deserialize)]
struct Response {
    code: i32,
    #[serde(deserialize_with = "crate::common::bounded_list")]
    list: Vec<Movie>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Movie {
    vod_id: String,
    vod_name: String,
    type_name: String,
    vod_time: String,
    vod_remarks: String,
    vod_play_url: String,
    vod_pic: String,
    vod_actor: String,
    vod_content: String,
    vod_year: String,
    vod_area: String,
    vod_score: String,
}

// MacCMS embeds push:// links among player labels, episode separators (#)
// and source separators ($$$). Only the share URL belongs in the result.
fn shares(
    play_url: &str,
    tags: Option<(&mut MediaTagBudget, &str, &str)>,
) -> Result<Vec<Link>, PluginError> {
    static SHARE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"https?://((?:pan\.quark\.cn|drive\.uc\.cn)/s/[0-9a-zA-Z]+)")
            .unwrap_or_else(|e| panic!("{e}"))
    });
    let mut seen = HashSet::new();
    let mut links = Vec::new();
    for capture in SHARE.captures_iter(play_url) {
        let (_, [share]) = capture.extract();
        if !seen.insert(share) {
            continue;
        }
        if links.len() >= 256 {
            return Err(PluginError::Budget);
        }
        let kind = if share.starts_with("pan.quark.cn/") {
            "quark"
        } else {
            "uc"
        };
        links.push(Link {
            kind: kind.into(),
            url: format!("https://{share}"),
            ..Default::default()
        });
    }
    links.sort_by_key(|link| link.kind == "uc");
    if let Some((budget, title, remarks)) = tags {
        let mut evidence = crate::common::media_tags::LinkEvidence::default();
        let mut remainder = play_url;
        let mut shared = MediaEvidence::default();
        let mut structured = true;
        for matched in SHARE.find_iter(play_url) {
            let offset = matched.start() - (play_url.len() - remainder.len());
            let prefix = &remainder[..offset];
            let label = prefix.rsplit_once("$$$").map_or(prefix, |(_, tail)| tail);
            let label = label.rsplit_once('#').map_or(label, |(_, tail)| tail);
            let label = label
                .strip_suffix("$push://")
                .or_else(|| label.strip_suffix('$'));
            structured &= label.is_some_and(|label| !label.contains(['?', '&', '/', '$']));
            remainder = &play_url[matched.end()..];
            if let Some(label) = label.filter(|_| structured) {
                let host = matched
                    .as_str()
                    .split_once("://")
                    .map_or("", |(_, host)| host);
                let local = budget.read(label, 512);
                if let Some(local) = local {
                    shared = shared.combine(local);
                }
                evidence.observe(&format!("https://{host}"), "", local);
            }
        }
        let remarks = budget.read(remarks, 64).unwrap_or_default();
        let title = budget.read(title, 512).unwrap_or_default().combine(remarks);
        let fallback = if links.len() == 1 || (structured && shared.tags().is_empty()) {
            Some(title)
        } else {
            None
        };
        if structured {
            evidence.apply(&mut links, fallback);
        }
    }
    Ok(links)
}

impl Movie {
    fn content(&self) -> Result<String, PluginError> {
        let mut meta = [
            self.type_name.trim(),
            self.vod_year.trim(),
            self.vod_area.trim(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
        let score = self.vod_score.trim();
        if !matches!(score, "" | "0" | "0.0") {
            if !meta.is_empty() {
                meta.push_str(" | ");
            }
            meta.push_str("评分 ");
            meta.push_str(score);
        }
        let mut parts = Vec::new();
        if !meta.is_empty() {
            parts.push(meta);
        }
        let actor = self.vod_actor.trim();
        if !actor.is_empty() {
            parts.push(actor.to_owned());
        }
        let intro = self.vod_content.trim();
        if !intro.is_empty() {
            parts.push(match intro.char_indices().nth(200) {
                Some((end, _)) => format!("{}...", &intro[..end]),
                None => intro.to_owned(),
            });
        }
        let id = self.vod_id.trim();
        if !id.is_empty() {
            let mut detail = Url::parse(BASE)?;
            detail
                .path_segments_mut()
                .map_err(|_| PluginError::Invalid)?
                .extend(["movie", id]);
            parts.push(format!("详情: {detail}"));
        }
        Ok(parts.join("\n"))
    }

    fn into_record(
        self,
        remaining: usize,
        budget: Option<&mut MediaTagBudget>,
    ) -> Result<Option<Record>, PluginError> {
        let mut links = shares(
            &self.vod_play_url,
            budget.map(|budget| (budget, self.vod_name.trim(), self.vod_remarks.trim())),
        )?;
        let Some(first) = links.first() else {
            return Ok(None);
        };
        let id = self.vod_id.trim();
        let id = if id.is_empty() { &first.url } else { id };
        let unique_id = format!("xkykmovie-{id}");
        let work = self.vod_name.trim();
        if work.len().saturating_mul(links.len()) > remaining {
            return Err(PluginError::Budget);
        }
        let remarks = self.vod_remarks.trim();
        let title = if work.is_empty() {
            remarks.to_owned()
        } else if !remarks.is_empty() && !work.contains(remarks) {
            format!("{work} [{remarks}]")
        } else {
            work.to_owned()
        };
        let mut datetime = utc_datetime(&self.vod_time);
        if datetime == ZERO_TIME {
            datetime = OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .map_err(|_| PluginError::Invalid)?;
        }
        for link in &mut links {
            work.clone_into(&mut link.work_title);
            link.datetime.clone_from(&datetime);
        }
        let category = self.type_name.trim();
        let cover = self.vod_pic.trim();
        let mut row = Record {
            unique_id,
            title,
            datetime,
            content: self.content()?,
            links,
            ..Default::default()
        };
        if !category.is_empty() {
            row.tags.push(category.to_owned());
        }
        if Url::parse(cover)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        {
            row.images.push(cover.to_owned());
        }
        Ok(Some(row))
    }
}

fn decode(
    bytes: &[u8],
    mut remaining: usize,
    mut budget: Option<&mut MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    let response: Response = serde_json::from_slice(bytes)?;
    if response.code != 1 {
        return Err(PluginError::Invalid);
    }
    let mut rows = Vec::new();
    for movie in response.list {
        if let Some(row) = movie.into_record(remaining, budget.as_deref_mut())? {
            remaining = remaining
                .checked_sub(row.payload_bytes())
                .ok_or(PluginError::Budget)?;
            rows.push(row);
        }
    }
    Ok(rows)
}

pub struct XkykMovie;

#[async_trait]
impl AsyncPlugin for XkykMovie {
    fn name(&self) -> &str {
        "xkykmovie"
    }

    fn priority(&self) -> u8 {
        2
    }

    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            return Ok(());
        }
        let body = feed::get_json(
            ctx,
            BASE,
            "api/maccms",
            &[("ac", "detail"), ("wd", keyword)],
        )
        .await?;
        let rows = decode(
            &body.bytes,
            ctx.remaining_bytes.load(Ordering::Relaxed),
            ctx.tag_budget().as_deref_mut(),
        )?;
        drop(body);
        if !rows.is_empty() {
            ctx.publish(rows).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_both_drives_once_and_skips_streams() -> Result<(), PluginError> {
        let raw = r#"{"code":1,"list":[{
            "vod_id":"uuid-1", "vod_name":" 肖申克的救赎 ", "type_name":"电影",
            "vod_time":"2026-10-29 09:08:51", "vod_remarks":"1994 / 4K超清",
            "vod_play_url":"正片$push://https://drive.uc.cn/s/def987$$$正片$push://https://pan.quark.cn/s/abc123#备用$push://http://pan.quark.cn/s/abc123",
            "vod_pic":"https://example.org/poster.jpg", "vod_actor":"蒂姆·罗宾斯 / 摩根·弗里曼",
            "vod_year":"1994", "vod_area":"美国", "vod_score":"9.7"
        },{"vod_play_url":"正片$https://example.org/movie.m3u8"}]}"#;
        MediaTagBudget::warm_up();
        let rows = decode(
            raw.as_bytes(),
            1 << 20,
            Some(&mut MediaTagBudget::default()),
        )?;
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.unique_id, "xkykmovie-uuid-1");
        assert_eq!(row.title, "肖申克的救赎 [1994 / 4K超清]");
        assert_eq!(row.datetime, "2026-10-29T09:08:51Z");
        assert_eq!(row.tags, ["电影"]);
        assert_eq!(row.images, ["https://example.org/poster.jpg"]);
        assert_eq!(
            row.content,
            "电影 | 1994 | 美国 | 评分 9.7\n蒂姆·罗宾斯 / 摩根·弗里曼\n详情: https://xkykmovie.com/movie/uuid-1"
        );
        assert_eq!(row.links.len(), 2);
        assert_eq!(row.links[0].url, "https://pan.quark.cn/s/abc123");
        assert_eq!(row.links[1].url, "https://drive.uc.cn/s/def987");
        for link in &row.links {
            assert_eq!(link.media_tags.names().collect::<Vec<_>>(), ["4K"]);
            assert_eq!(link.work_title, "肖申克的救赎");
            assert_eq!(link.datetime, row.datetime);
        }
        assert!(matches!(
            decode(raw.as_bytes(), 1, None),
            Err(PluginError::Budget)
        ));
        assert!(decode(br#"{"code":0,"list":[]}"#, 1024, None).is_err());
        Ok(())
    }
}
