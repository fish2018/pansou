use crate::common::{AsyncPlugin, PluginError, SearchContext};
use async_trait::async_trait;
use lol_html::{HtmlRewriter, MemorySettings, Settings, element, end_tag, text};
use pansou_core::{Link, MediaTagBudget, Record, cut_title, parse_link, telegram_links_with_tags};
use regex::Regex;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::LazyLock,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

pub struct Telegram {
    pub channel: String,
    pub max_bytes: usize,
}

impl Telegram {
    pub fn channel_url(channel: &str) -> Result<Url, PluginError> {
        if channel.is_empty() {
            return Ok(Url::parse("https://t.me/")?);
        }
        let mut url = Url::parse("https://t.me/s/")?;
        url.path_segments_mut()
            .map_err(|_| PluginError::Invalid)?
            .pop_if_empty()
            .push(channel);
        Ok(url)
    }
}

#[async_trait]
impl AsyncPlugin for Telegram {
    fn name(&self) -> &str {
        &self.channel
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let mut url = Self::channel_url(&self.channel)?;
        url.query_pairs_mut().append_pair("q", keyword);
        let rows = {
            let body = ctx
                .http
                .get_with_proxy_dns(url, self.max_bytes, &ctx.batch_data.tg_reachability)
                .await?;
            parse_with_tags(
                body.bytes.chunks(8192),
                &self.channel,
                ctx.tag_budget().as_deref_mut(),
            )?
        };
        ctx.publish(rows).await
    }
}

#[derive(Default)]
struct Message {
    post: String,
    datetime: String,
    text: String,
    anchors: Vec<(String, String)>,
    inline_anchors: Vec<(usize, usize)>,
    images: Vec<String>,
}

impl Message {
    fn links(
        &self,
        text: &str,
        title: &str,
        budget: Option<&mut MediaTagBudget>,
        topics: &[String],
    ) -> Vec<Link> {
        // Telegram may display a short label instead of the share URL. Restore
        // those URLs at their original positions only for title attribution.
        let mut expanded = String::new();
        let mut start = 0;
        for &(offset, index) in &self.inline_anchors {
            let (href, label) = &self.anchors[index];
            if offset < start || label == href || parse_link(href, "").is_none() {
                continue;
            }
            let prefix = &self.text[start..offset];
            expanded.push_str(&html_escape::decode_html_entities(prefix));
            // Some digests make the actual title a hyperlink on a line of its own.
            if prefix
                .rsplit('\n')
                .next()
                .is_none_or(|line| line.trim().is_empty())
                && !label.contains("://")
                && !label.starts_with("点击")
            {
                expanded.push_str(&html_escape::decode_html_entities(label));
            }
            expanded.push(' ');
            expanded.push_str(href);
            expanded.push(' ');
            start = if self.text[offset..].starts_with(label) {
                offset + label.len()
            } else {
                offset
            };
        }
        if expanded.is_empty() {
            return telegram_links_with_tags(text, &self.anchors, title, budget, topics);
        }
        expanded.push_str(&html_escape::decode_html_entities(&self.text[start..]));
        telegram_links_with_tags(&expanded, &self.anchors, title, budget, topics)
    }
}

fn decode(s: &str) -> String {
    html_escape::decode_html_entities(s).into_owned()
}

fn title(text: &str) -> String {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^📅?\s*(?:\d{1,4}年)?\d{1,2}月\d{1,2}日$|^📅?\s*\d{1,4}[-/.]\d{1,2}[-/.]\d{1,2}$",
        )
        .unwrap_or_else(|e| panic!("{e}"))
    });
    for line in text.lines().map(str::trim) {
        if line.is_empty()
            || DATE.is_match(line)
            || line.starts_with('#')
            || [
                "简介：",
                "类型：",
                "分享：",
                "网盘：",
                "描述：",
                "更多资源：",
            ]
            .iter()
            .any(|p| line.starts_with(p))
        {
            continue;
        }
        return cut_title(line.strip_prefix("名称：").unwrap_or(line))
            .chars()
            .take(512)
            .collect();
    }
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(512)
        .collect()
}

#[cfg(test)]
fn parse<'a>(
    chunks: impl Iterator<Item = &'a [u8]>,
    channel: &str,
) -> Result<Vec<Record>, PluginError> {
    parse_with_tags(chunks, channel, None)
}

