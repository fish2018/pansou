use super::{
    Link, MEDIA_TAGS_VERSION, MergedLink, NormalizedFilter, Record, SearchRequest, SearchResponse,
    SourceStatus, cut_title,
    links::{URLS, drive_label},
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Clone, Copy)]
pub struct PluginPolicy {
    pub priority: u8,
    pub skip_service_filter: bool,
    pub order: usize,
}

impl Default for PluginPolicy {
    fn default() -> Self {
        Self {
            priority: 3,
            skip_service_filter: false,
            order: usize::MAX,
        }
    }
}

fn timestamp(value: &str) -> Option<OffsetDateTime> {
    if value.is_empty() || value.starts_with("0001-") {
        return None;
    }
    OffsetDateTime::parse(value, &Rfc3339).ok()
}

fn freshness(age: Duration) -> i32 {
    for (days, points) in [
        (1, 500),
        (3, 400),
        (7, 300),
        (30, 200),
        (90, 100),
        (365, 50),
    ] {
        if age <= Duration::days(days) {
            return points;
        }
    }
    20
}

#[derive(Clone, Copy)]
struct RankInputs {
    date: Option<OffsetDateTime>,
    bonus: i32,
}

impl RankInputs {
    fn new(row: &Record) -> Self {
        let keywords = ["合集", "系列", "全", "完", "最新", "附"];
        let bonus = if let Some(n) = keywords.iter().position(|word| row.title.contains(word)) {
            (keywords.len() + 1 - n) as i32 * 70
        } else if row
            .title
            .as_bytes()
            .windows(b"complete".len())
            .any(|word| word.eq_ignore_ascii_case(b"complete"))
        {
            70
        } else {
            0
        };
        Self {
            date: timestamp(&row.datetime),
            bonus,
        }
    }
}

struct Ranked<'a> {
    row: Cow<'a, Record>,
    policy: PluginPolicy,
    date: Option<OffsetDateTime>,
    score: i32,
    include: bool,
}

impl<'a> Ranked<'a> {
    fn new(
        row: Cow<'a, Record>,
        policies: &HashMap<&str, PluginPolicy>,
        now: OffsetDateTime,
    ) -> Self {
        let inputs = RankInputs::new(&row);
        Self::with_inputs(row, inputs, policies, now)
    }

    fn with_inputs(
        row: Cow<'a, Record>,
        RankInputs { date, bonus }: RankInputs,
        policies: &HashMap<&str, PluginPolicy>,
        now: OffsetDateTime,
    ) -> Self {
        let policy = if row.channel.is_empty() {
            row.unique_id
                .split_once('-')
                .and_then(|(name, _)| policies.get(name))
                .copied()
                .unwrap_or_default()
        } else {
            PluginPolicy::default()
        };
        let priority = match policy.priority {
            1 => 1000,
            2 => 500,
            4 => -200,
            _ => 0,
        };
        let points = date.map_or(0, |date| freshness(now - date));
        let score = priority + bonus + points;
        let include = date.is_some() || bonus > 0 || policy.priority <= 2;
        Self {
            row,
            policy,
            date,
            score,
            include,
        }
    }
}

struct IndexedRow {
    member: usize,
    offset: usize,
    inputs: RankInputs,
}

/// Cross-plugin deduplication and immutable ranking inputs. The member
/// snapshots own all strings and links, including the winning records.
pub struct PluginIndex {
    rows: Box<[IndexedRow]>,
}

impl PluginIndex {
    pub fn new(parts: &[&[Record]]) -> Self {
        let positions = parts
            .iter()
            .enumerate()
            .flat_map(|(member, rows)| (0..rows.len()).map(move |offset| (member, offset)));
        let winners = super::unique_by(positions, |&(member, offset)| &parts[member][offset]);
        let rows = winners
            .into_iter()
            .map(|(member, offset)| IndexedRow {
                member,
                offset,
                inputs: RankInputs::new(&parts[member][offset]),
            })
            .collect();
        Self { rows }
    }

