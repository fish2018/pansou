use crate::{Link, MediaEvidence, MediaTagBudget, restricted_media_scope};
use regex::Regex;
use std::sync::LazyLock;
use url::Url;

static CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:提取码|访问码|密码|取件码|password|pwd|code)\s*[:：=]?\s*([a-z0-9_-]{3,32})",
    )
    .unwrap_or_else(|e| panic!("{e}"))
});
pub(crate) static URLS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)https?://[a-z0-9._~:/?#@!$&*+,;=%-]+|magnet:\?[^\s<>"']+|ed2k://\|file\|[^|]+\|\d+\|[a-f0-9]+\|/?"#).unwrap_or_else(|e|panic!("{e}"))
});

pub fn link_type(url: &Url) -> &'static str {
    match url.scheme() {
        "magnet" => return "magnet",
        "ed2k" => return "ed2k",
        "https" | "http" => (),
        _ => return "others",
    }
    let host = url.host_str().unwrap_or_default();
    match host.strip_prefix("www.").unwrap_or(host) {
        "pan.baidu.com" | "yun.baidu.com" => "baidu",
        "pan.quark.cn" => "quark",
        "alipan.com" | "aliyundrive.com" => "aliyun",
        "guangyapan.com" | "app.guangyapan.com" => "guangya",
        "drive.uc.cn" | "yun.uc.cn" | "uc.cn" => "uc",
        "cloud.189.cn" | "h5.cloud.189.cn" => "tianyi",
        "pan.xunlei.com" => "xunlei",
        "mypikpak.com" => "pikpak",
        "115.com" | "115cdn.com" | "anxia.com" => "115",
        "yun.139.com"
        | "caiyun.139.com"
        | "caiyun.feixin.10086.cn"
        | "cloud.139.com"
        | "pan.139.com" => "mobile",
        "123pan.com" | "123pan.cn" | "123684.com" | "123685.com" | "123865.com" | "123912.com"
        | "123592.com" => "123",
        _ => "others",
    }
}

pub fn fragment_password_115(url: &Url) -> Option<String> {
    let fragment = url.fragment()?;
    let query = fragment
        .split_once('?')
        .map_or(fragment, |(_, query)| query);
    url::form_urlencoded::parse(query.as_bytes())
        .find_map(|(key, value)| (key == "password").then(|| value.into_owned()))
        .filter(|value| !value.is_empty())
}

pub fn parse_link(raw: &str, label: &str) -> Option<Link> {
    let raw = raw.trim().trim_end_matches(['.', ',', ';', ')', '>']);
    let (kind, password) = if raw
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("ed2k://") || s.eq_ignore_ascii_case("magnet:"))
    {
        // File names in ed2k links are not valid HTTP host names.
        let matched = URLS.find(raw)?;
        if matched.as_str() != raw {
            return None;
        }
        let kind = if raw.starts_with(['e', 'E']) {
            "ed2k"
        } else {
            "magnet"
        };
        (kind, String::new())
    } else {
        let url = Url::parse(raw).ok()?;
        let kind = link_type(&url);
        let has_query = |name: &str| {
            url.query_pairs()
                .any(|(key, v)| key == name && !v.is_empty())
        };
        let path = url.path();
        let has_id = |prefix: &str| {
            path.strip_prefix(prefix)
                .is_some_and(|tail| !tail.is_empty() && !tail.starts_with('/'))
        };
        let valid = match kind {
            "others" => false,
            "tianyi" => {
                has_id("/t/")
                    || has_query("code")
                    || url
                        .fragment()
                        .is_some_and(|f| f.starts_with("/t/") && f.len() > 3)
            }
            "baidu" => {
                has_id("/s/")
                    || has_query("surl")
                    || (path == "/share/link" && has_query("shareid") && has_query("uk"))
            }
            "mobile" => match url.host_str()?.trim_start_matches("www.") {
                "yun.139.com" => {
                    path == "/shareweb/"
                        && url.fragment().is_some_and(|f| {
                            f.strip_prefix("/w/i/").is_some_and(|id| {
                                !id.is_empty() && !id.starts_with(['?', '&', '/'])
                            })
                        })
                }
                "caiyun.139.com" => {
                    has_id("/w/i/")
                        || (path == "/m/i" && url.query().is_some_and(|q| !q.is_empty()))
                }
                _ => path != "/",
            },
            _ => has_id("/s/"),
        };
        if !valid {
            return None;
        }
        let password = url
            .query_pairs()
            .find(|(k, v)| {
                !v.is_empty()
                    && (matches!(k.as_ref(), "pwd" | "password" | "passcode" | "accessCode")
                        || (k == "code" && kind != "tianyi"))
            })
            .map(|(_, v)| v.into_owned())
            .or_else(|| {
                (kind == "115")
                    .then(|| fragment_password_115(&url))
                    .flatten()
            })
            .or_else(|| CODE.captures(label).map(|c| c[1].to_owned()))
            .unwrap_or_default();
        (kind, password)
    };
    Some(Link {
        kind: kind.into(),
        url: raw.into(),
        password,
        datetime: "0001-01-01T00:00:00Z".into(),
        work_title: String::new(),
        media_tags: Default::default(),
    })
}