fn parse_with_tags<'a>(
    chunks: impl Iterator<Item = &'a [u8]>,
    channel: &str,
    mut budget: Option<&mut MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    let messages = RefCell::new(Vec::<Message>::new());
    let add_anchor = |href: Option<String>, inline: bool| -> lol_html::HandlerResult {
        if let Some(m) = messages.borrow_mut().last_mut() {
            if m.anchors.len() >= 512 {
                return Err("too many anchors".into());
            }
            if inline {
                m.inline_anchors.push((m.text.len(), m.anchors.len()));
            }
            m.anchors
                .push((decode(&href.unwrap_or_default()), String::new()));
        }
        Ok(())
    };
    let mut empty = false;
    let open_messages = Rc::new(Cell::new(0usize));
    let settings = Settings::new()
        .with_memory_settings(MemorySettings::new().with_max_allowed_memory_usage(512 << 10))
        .append_element_content_handler(element!(".tme_no_messages_found", |_| {
            empty = true;
            Ok(())
        }))
        .append_element_content_handler(element!(
            ".tgme_widget_message_wrap .tgme_widget_message",
            |el| {
                let mut all = messages.borrow_mut();
                if all.len() >= 128 {
                    return Err("too many messages".into());
                }
                all.push(Message {
                    post: el.get_attribute("data-post").unwrap_or_default(),
                    ..Default::default()
                });
                open_messages.set(open_messages.get() + 1);
                let pending = open_messages.clone();
                el.on_end_tag(end_tag!(move |_| {
                    pending.set(pending.get() - 1);
                    Ok(())
                }))
            }
        ))
        .append_element_content_handler(element!(".tgme_widget_message_date time", |el| {
            if let Some(m) = messages.borrow_mut().last_mut() {
                m.datetime = el.get_attribute("datetime").unwrap_or_default();
            }
            Ok(())
        }))
        .append_element_content_handler(text!(".tgme_widget_message_text", |chunk| {
            if let Some(m) = messages.borrow_mut().last_mut() {
                m.text.push_str(chunk.as_str());
                if m.text.len() > 128 << 10 {
                    return Err("message too large".into());
                }
            }
            Ok(())
        }))
        .append_element_content_handler(element!(".tgme_widget_message_text br", |_| {
            if let Some(m) = messages.borrow_mut().last_mut() {
                m.text.push('\n');
            }
            Ok(())
        }))
        .append_element_content_handler(element!(".tgme_widget_message_text a", |el| {
            add_anchor(el.get_attribute("href"), true)
        }))
        .append_element_content_handler(element!(".tgme_widget_message_inline_keyboard a", |el| {
            add_anchor(el.get_attribute("href"), false)
        }))
        .append_element_content_handler(text!(
            ".tgme_widget_message_text a, .tgme_widget_message_inline_keyboard a",
            |chunk| {
                if let Some((_, label)) = messages
                    .borrow_mut()
                    .last_mut()
                    .and_then(|m| m.anchors.last_mut())
                {
                    label.push_str(chunk.as_str());
                }
                Ok(())
            }
        ))
        .append_element_content_handler(element!(".tgme_widget_message_photo_wrap", |el| {
            let style = el.get_attribute("style").unwrap_or_default();
            if let Some(m) = messages.borrow_mut().last_mut()
                && let Some((_, url)) = style.split_once("url(")
                && let Some((url, _)) = url.split_once(')')
                && m.images.len() < 16
            {
                m.images.push(decode(url.trim_matches(['\'', '"'])));
            }
            Ok(())
        }));
    let mut parser = HtmlRewriter::new(settings, |_: &[u8]| {});
    for chunk in chunks {
        parser.write(chunk).map_err(|_| PluginError::Invalid)?;
    }
    parser.end().map_err(|_| PluginError::Invalid)?;
    if open_messages.get() != 0 {
        return Err(PluginError::Invalid);
    }
    let mut recognized = false;
    let mut rows = Vec::new();
    for m in messages.into_inner() {
        let Some((_, id)) = m.post.split_once('/') else {
            continue;
        };
        if id.is_empty() || id.contains('/') {
            continue;
        }
        let Ok(date) = OffsetDateTime::parse(&m.datetime, &Rfc3339) else {
            continue;
        };
        recognized = true;
        let text = decode(&m.text);
        let title = title(&text);
        let tags: Vec<_> = m
            .anchors
            .iter()
            .filter(|(_, s)| s.starts_with('#'))
            .map(|(_, s)| decode(s.trim_start_matches('#')))
            .collect();
        let links = m.links(
            &text,
            &title,
            budget.as_deref_mut().filter(|budget| budget.available()),
            &tags,
        );
        if links.is_empty() {
            continue;
        }
        rows.push(Record {
            message_id: id.to_owned(),
            unique_id: format!("{channel}_{id}"),
            channel: channel.to_owned(),
            datetime: date
                .to_utc()
                .format(&Rfc3339)
                .map_err(|_| PluginError::Invalid)?,
            title,
            content: text.replace('\n', ""),
            links,
            tags,
            images: m.images,
        });
    }
    if !recognized && !empty {
        return Err(PluginError::Invalid);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pansou_core::{SearchRequest, view};

    #[test]
    fn digest_search_keeps_only_the_matching_work_and_its_mirrors() -> Result<(), PluginError> {
        let html = r#"<div class="tgme_widget_message_wrap"><div class="tgme_widget_message" data-post="demo/2">
            <div class="tgme_widget_message_text">国剧「谷雨」4K<br/>
            夸：<a href="https://pan.quark.cn/s/one">https://pan.quark.cn/s/one</a><br/>
            度https://pan.baidu.com/s/one?pwd=1111<br/><br/>
            国剧「嫁金钗」4K<br/>夸：<a href="https://pan.quark.cn/s/two">点击查看</a><br/>
            度：https://pan.baidu.com/s/two?pwd=2222<br/>🔑 提取码：2222<br/>
            迅：https://pan.xunlei.com/s/two<br/>
            <a href="https://pan.quark.cn/s/three">国剧「小城良方」</a></div>
            <a class="tgme_widget_message_date"><time datetime="2026-01-01T00:00:00Z"></time></a></div></div>"#;
        let rows = parse(html.as_bytes().chunks(7), "demo")?;
        assert_eq!(rows[0].links.len(), 6);
        assert!(
            rows[0]
                .links
                .iter()
                .any(|link| link.url.ends_with("/three") && link.work_title == "国剧「小城良方」")
        );
        let request = SearchRequest {
            kw: "嫁金钗".into(),
            res: "all".into(),
            ..Default::default()
        };
        let result = view(&request, rows, Default::default());
        assert_eq!(result.results[0].title, "国剧「嫁金钗」4K");
        assert_eq!(result.results[0].links.len(), 3);
        for kind in ["quark", "baidu", "xunlei"] {
            let links = &result.merged_by_type[kind];
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].note, "国剧「嫁金钗」4K");
            assert!(links[0].url.contains("/two"));
        }
        assert_eq!(result.merged_by_type["baidu"][0].password, "2222");
        Ok(())
    }

    #[test]
    fn rejects_incomplete_messages_and_distinguishes_empty_pages() -> Result<(), PluginError> {
        let empty = br#"<div class="tme_no_messages_found">No results</div>"#;
        assert!(parse(empty.chunks(2), "demo")?.is_empty());
        assert!(parse(b"<html>error</html>".chunks(1), "demo").is_err());
        let message = br#"<div class="tgme_widget_message_wrap"><div class="tgme_widget_message" data-post="demo/1">
            <div class="tgme_widget_message_text">https://pan.quark.cn/s/abc</div>
            <a class="tgme_widget_message_date"><time datetime="2024-01-01T00:00:00Z"></time></a></div></div>"#;
        assert_eq!(parse(message.chunks(2), "demo")?.len(), 1);
        let truncated = &message[..message.len() - 12];
        assert!(parse(message.chunks(2).chain(truncated.chunks(5)), "demo").is_err());
        Ok(())
    }

    #[test]
    fn frozen_pages() -> Result<(), PluginError> {
        for (name, html, count, codes) in [
            (
                "shareAliyun",
                include_bytes!("../../../../tests/fixtures/tg_channel_shareAliyun_real.html")
                    .as_slice(),
                20,
                0,
            ),
            // Go 221665fb reports 502/19. Flattening <br> appends the next row's index
            // to 235 URLs, and message-wide fallback assigns four unrelated codes.
            (
                "leoziyuan",
                include_bytes!("../../../../tests/fixtures/tg_channel_leoziyuan_with_codes.html")
                    .as_slice(),
                267,
                15,
            ),
        ] {
            let rows = parse(html.chunks(8192), name)?;
            assert_eq!(rows.len(), 20);
            assert_eq!(rows.iter().map(|r| r.links.len()).sum::<usize>(), count);
            assert_eq!(
                rows.iter()
                    .flat_map(|r| &r.links)
                    .filter(|l| !l.password.is_empty())
                    .count(),
                codes
            );
            if name == "shareAliyun" {
                assert_eq!(rows[0].unique_id, "shareAliyun_45740");
                assert_eq!(rows[0].title, "骄阳伴我(2023) S01E01-E05 4K");
                assert_eq!(
                    rows.iter()
                        .filter(|r| r.links[0].url.contains("aliyundrive.com"))
                        .count(),
                    16
                );
            } else {
                let mirrors = rows
                    .iter()
                    .find(|row| row.message_id == "3069722")
                    .ok_or(PluginError::Invalid)?;
                assert!(
                    mirrors
                        .links
                        .iter()
                        .all(|link| link.work_title == mirrors.title)
                );
                let digest = rows
                    .iter()
                    .find(|row| row.message_id == "3084112")
                    .ok_or(PluginError::Invalid)?;
                assert_eq!(digest.links.len(), 64);
                let request = SearchRequest {
                    kw: "耘荒记".into(),
                    ..Default::default()
                };
                let result = view(&request, vec![digest.clone()], Default::default());
                assert_eq!(result.total, 1);
                assert!(
                    result
                        .merged_by_type
                        .values()
                        .flatten()
                        .all(|l| l.note.contains("140集"))
                );
            }
            assert_eq!(parse(html.chunks(1), name)?, rows);
            let mut seed = 0x221665fb_u32;
            let mut rest = html;
            let chunks = std::iter::from_fn(|| {
                if rest.is_empty() {
                    return None;
                }
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let (chunk, tail) = rest.split_at((1 + seed as usize % 4096).min(rest.len()));
                rest = tail;
                Some(chunk)
            });
            assert_eq!(parse(chunks, name)?, rows);
        }
        Ok(())
    }
}