    pub fn bytes(&self) -> usize {
        size_of_val(&*self.rows)
    }

    /// Pass the original immutable member slices in registry order. Telegram
    /// precedes the public plugins and account results follow them on ties.
    pub fn render<'a>(
        &self,
        req: &SearchRequest,
        parts: &[&'a [Record]],
        telegram: &'a [Record],
        supplements: impl Iterator<Item = &'a Record>,
        sources: BTreeMap<String, SourceStatus>,
        policies: &HashMap<&str, PluginPolicy>,
    ) -> SearchResponse {
        let public = self
            .rows
            .iter()
            .map(|entry| (&parts[entry.member][entry.offset], entry.inputs));
        let now = OffsetDateTime::now_utc();
        let rank = |(row, inputs)| Ranked::with_inputs(Cow::Borrowed(row), inputs, policies, now);
        let mut supplements = supplements.peekable();
        let ranked = if telegram.is_empty() && supplements.peek().is_none() {
            public.map(rank).collect()
        } else {
            let extra = |row| (row, RankInputs::new(row));
            let all = telegram
                .iter()
                .map(extra)
                .chain(public)
                .chain(supplements.map(extra));
            super::unique_by(all, |(row, _)| *row)
                .into_iter()
                .map(rank)
                .collect()
        };
        render_ranked(req, ranked, sources)
    }
}

// Some feeds put several works and their URLs in one message. Keep each title
// scoped to the text preceding its URL, never to a later item in the message.
fn link_titles(content: &str) -> BTreeMap<&str, &str> {
    let mut titles = BTreeMap::new();
    // Skip the URL regex for plain descriptions. Scan once even if the text
    // contains ASCII field labels, and keep mixed-case magnet URIs eligible.
    let bytes = content.as_bytes();
    if !memchr::memchr_iter(b':', bytes).any(|at| {
        let tail = &bytes[at + 1..];
        tail.starts_with(b"//") || tail.starts_with(b"?")
    }) {
        return titles;
    }
    let mut start = 0;
    let mut previous = None;
    for url in URLS.find_iter(content) {
        let before = &content[start..url.start()];
        start = url.end();
        let title = before.lines().rev().find_map(|line| {
            let mut value = line.trim().trim_end_matches([':', '：']).trim_end();
            for label in ["资源地址", "网盘地址", "链接", "地址", "网盘", "云盘"] {
                if let Some(rest) = value.strip_suffix(label) {
                    value = rest.trim_end();
                    break;
                }
            }
            // HTML summaries may be flattened to a single line of credits and
            // download labels. They describe the row, not a different work.
            if value.split_once([':', '：']).is_some_and(|(label, _)| {
                matches!(
                    label.trim(),
                    "主演" | "导演" | "编剧" | "集数" | "类型" | "简介" | "剧情简介"
                )
            }) {
                return None;
            }
            if value.is_empty()
                || drive_label(value)
                || ["提取码", "密码", "访问码"]
                    .iter()
                    .any(|prefix| value.starts_with(prefix))
            {
                return None;
            }
            for label in ["名称：", "标题：", "片名：", "名称:", "标题:", "片名:"] {
                if let Some(rest) = value.strip_prefix(label) {
                    value = rest.trim();
                    break;
                }
            }
            (!value.is_empty()).then_some(value)
        });
        if let Some(title) = title.or(previous) {
            previous = Some(title);
            titles.insert(url.as_str(), title);
        }
    }
    titles
}

struct Candidate<'a> {
    row: &'a Record,
    link: &'a Link,
    title: &'a str,
    date: Option<OffsetDateTime>,
    datetime: &'a str,
}

fn inferred_titles<'a>(links: &[Link], content: &'a str) -> BTreeMap<&'a str, &'a str> {
    if links.iter().any(|link| link.work_title.is_empty()) {
        link_titles(content)
    } else {
        BTreeMap::new()
    }
}