pub fn message_links(text: &str, anchors: &[(String, String)], title: &str) -> Vec<Link> {
    message_links_with_tags(text, anchors, title, None)
}

pub fn message_links_with_tags(
    text: &str,
    anchors: &[(String, String)],
    title: &str,
    budget: Option<&mut MediaTagBudget>,
) -> Vec<Link> {
    collect_message_links(text, anchors, title, false, budget, &[])
}

pub fn telegram_links(text: &str, anchors: &[(String, String)], title: &str) -> Vec<Link> {
    telegram_links_with_tags(text, anchors, title, None, &[])
}

pub fn telegram_links_with_tags(
    text: &str,
    anchors: &[(String, String)],
    title: &str,
    budget: Option<&mut MediaTagBudget>,
    topics: &[String],
) -> Vec<Link> {
    collect_message_links(text, anchors, title, true, budget, topics)
}

pub(crate) fn drive_label(value: &str) -> bool {
    matches!(
        value,
        "夸" | "度"
            | "迅"
            | "百度"
            | "夸克"
            | "迅雷"
            | "天翼"
            | "阿里"
            | "115"
            | "123"
            | "移动"
            | "光鸭"
            | "百度云"
            | "阿里云"
            | "天翼云"
    ) || value.eq_ignore_ascii_case("uc")
        || value.eq_ignore_ascii_case("quark")
}

// A digest can have one heading per group of mirrors, or a title and URL on
// the same line. Only inspect the text since the previous URL.
fn telegram_heading(before: &str) -> Option<&str> {
    for line in before
        .lines()
        .rev()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let value = line.trim_end_matches([':', '：']).trim_end();
        let label = value.trim_start_matches(|c: char| !c.is_alphanumeric());
        let drive = label
            .trim_end_matches("链接")
            .trim_end_matches("网盘")
            .trim_end_matches("云盘")
            .trim_end();
        if label.is_empty()
            || drive_label(drive)
            || matches!(label, "链接" | "地址" | "网盘" | "下载地址")
        {
            continue;
        }
        if line.starts_with('#')
            || [
                "链接",
                "地址",
                "网盘",
                "提取码",
                "密码",
                "访问码",
                "描述",
                "简介",
                "介绍",
                "大小",
                "标签",
                "来自",
                "频道",
                "群组",
                "投稿",
                "版权",
                "主演",
                "导演",
                "类型",
                "更新日期",
            ]
            .iter()
            .any(|prefix| label.starts_with(prefix))
        {
            continue;
        }
        let value = value
            .split_once([':', '：'])
            .filter(|(key, _)| matches!(key.trim(), "名称" | "标题" | "片名"))
            .map_or(value, |(_, name)| name.trim());
        return (!value.is_empty() && value.chars().count() <= 512).then_some(value);
    }
    None
}

struct TelegramEvidence<'a> {
    evidence: Option<MediaEvidence>,
    group: Option<&'a str>,
    conflict: bool,
}