fn resolved_title<'a>(
    link: &'a Link,
    fallback: &'a str,
    titles: &BTreeMap<&str, &'a str>,
) -> &'a str {
    if !link.work_title.is_empty() {
        return &link.work_title;
    }
    if titles.is_empty() {
        return fallback;
    }
    let url = link.url.as_str();
    titles
        .range(url..)
        .take_while(|(key, _)| key.starts_with(url))
        .find(|(key, _)| {
            // Query parameters can be stripped from a share URL. A longer
            // share ID with the same prefix belongs to a different work.
            let suffix = &key[url.len()..];
            suffix.is_empty() || suffix.starts_with(['?', '#', '&'])
        })
        .map_or(fallback, |(_, title)| *title)
}

fn contains_keyword(text: &str, keyword: &str) -> bool {
    text.contains(keyword) || text.to_lowercase().contains(keyword)
}

// Decide across the entire post, before selecting a cloud type. A different
// work must not become eligible just because it uses the requested drive.
fn telegram_body_match(row: &Record, keyword: &str, titles: &BTreeMap<&str, &str>) -> bool {
    if row.channel.is_empty() || !contains_keyword(&row.content, keyword) {
        return false;
    }
    let mut previous = None;
    !row.links.iter().any(|link| {
        let title = resolved_title(link, &row.title, titles);
        previous.replace(title) != Some(title) && contains_keyword(title, keyword)
    })
}

fn merged_links(
    req: &SearchRequest,
    rows: &[Ranked<'_>],
    filter: &NormalizedFilter,
) -> BTreeMap<String, Vec<MergedLink>> {
    // A single catalog row can contain an entire season. Bound speculative
    // capacity because different sources may publish the same URLs.
    let links: usize = rows.iter().map(|r| r.row.links.len()).sum();
    let capacity = links.min(rows.len().max(256));
    let mut positions = HashMap::with_capacity(capacity);
    let mut ordered: Vec<(&str, Option<Candidate<'_>>)> = Vec::with_capacity(capacity);
    let keyword = req.kw.trim().to_lowercase();
    for ranked in rows {
        let row = ranked.row.as_ref();
        let skip = ranked.policy.skip_service_filter || keyword.is_empty();
        let mut title_match = None;
        let mut body_match = None;
        let titles = inferred_titles(&row.links, &row.content);
        for link in &row.links {
            let url = link.url.as_str();
            let index = *positions.entry(url).or_insert_with(|| {
                ordered.push((&link.kind, None));
                ordered.len() - 1
            });
            let title = resolved_title(link, &row.title, &titles);
            if !skip {
                let matches = if title == row.title {
                    *title_match.get_or_insert_with(|| contains_keyword(title, &keyword))
                } else {
                    contains_keyword(title, &keyword)
                };
                if !matches
                    && !*body_match
                        .get_or_insert_with(|| telegram_body_match(row, &keyword, &titles))
                {
                    continue;
                }
            }
            let (date, datetime) = if link.datetime != row.datetime
                && !super::omit_datetime(&link.datetime)
                && let Some(date) = timestamp(&link.datetime)
            {
                (Some(date), link.datetime.as_str())
            } else {
                (ranked.date, row.datetime.as_str())
            };
            let winner = &mut ordered[index].1;
            if winner.as_ref().is_none_or(|old| date > old.date) {
                *winner = Some(Candidate {
                    row,
                    link,
                    title,
                    date,
                    datetime,
                });
            }
        }
    }
    let mut output = BTreeMap::<&str, Vec<MergedLink>>::new();
    // Adjacent winners often share a title. Filter after URL selection so
    // excluding a newer winner cannot revive a stale link or password.
    let mut previous = None;
    for (kind, winner) in ordered {
        let Some(item) = winner else { continue };
        let kind = if kind.is_empty() { "unknown" } else { kind };
        if !req.cloud_types.is_empty()
            && !req
                .cloud_types
                .iter()
                .any(|s| s.trim().eq_ignore_ascii_case(kind))
        {
            continue;
        }
        let note = match previous {
            Some((title, note)) if title == item.title => note,
            _ => {
                let note = cut_title(item.title);
                let accepted = filter.matches(note).then_some(note);
                previous = Some((item.title, accepted));
                accepted
            }
        };
        if let Some(note) = note {
            output.entry(kind).or_default().push(MergedLink {
                kind: item.link.kind.clone(),
                url: item.link.url.clone(),
                password: item.link.password.clone(),
                note: note.to_owned(),
                source: item.row.source(),
                images: item.row.images.clone(),
                datetime: item.datetime.to_owned(),
                validity: None,
                activity: None,
                media_tags: if req.tags {
                    item.link.media_tags
                } else {
                    Default::default()
                },
            });
        }
    }
    output
        .into_iter()
        .map(|(kind, links)| (kind.to_owned(), links))
        .collect()
}

pub fn view(
    req: &SearchRequest,
    rows: Vec<Record>,
    sources: BTreeMap<String, SourceStatus>,
) -> SearchResponse {
    view_with_policies(req, rows, sources, &HashMap::new())
}

pub fn view_with_policies(
    req: &SearchRequest,
    rows: Vec<Record>,
    sources: BTreeMap<String, SourceStatus>,
    policies: &HashMap<&str, PluginPolicy>,
) -> SearchResponse {
    render(req, rows.into_iter().map(Cow::Owned), sources, policies)
}

// Keep the original snapshots alive through ranking. A merged-only request
// never needs an owned copy of a record's body or its full list of links.
pub fn snapshot_view<'a>(
    req: &SearchRequest,
    records: impl Iterator<Item = &'a Record>,
    sources: BTreeMap<String, SourceStatus>,
    policies: &HashMap<&str, PluginPolicy>,
) -> SearchResponse {
    let rows = super::unique_records(records);
    render(req, rows.into_iter().map(Cow::Borrowed), sources, policies)
}

fn render<'a>(
    req: &SearchRequest,
    rows: impl Iterator<Item = Cow<'a, Record>>,
    sources: BTreeMap<String, SourceStatus>,
    policies: &HashMap<&str, PluginPolicy>,
) -> SearchResponse {
    let now = OffsetDateTime::now_utc();
    let ranked = rows.map(|row| Ranked::new(row, policies, now)).collect();
    render_ranked(req, ranked, sources)
}