fn collect_message_links<'a>(
    text: &'a str,
    anchors: &[(String, String)],
    title: &str,
    telegram: bool,
    mut budget: Option<&mut MediaTagBudget>,
    topics: &[String],
) -> Vec<Link> {
    let mut links: Vec<Link> = Vec::new();
    let tagging = budget.as_ref().is_some_and(|budget| budget.available());
    if !tagging {
        budget = None;
    }
    let mut declarations = Vec::<Option<TelegramEvidence<'_>>>::new();
    let mut add = |mut link: Link, evidence: Option<TelegramEvidence<'a>>| {
        if link.kind == "baidu"
            && let Ok(mut url) = Url::parse(&link.url)
        {
            let retained: Vec<_> = url
                .query_pairs()
                .filter(|(key, _)| key != "pwd")
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect();
            url.set_query(None);
            if !retained.is_empty() {
                url.query_pairs_mut().extend_pairs(retained);
            }
            link.url = url.into();
        }
        if let Some((index, old)) = links
            .iter_mut()
            .enumerate()
            .find(|(_, l)| l.url == link.url)
        {
            if tagging && let Some(mut evidence) = evidence {
                evidence.conflict |= !old.password.is_empty()
                    && !link.password.is_empty()
                    && old.password != link.password;
                if let Some(existing) = &mut declarations[index] {
                    existing.conflict |= evidence.conflict
                        || existing
                            .group
                            .zip(evidence.group)
                            .is_some_and(|(a, b)| a != b);
                    existing.group = existing.group.or(evidence.group);
                    if evidence.evidence.is_some() || telegram {
                        existing.evidence = existing
                            .evidence
                            .zip(evidence.evidence)
                            .map(|(a, b)| a.combine(b));
                    }
                } else {
                    declarations[index] = Some(evidence);
                }
            }
            if old.password.is_empty() {
                old.password = link.password;
            }
            if old.work_title.is_empty() {
                old.work_title = link.work_title;
            }
        } else if links.len() < 256 {
            links.push(link);
            if tagging {
                declarations.push(evidence);
            }
        }
    };
    let unscoped = tagging && !restricted_media_scope(text);
    for (raw, label) in anchors {
        if let Some(link) = parse_link(raw, label) {
            let evidence = if unscoped {
                budget
                    .as_deref_mut()
                    .and_then(|budget| budget.read(label, 512))
                    .map(|evidence| TelegramEvidence {
                        evidence: Some(evidence),
                        group: None,
                        conflict: false,
                    })
            } else {
                None
            };
            add(link, evidence);
        }
    }
    let mut matches = URLS.find_iter(text).take(512).peekable();
    let mut previous_end = 0;
    let mut heading = None;
    let mut group = None;
    let mut group_evidence = None;
    while let Some(m) = matches.next() {
        let end = matches.peek().map_or(text.len(), |next| next.start());
        let nearby = &text[m.end()..end];
        let nearby = &nearby[..nearby.floor_char_boundary(nearby.len().min(128))];
        if let Some(mut link) = parse_link(m.as_str(), nearby) {
            let mut tags = None;
            if telegram {
                let mut before = &text[previous_end..m.start()];
                if previous_end != 0 {
                    // The rest of the previous link's line may contain a code or size.
                    before = before.split_once('\n').map_or("", |(_, lines)| lines);
                }
                let next_heading = telegram_heading(before);
                heading = next_heading.or(heading);
                if let Some(work) = heading {
                    link.work_title = work.to_owned();
                }
                if let Some(budget) = &mut budget {
                    let prefix = before.rsplit(char::from(10)).next().unwrap_or_default();
                    let drive_prefix = prefix
                        .trim()
                        .trim_start_matches(|c: char| !c.is_alphanumeric())
                        .split([' ', ':', '：'])
                        .next()
                        .unwrap_or_default();
                    let group_heading =
                        if drive_label(drive_prefix) && next_heading == Some(prefix.trim()) {
                            telegram_heading(before.strip_suffix(prefix).unwrap_or(before))
                        } else {
                            next_heading
                        };
                    let bundle = before.lines().any(|line| {
                        ["整包", "打包", "全部资源", "全部链接", "合集链接"]
                            .iter()
                            .any(|word| line.contains(word))
                    });
                    if bundle {
                        group = None;
                        group_evidence = None;
                    } else if let Some(next) = group_heading
                        && Some(next) != group
                    {
                        group = Some(next);
                        group_evidence = unscoped.then(|| budget.read(next, 512)).flatten();
                    }
                    let evidence = if unscoped && !bundle {
                        budget.read(prefix, 512).map(|local| {
                            group_evidence.map_or(local, |shared| local.with_fallback(shared))
                        })
                    } else {
                        None
                    };
                    tags = Some(TelegramEvidence {
                        evidence,
                        group,
                        conflict: bundle,
                    });
                }
            } else if unscoped && let Some(budget) = &mut budget {
                let before = &text[previous_end..m.start()];
                let prefix = before.rsplit(char::from(10)).next().unwrap_or_default();
                if previous_end == 0 || before.contains(char::from(10)) {
                    tags = budget.read(prefix, 512).map(|evidence| TelegramEvidence {
                        evidence: Some(evidence),
                        group: None,
                        conflict: false,
                    });
                }
            }
            add(link, tags);
        }
        previous_end = m.end();
    }
    // One heading alone is insufficient evidence to split a single-work post.
    let mut headings = links
        .iter()
        .map(|l| l.work_title.as_str())
        .filter(|s| !s.is_empty());
    let digest = telegram
        && headings
            .next()
            .is_some_and(|first| headings.any(|s| s != first));
    let shared =
        if unscoped && !digest && links.len() == 1 {
            budget.and_then(|budget| {
                let mut extras = MediaEvidence::default();
                for raw in topics.iter().take(16).map(String::as_str).chain(
                    text.lines().take(32).filter_map(|line| {
                        let (label, value) = line.trim().split_once([':', '：'])?;
                        matches!(
                            label,
                            "画质"
                                | "畫質"
                                | "规格"
                                | "規格"
                                | "音轨"
                                | "音軌"
                                | "字幕"
                                | "版本"
                                | "分辨率"
                        )
                        .then_some(value)
                    }),
                ) {
                    if let Some(extra) = budget.read(raw, 64) {
                        extras = extras.combine(extra);
                    }
                }
                budget
                    .read(title, 512)
                    .map(|title| title.with_fallback(extras))
            })
        } else {
            None
        };
    for (index, link) in links.iter_mut().enumerate() {
        if let Some(local) = declarations.get(index) {
            let evidence = match local {
                Some(local) if local.conflict => None,
                Some(local) => local.evidence.map(|evidence| {
                    shared.map_or(evidence, |fallback| evidence.with_fallback(fallback))
                }),
                None => shared,
            };
            link.media_tags = evidence.unwrap_or_default().tags();
        }
        if link.kind == "baidu"
            && !link.password.is_empty()
            && let Ok(mut url) = Url::parse(&link.url)
        {
            url.query_pairs_mut().append_pair("pwd", &link.password);
            link.url = url.into();
        }
        if !digest || link.work_title.is_empty() {
            title.clone_into(&mut link.work_title);
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn telegram_tags_follow_local_groups_and_stop_at_bundle() {
        MediaTagBudget::warm_up();
        let text = concat!(
            "仙逆 4K DV7\n夸克：https://pan.quark.cn/s/a\n",
            "迅雷：https://pan.xunlei.com/s/b\n",
            "另一部 1080p 粤语\n百度：https://pan.baidu.com/s/c\n",
            "整包链接\n夸克：https://pan.quark.cn/s/d",
        );
        let links = telegram_links_with_tags(text, &[], "合集", Some(&mut Default::default()), &[]);
        let tags: Vec<Vec<_>> = links
            .iter()
            .map(|link| link.media_tags.names().collect())
            .collect();
        assert_eq!(
            tags,
            [
                vec!["4K", "DV P7"],
                vec!["4K", "DV P7"],
                vec!["1080p", "粤语"],
                vec![]
            ]
        );
        assert_eq!(links, {
            let mut plain = telegram_links(text, &[], "合集");
            for (plain, tagged) in plain.iter_mut().zip(&links) {
                plain.media_tags = tagged.media_tags;
            }
            plain
        });
    }

    #[test]
    fn pair_codes_by_link() {
        let links = message_links(
            "https://pan.baidu.com/s/a\n提取码：abc1 https://pan.quark.cn/s/b https://pan.baidu.com/s/c?pwd=2222",
            &[],
            "a",
        );
        assert_eq!(
            links
                .iter()
                .map(|l| l.password.as_str())
                .collect::<Vec<_>>(),
            ["abc1", "", "2222"]
        );
        assert!(parse_link("https://pan.baidu.com.invalid/s/x", "").is_none());
    }

    #[test]
    fn recognizes_supported_share_protocols() {
        let cases = [
            ("https://pan.baidu.com/s/abc?pwd=xy12", "baidu"),
            ("https://pan.quark.cn/s/abc", "quark"),
            ("https://www.alipan.com/s/abc", "aliyun"),
            ("https://www.guangyapan.com/s/abc", "guangya"),
            ("https://app.guangyapan.com/s/abc_123", "guangya"),
            ("https://yun.uc.cn/s/abc", "uc"),
            ("https://h5.cloud.189.cn/t/abc", "tianyi"),
            ("https://drive.uc.cn/s/abc", "uc"),
            ("https://cloud.189.cn/t/abc?code=xy12", "tianyi"),
            ("https://pan.xunlei.com/s/abc", "xunlei"),
            ("https://mypikpak.com/s/abc", "pikpak"),
            ("https://115.com/s/abc", "115"),
            ("https://yun.139.com/shareweb/#/w/i/abc", "mobile"),
            ("https://www.123pan.com/s/abc", "123"),
            (
                "magnet:?xt=urn:btih:0123456789abcdef&dn=some-file.zip",
                "magnet",
            ),
            (
                "ed2k://|file|some file.zip|123|abcdefabcdefabcdefabcdefabcdef12|/",
                "ed2k",
            ),
        ];
        for (url, expected) in cases {
            assert_eq!(
                parse_link(url, "").map(|link| link.kind),
                Some(expected.into()),
                "{url}"
            );
        }
        for url in [
            "https://pan.baidu.com.invalid/s/abc",
            "https://pan.quark.cn/",
            "https://drive.uc.cn/not-a-share",
            "https://cloud.189.cn/",
            "https://pan.xunlei.com/",
            "https://mypikpak.com/",
            "https://115.com/",
            "https://www.123pan.com/",
            "https://unknown.example/s/abc",
        ] {
            assert!(parse_link(url, "").is_none(), "{url}");
        }
    }

    #[test]
    fn separates_share_ids_and_passwords() {
        for (url, kind, code) in [
            ("https://cloud.189.cn/web/share?code=ShareId", "tianyi", ""),
            ("https://cloud.189.cn/#/t/abc", "tianyi", ""),
            (
                "https://115cdn.com/s/id#/share?password=xy%2B1",
                "115",
                "xy+1",
            ),
            (
                "https://anxia.com/s/id?password=abcd#password=other",
                "115",
                "abcd",
            ),
            (
                "https://yun.baidu.com/share/link?shareid=1&uk=2",
                "baidu",
                "",
            ),
            (
                "https://pan.baidu.com/share/init?surl=x&pwd=abcd",
                "baidu",
                "abcd",
            ),
            ("https://caiyun.139.com/m/i?key", "mobile", ""),
        ] {
            let link = parse_link(url, "");
            assert_eq!(
                link.as_ref()
                    .map(|l| (l.kind.as_str(), l.password.as_str())),
                Some((kind, code)),
                "{url}"
            );
        }
    }

    #[test]
    fn baidu_password_keeps_other_query_fields() -> Result<(), url::ParseError> {
        let links = message_links(
            "",
            &[(
                "https://pan.baidu.com/s/abc?from=share&pwd=old&source=web#fragment".into(),
                "提取码: new1".into(),
            )],
            "title",
        );
        assert_eq!(links[0].password, "old");
        let url = Url::parse(&links[0].url)?;
        assert_eq!(
            url.query_pairs()
                .find(|(key, _)| key == "from")
                .map(|(_, value)| value.into_owned()),
            Some("share".into())
        );
        assert_eq!(
            url.query_pairs()
                .find(|(key, _)| key == "source")
                .map(|(_, value)| value.into_owned()),
            Some("web".into())
        );
        assert_eq!(url.query_pairs().filter(|(key, _)| key == "pwd").count(), 1);
        assert_eq!(url.fragment(), Some("fragment"));
        Ok(())
    }
}