fn render_ranked(
    req: &SearchRequest,
    mut ranked: Vec<Ranked<'_>>,
    sources: BTreeMap<String, SourceStatus>,
) -> SearchResponse {
    ranked.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.policy.order.cmp(&b.policy.order))
            .then_with(|| a.row.unique_id.cmp(&b.row.unique_id))
            .then_with(|| a.row.message_id.cmp(&b.row.message_id))
            .then_with(|| a.row.title.cmp(&b.row.title))
            .then_with(|| a.row.channel.cmp(&b.row.channel))
    });
    let mut response = SearchResponse {
        snapshot_revision: sources.values().map(|s| s.revision).sum(),
        pending_sources: sources.values().map(|s| s.pending).sum(),
        tags_version: (req.tags
            && (ranked.is_empty()
                || ranked.iter().any(|item| {
                    item.row
                        .links
                        .iter()
                        .any(|link| link.media_tags.is_processed())
                })))
        .then_some(MEDIA_TAGS_VERSION),
        sources,
        ..Default::default()
    };
    let filter = NormalizedFilter::new(&req.filter);
    if req.res != "results" {
        response.merged_by_type = merged_links(req, &ranked, &filter);
    }
    if matches!(req.res.as_str(), "results" | "all") {
        let keyword = req.kw.trim().to_lowercase();
        for item in ranked {
            if !item.include {
                continue;
            }
            let mut row = item.row.into_owned();
            if !row.channel.is_empty() && !keyword.is_empty() {
                let titles = inferred_titles(&row.links, &row.content);
                if !telegram_body_match(&row, &keyword, &titles) {
                    row.links.retain(|link| {
                        contains_keyword(resolved_title(link, &row.title, &titles), &keyword)
                    });
                    if let Some(first) = row.links.first() {
                        row.title = resolved_title(first, &row.title, &titles).to_owned();
                    }
                }
            }
            if filter.matches(&row.title) {
                row.links
                    .retain(|l| l.work_title.is_empty() || filter.matches(&l.work_title));
                if !row.links.is_empty() {
                    response.results.push(row);
                }
            }
        }
        response.total = response.results.len();
    } else {
        response.total = response.merged_by_type.values().map(Vec::len).sum();
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Filter, merge};

    fn row(id: &str, title: &str, url: &str) -> Record {
        Record {
            unique_id: id.into(),
            title: title.into(),
            links: vec![Link {
                url: url.into(),
                kind: "quark".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn identity_fallback_keeps_first_position_and_richer_record() {
        let mut first = row("", "one", "a");
        first.message_id = "message".into();
        let mut better = first.clone();
        better.content = "extra".into();
        let mut other = row("", "one", "b");
        other.channel = "channel".into();
        let mut records = Vec::new();
        merge(
            &mut records,
            [
                first,
                other.clone(),
                row("", "one", "c"),
                better.clone(),
                row("", "one", "d"),
            ],
        );
        assert_eq!(records, [better, other, row("", "one", "c")]);
    }

    #[test]
    fn borrowed_snapshots_preserve_deduplication_and_per_request_filtering()
    -> Result<(), serde_json::Error> {
        let first = row("p-1", "合集", "old");
        let mut better = row("p-1", "合集", "a");
        better.content = "extra".into();
        better.links.push(Link {
            url: "b".into(),
            work_title: "其他".into(),
            ..Default::default()
        });
        let other = row("p-2", "全集", "c");
        for res in ["merge", "results", "all"] {
            let req = SearchRequest {
                res: res.into(),
                filter: Filter {
                    exclude: vec!["其他".into()],
                    ..Default::default()
                },
                ..Default::default()
            };
            let expected = view(&req, vec![better.clone(), other.clone()], BTreeMap::new());
            let actual = snapshot_view(
                &req,
                [&first, &other, &better].into_iter(),
                BTreeMap::new(),
                &HashMap::new(),
            );
            assert_eq!(
                serde_json::to_value(actual)?,
                serde_json::to_value(expected)?
            );
            assert_eq!(better.links.len(), 2);
        }
        Ok(())
    }

    #[test]
    fn indexed_plugins_match_full_merge_with_telegram_and_accounts() -> Result<(), serde_json::Error>
    {
        let a = [row("p-1", "合集", "old"), row("p-2", "全集", "shared")];
        let mut better = row("p-1", "合集", "new");
        better.content = "more".into();
        better.datetime = "2025-10-04T12:00:00Z".into();
        let b = [better, row("q-1", "系列", "shared")];
        let parts = [a.as_slice(), b.as_slice()];
        let index = PluginIndex::new(&parts);
        let mut post = row("p-1", "合集", "tg");
        post.channel = "feed".into();
        post.content = "more".into();
        let account = [row("q-1", "系列", "tie"), row("private-1", "全", "extra")];
        let policies = HashMap::from([(
            "q",
            PluginPolicy {
                priority: 1,
                ..Default::default()
            },
        )]);
        for res in ["merge", "results", "all"] {
            let req = SearchRequest {
                res: res.into(),
                filter: Filter {
                    exclude: vec!["全集".into()],
                    ..Default::default()
                },
                ..Default::default()
            };
            for (before, after) in [
                (&[][..], &[][..]),
                (std::slice::from_ref(&post), account.as_slice()),
            ] {
                let all = before.iter().chain(&a).chain(&b).chain(after);
                let expected = snapshot_view(&req, all, BTreeMap::new(), &policies);
                let actual = index.render(
                    &req,
                    &parts,
                    before,
                    after.iter(),
                    BTreeMap::new(),
                    &policies,
                );
                assert_eq!(
                    serde_json::to_value(actual)?,
                    serde_json::to_value(expected)?
                );
            }
        }
        Ok(())
    }

    #[test]
    fn plugin_search_time_fills_missing_dates_and_keeps_real_link_and_record_dates()
    -> Result<(), serde_json::Error> {
        let request = SearchRequest {
            res: "all".into(),
            ..Default::default()
        };
        let mut record = row("p-1", "合集", "a");
        let published = "2020-05-01T12:00:00+08:00";
        let updated = "2021-05-01T00:00:00Z";
        let searched_at = "2026-12-30T03:00:00Z";
        for missing in ["", "0", "0001-01-01T00:00:00Z", "0000-12-02T07:08:00Z"] {
            record.datetime = missing.into();
            record.links[0].datetime = missing.into();
            record.fill_plugin_datetime(searched_at);
            let response = snapshot_view(
                &request,
                [&record].into_iter(),
                BTreeMap::new(),
                &HashMap::new(),
            );
            let json = serde_json::to_value(&response)?;
            let result = &json["results"][0];
            assert_eq!(result["unique_id"], "p-1");
            assert_eq!(result["datetime"], searched_at);
            assert!(result["links"][0].get("datetime").is_none());
            assert_eq!(json["merged_by_type"]["quark"][0]["datetime"], searched_at);
            let management = serde_json::to_value(response.management_results())?;
            assert_eq!(management[0]["datetime"], searched_at);
            assert!(management[0]["links"][0].get("datetime").is_none());
            assert_eq!(management[0]["links"][0]["work_title"], "");
            assert_eq!(management[0]["tags"], serde_json::json!([]));
            assert!(result.get("tags").is_none());
            assert_eq!(record.datetime, searched_at);
        }

        record.datetime = published.into();
        record.fill_plugin_datetime(searched_at);
        record.links[0].datetime = "0001-01-01T00:00:00Z".into();
        let json = serde_json::to_value(view(&request, vec![record.clone()], BTreeMap::new()))?;
        assert_eq!(json["results"][0]["datetime"], published);
        assert!(json["results"][0]["links"][0].get("datetime").is_none());
        assert_eq!(json["merged_by_type"]["quark"][0]["datetime"], published);

        record.links[0].datetime = updated.into();
        let json = serde_json::to_value(view(&request, vec![record], BTreeMap::new()))?;
        assert_eq!(json["results"][0]["links"][0]["datetime"], updated);
        assert_eq!(json["merged_by_type"]["quark"][0]["datetime"], updated);
        Ok(())
    }

    #[test]
    fn filters_match_mixed_case_across_records_and_link_titles() {
        let mut first = row("p-1", "Épisode Complete", "a");
        first.links.push(Link {
            kind: "quark".into(),
            url: "b".into(),
            work_title: "épisode Trailer".into(),
            ..Default::default()
        });
        let req = SearchRequest {
            kw: "ÉPISODE".into(),
            res: "all".into(),
            filter: Filter {
                include: vec!["ÉpiSoDe".into()],
                exclude: vec!["TRAILER".into()],
            },
            ..Default::default()
        };
        let response = view(&req, vec![first], BTreeMap::new());
        assert_eq!(response.results.len(), 1);
        assert_eq!(response.results[0].links.len(), 1);
        assert_eq!(response.merged_by_type["quark"].len(), 1);
        assert_eq!(response.merged_by_type["quark"][0].url, "a");
    }

    #[test]
    fn scores_use_one_clock_and_the_first_matching_bonus() {
        let now = OffsetDateTime::UNIX_EPOCH;
        let mut old = row("p-1", "最新合集", "a");
        old.datetime = "1970-01-01T08:00:00+08:00".into();
        let policies = HashMap::from([(
            "p",
            PluginPolicy {
                priority: 4,
                ..Default::default()
            },
        )]);
        assert_eq!(
            Ranked::new(Cow::Borrowed(&old), &policies, now + Duration::DAY).score,
            790
        );
        assert_eq!(
            Ranked::new(
                Cow::Owned(old),
                &policies,
                now + Duration::DAY + Duration::SECOND
            )
            .score,
            690
        );
        assert_eq!(
            Ranked::new(Cow::Owned(row("", "Complete", "a")), &policies, now).score,
            70
        );
        for (days, score) in [
            (3, 400),
            (7, 300),
            (30, 200),
            (90, 100),
            (365, 50),
            (366, 20),
        ] {
            assert_eq!(freshness(Duration::days(days)), score);
        }
    }

    #[test]
    fn merged_and_records_have_distinct_eligibility_order_and_totals() {
        let policies = HashMap::from([
            (
                "wanou",
                PluginPolicy {
                    priority: 1,
                    ..Default::default()
                },
            ),
            (
                "ouge",
                PluginPolicy {
                    priority: 2,
                    ..Default::default()
                },
            ),
            (
                "dygang",
                PluginPolicy {
                    skip_service_filter: true,
                    ..Default::default()
                },
            ),
        ]);
        let rows = vec![
            row("dygang-1", "alias", "d"),
            row("ouge-1", "movie 合集", "o"),
            row("wanou-1", "movie", "w"),
        ];
        let mut req = SearchRequest {
            kw: "movie".into(),
            res: "all".into(),
            ..Default::default()
        };
        let all = view_with_policies(&req, rows.clone(), BTreeMap::new(), &policies);
        assert_eq!(all.total, 2);
        assert_eq!(all.results[0].unique_id, "wanou-1");
        assert_eq!(
            all.merged_by_type["quark"]
                .iter()
                .map(|x| x.url.as_str())
                .collect::<Vec<_>>(),
            ["w", "o", "d"]
        );
        req.res = "merge".into();
        req.filter = Filter {
            exclude: vec!["alias".into()],
            ..Default::default()
        };
        assert_eq!(
            view_with_policies(&req, rows, BTreeMap::new(), &policies).total,
            2
        );
    }

    #[test]
    fn repeated_title_filter_follows_the_winning_link_and_resets_on_title_change() {
        let mut recent = row("a-1", "隐藏", "shared");
        recent.datetime = "2026-01-01T00:00:00Z".into();
        recent.links[0].datetime = recent.datetime.clone();
        for (url, work) in [("u", "隐藏"), ("v", "显示"), ("w", "显示"), ("x", "隐藏")] {
            recent.links.push(Link {
                url: url.into(),
                kind: "quark".into(),
                work_title: work.into(),
                ..Default::default()
            });
        }
        let mut old = row("b-1", "显示", "shared");
        old.links[0].password = "stale".into();
        let req = SearchRequest {
            filter: Filter {
                exclude: vec!["隐藏".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let result = view(&req, vec![old, recent], BTreeMap::new());
        let urls: Vec<_> = result.merged_by_type["quark"]
            .iter()
            .map(|item| item.url.as_str())
            .collect();
        assert_eq!(urls, ["v", "w"]);
    }

    #[test]
    fn newer_link_replaces_metadata_without_moving_or_leaking_old_password() {
        let mut first = row("a-1", "合集", "u");
        first.links[0].password = "old".into();
        first.links[0].datetime = "2025-01-01T11:00:00+08:00".into();
        first.images.push("old.jpg".into());
        let mut last = row("z-2", "new", "u");
        last.datetime = "2025-01-01T04:00:00Z".into();
        let result = view(
            &SearchRequest::default(),
            vec![last, row("b-1", "系列", "v"), first],
            BTreeMap::new(),
        );
        let links = &result.merged_by_type["quark"];
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].url, "u");
        assert_eq!(links[0].note, "new");
        assert_eq!(links[0].source, "plugin:z");
        assert!(links[0].password.is_empty() && links[0].images.is_empty());
    }

    #[test]
    fn flattened_credits_and_drive_labels_do_not_replace_the_work_title() {
        let mut record = row("dyyjpro-1", "庆余年 第二季", "https://pan.quark.cn/s/q");
        record.content = "主演：甲&乙 集数：74 夸克网盘 https://pan.quark.cn/s/q 百度网盘 https://pan.baidu.com/s/b 迅雷云盘 https://pan.xunlei.com/s/x".into();
        for (kind, url) in [
            ("baidu", "https://pan.baidu.com/s/b"),
            ("xunlei", "https://pan.xunlei.com/s/x"),
        ] {
            record.links.push(Link {
                kind: kind.into(),
                url: url.into(),
                ..Default::default()
            });
        }
        let req = SearchRequest {
            kw: "庆余年".into(),
            ..Default::default()
        };
        let result = view(&req, vec![record], BTreeMap::new());
        assert_eq!(result.total, 3);
        for link in result.merged_by_type.values().flatten() {
            assert_eq!(link.note, "庆余年 第二季");
        }
    }

    #[test]
    fn inline_titles_survive_colons_and_uppercase_schemes() {
        let text = "简介: 合集\n第一部: MAGNET:?xt=urn:btih:abc\n第二部: ED2K://|file|b|1|abc|/";
        let titles = link_titles(text);
        assert_eq!(titles["MAGNET:?xt=urn:btih:abc"], "第一部");
        assert_eq!(titles["ED2K://|file|b|1|abc|/"], "第二部");
        assert!(link_titles("简介: 电影:").is_empty());
    }

    #[test]
    fn longer_share_id_cannot_rename_or_filter_out_a_shorter_one() {
        let mut record = row("source-1", "第一部", "https://pan.quark.cn/s/one");
        record.links[0].kind.clear();
        record.content = "第二部：https://pan.quark.cn/s/one2".into();
        let req = SearchRequest {
            kw: "第一部".into(),
            cloud_types: vec!["unknown".into()],
            ..Default::default()
        };
        let result = view(&req, vec![record], BTreeMap::new());
        assert_eq!(result.total, 1);
        assert_eq!(result.merged_by_type["unknown"][0].note, "第一部");
    }

    #[test]
    fn work_titles_take_precedence_and_telegram_allows_body_matches() {
        let mut record = row("", "fallback", "https://pan.quark.cn/s/one");
        record.channel = "news".into();
        record.content = "片名：第一部\n链接：https://pan.quark.cn/s/one?pwd=1234\n第二部：https://pan.quark.cn/s/two".into();
        record.links.push(Link {
            url: "https://pan.quark.cn/s/two".into(),
            kind: "quark".into(),
            work_title: "独立标题".into(),
            ..Default::default()
        });
        let req = SearchRequest {
            kw: "第一部".into(),
            ..Default::default()
        };
        let result = view(&req, vec![record.clone()], BTreeMap::new());
        let links = &result.merged_by_type["quark"];
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].note, "第一部");

        record.content.push_str("简介：关键词仅出现在简介");
        let result = view(
            &SearchRequest {
                kw: "关键词".into(),
                ..req
            },
            vec![record],
            BTreeMap::new(),
        );
        let links = &result.merged_by_type["quark"];
        assert_eq!(links.len(), 2);
        assert_eq!(links[1].note, "独立标题");
    }
}
