use super::{
    AsyncPlugin, PluginError, SearchContext,
    mirrors::{Attempt, Mirrors},
};
use async_trait::async_trait;
use dom_query::{Document, Matcher, Selection};
use encoding_rs::{Encoding, UTF_8};
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record, link_type};
use regex::Regex;
use serde::Deserialize;
use std::{
    collections::HashSet,
    sync::{Arc, LazyLock},
    time::Duration,
};
use time::{Date, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use tokio::time::{sleep, timeout, timeout_at};
use url::Url;

struct Css(Matcher);
impl<'de> Deserialize<'de> for Css {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Matcher::new(&String::deserialize(d)?)
            .map(Self)
            .map_err(|_| serde::de::Error::custom("invalid CSS selector"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    schema_version: u32,
    id: String,
    target: String,
    method: String,
    encoding: String,
    selector: String,
    path: String,
    max_pages: usize,
    max_attempts: usize,
    timeout_seconds: u64,
    max_response_bytes: usize,
    max_detail_bytes: usize,
    max_details: usize,
    #[serde(default)]
    max_magnets_per_detail: usize,
    detail_concurrency: usize,
    empty: String,
    parse_error: String,
    user_agent: String,
    container: Css,
    items: Css,
    anchor: Css,
    content: Vec<Css>,
    output: String,
    #[serde(default)]
    form: String,
    #[serde(default)]
    fallback_content: String,
}

type ParseRow = fn(&HtmlPlugin, &mut Item, &Selection<'_>, &str) -> Result<Row, PluginError>;
type ParseList =
    fn(&Document, &Url, &Matcher, [&Matcher; 2], usize) -> Result<Vec<Item>, PluginError>;
type ParseDetail = fn(
    &HtmlPlugin,
    &Document,
    &Selection<'_>,
    Item,
    Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Record>, PluginError>;

pub(crate) enum Listing {
    Rows(ParseRow),
    Custom(ParseList),
}

pub(crate) enum Row {
    Skip,
    Keep(Option<String>), // Parsed date, or the current time when absent.
}

pub(crate) enum Search {
    Form,
    Param(&'static str),
    Get(fn(&mut Url, &str, &SearchContext) -> Result<(), PluginError>),
}

#[derive(Deserialize)]
pub(crate) struct Replay {
    #[serde(alias = "html")]
    pub listing: String,
    detail: String,
    pub results: serde_json::Value,
}

pub(crate) struct HtmlSource {
    pub rule: &'static str,
    pub encoding: &'static Encoding,
    pub output: &'static str,
    pub search: Search,
    pub listing: Listing,
    pub detail: ParseDetail,
    pub fixture: &'static str,
    pub options: Options,
}

// Limits and parser capabilities are fixed by the plugin, even for external overrides.
pub(crate) struct Options {
    pub mirrors: Option<&'static Mirrors<'static>>,
    pub limits: (usize, usize),
    pub detail_seconds: Option<u64>,
    pub detail_attempts: Option<usize>,
    pub retry_ms: [u64; 2],
    pub list_cache_control: Option<&'static str>,
    pub detail_cache_control: Option<&'static str>,
    pub independent_details: bool,
    pub title: fn(&Selection<'_>) -> String,
    pub filter_by_title: bool,
    pub unique_ids: bool,
    pub https_images: bool,
    pub bounded_magnets: bool,
    pub replay_keyword: &'static str,
    pub replay_local_dates: bool,
    pub prepare_replay: fn(&mut Replay, &Url) -> Result<(), PluginError>,
    pub priority: u8,
    pub skip_service_filter: bool,
}

impl Options {
    pub const DEFAULT: Self = Self {
        mirrors: None,
        limits: (4 << 20, 6 << 20),
        detail_seconds: None,
        detail_attempts: None,
        retry_ms: [200, 400],
        list_cache_control: None,
        detail_cache_control: None,
        independent_details: false,
        title: |anchor| clean(&anchor.text()),
        filter_by_title: false,
        unique_ids: false,
        https_images: false,
        bounded_magnets: false,
        replay_keyword: "仙逆",
        replay_local_dates: true,
        prepare_replay: |_, _| Ok(()),
        priority: 3,
        skip_service_filter: false,
    };

    pub const MAGNET: Self = Self {
        bounded_magnets: true,
        list_cache_control: Some("max-age=0"),
        detail_cache_control: Some("max-age=0"),
        replay_keyword: "猫狗",
        skip_service_filter: true,
        ..Self::DEFAULT
    };
}

#[derive(Clone)]
pub struct HtmlPlugin {
    source: &'static HtmlSource,
    rule: Arc<Rule>,
    version: Arc<str>,
    pub(crate) base: Url,
}

pub(crate) struct Item {
    pub url: Url,
    pub row: Record,
}

// The Go sources use a signed 64-bit accumulator over Unicode code points.
pub(crate) fn legacy_id(text: &str) -> i64 {
    text.chars()
        .fold(0_i64, |id, c| id.wrapping_mul(31).wrapping_add(c as i64))
        .wrapping_abs()
}

pub(crate) fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub(crate) fn local_date(value: &str) -> Option<String> {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(20[0-9]{2})[-/]([0-9]{1,2})[-/]([0-9]{1,2})(?: ([0-9]{2}):([0-9]{2}):([0-9]{2}))?",
        )
        .unwrap_or_else(|error| panic!("{error}"))
    });
    date_from_fields(DATE.captures(value)?)
}

pub(crate) fn date_from_fields(fields: regex::Captures<'_>) -> Option<String> {
    let number = |i| fields.get(i).map_or(Some(0u8), |v| v.as_str().parse().ok());
    let date = Date::from_calendar_date(
        fields[1].parse().ok()?,
        number(2)?.try_into().ok()?,
        number(3)?,
    )
    .ok()?;
    let local = date.with_hms(number(4)?, number(5)?, number(6)?).ok()?;
    local_timestamp(local)
}

pub(crate) fn local_timestamp(local: time::PrimitiveDateTime) -> Option<String> {
    let initial = UtcOffset::local_offset_at(local.assume_utc()).unwrap_or(UtcOffset::UTC);
    let offset = UtcOffset::local_offset_at(local.assume_offset(initial)).unwrap_or(initial);
    local.assume_offset(offset).format(&Rfc3339).ok()
}

pub(crate) fn escaped(
    keyword: &str,
    encoding: &'static Encoding,
    form: bool,
) -> Result<String, PluginError> {
    let (bytes, _, errors) = encoding.encode(keyword);
    if errors {
        return Err(PluginError::Invalid);
    }
    let mut out = String::with_capacity(bytes.len());
    const HEX: &[u8] = b"0123456789ABCDEF";
    for &byte in bytes.iter() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte))
            }
            b' ' if form => out.push('+'),
            _ => {
                out.push('%');
                out.push(char::from(HEX[usize::from(byte >> 4)]));
                out.push(char::from(HEX[usize::from(byte & 15)]));
            }
        }
    }
    Ok(out)
}

pub(crate) const CHROME_91: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36";
pub(crate) const CHROME_124: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

pub(crate) fn add_unique(items: &mut Vec<String>, value: String) {
    if !value.is_empty() && !items.contains(&value) {
        items.push(value);
    }
}

pub(crate) fn clean_entities(value: &str) -> String {
    clean(&html_escape::decode_html_entities(value))
}

pub(crate) fn document(bytes: &[u8], encoding: &'static Encoding) -> Result<Document, PluginError> {
    // Bound DOM expansion independently of the transport limit.
    if bytes.iter().filter(|&&b| b == b'<').take(32_769).count() > 32_768 {
        return Err(PluginError::Budget);
    }
    let text = encoding
        .decode_without_bom_handling_and_without_replacement(bytes)
        .ok_or(PluginError::Invalid)?;
    Ok(Document::from(text.as_ref()))
}

pub(crate) struct HtmlRequest<'a> {
    pub base: &'a Url,
    pub user_agent: &'a str,
    pub cache_control: Option<&'a str>,
    pub max_bytes: usize,
    pub retry_ms: &'a [u64],
    pub seconds: u64,
}
impl HtmlRequest<'_> {
    pub(crate) async fn parse_page<T>(
        &self,
        ctx: &SearchContext,
        url: &Url,
        parse: impl FnOnce(&Document) -> Result<T, PluginError>,
    ) -> Result<T, PluginError> {
        let body = self.fetch(ctx, url, None).await?;
        parse(&document(&body.bytes, UTF_8)?)
    }

    pub(crate) async fn fetch(
        &self,
        ctx: &SearchContext,
        url: &Url,
        form: Option<&str>,
    ) -> Result<pansou_net::Body, PluginError> {
        let request = async {
            for attempt in 0..=self.retry_ms.len() {
                if attempt > 0 {
                    sleep(Duration::from_millis(self.retry_ms[attempt - 1])).await;
                }
                match ctx
                    .http
                    .request_html(
                        url.clone(),
                        self.base,
                        self.user_agent,
                        self.cache_control,
                        form,
                        self.max_bytes,
                    )
                    .await
                {
                    Ok(body) if body.status == 200 => return Ok(body),
                    Ok(_) => continue,
                    Err(pansou_net::Error::Http(error))
                        if attempt < self.retry_ms.len()
                            && error
                                .status()
                                .is_none_or(|status| !status.is_client_error()) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Err(PluginError::Invalid)
        };
        timeout(Duration::from_secs(self.seconds), request)
            .await
            .map_err(|_| PluginError::Timeout)?
    }
}

impl HtmlPlugin {
    pub(crate) fn from_source(
        name: &str,
        source: &'static HtmlSource,
        raw: &str,
    ) -> Result<Self, PluginError> {
        let method = match source.search {
            Search::Form => "POST",
            _ => "GET",
        };
        let rule: Rule = toml::from_str(raw).map_err(|_| PluginError::Invalid)?;
        let base = Url::parse(&rule.target)?;
        let (list_limit, detail_limit) = source.options.limits;
        if rule.schema_version != 1
            || rule.id != name
            || rule.output != source.output
            || (method == "POST" && rule.form.matches("{keyword}").count() != 1)
            || (source.options.bounded_magnets
                && !(1..=1024).contains(&rule.max_magnets_per_detail))
            || (source.output == "magnet" && rule.fallback_content.is_empty())
            || !super::valid_header(&rule.user_agent)
            || rule.path.is_empty()
            || rule.content.len() > 16
            || rule.method != method
            || !rule.encoding.eq_ignore_ascii_case(source.encoding.name())
            || rule.selector != "dom_query@0.30.1"
            || rule.content.is_empty()
            || rule.max_pages != 1
            || rule.empty != "empty_container"
            || !(rule.parse_error == "fail_batch"
                || (source.options.independent_details
                    && rule.parse_error == "keep_verified_details"))
            || !(1..=3).contains(&rule.max_attempts)
            || !(1..=30).contains(&rule.timeout_seconds)
            || !(1..=list_limit).contains(&rule.max_response_bytes)
            || !(1..=detail_limit).contains(&rule.max_detail_bytes)
            || !(1..=50).contains(&rule.max_details)
            || !(1..=8).contains(&rule.detail_concurrency)
            || !matches!(base.scheme(), "http" | "https")
            || !super::valid_target(&base, &base.join(&rule.path)?)
        {
            return Err(PluginError::Invalid);
        }
        Ok(Self {
            source,
            version: super::sha256_hex(raw).into(),
            rule: Arc::new(rule),
            base,
        })
    }

    pub(crate) fn replay(&self) -> Result<(), PluginError> {
        let options = &self.source.options;
        let mut fixture: Replay = serde_json::from_str(self.source.fixture)?;
        (options.prepare_replay)(&mut fixture, &self.base)?;
        let decode = |text: &str, limit: usize| {
            let (bytes, _, errors) = self.source.encoding.encode(text);
            if errors || bytes.len() > limit {
                return Err(PluginError::Invalid);
            }
            self.document(&bytes)
        };
        let listing = decode(&fixture.listing, self.rule.max_response_bytes)?;
        let detail = decode(&fixture.detail, self.rule.max_detail_bytes)?;
        let keyword = options.replay_keyword;
        let mut results = Vec::new();
        for item in self.list(&listing, keyword)? {
            for mut row in self.detail_with_tags(&detail, item, None)? {
                // The Go fixtures capture local wall time in UTC.
                if options.replay_local_dates {
                    row.datetime = OffsetDateTime::parse(&row.datetime, &Rfc3339)
                        .map_err(|_| PluginError::Invalid)?
                        .replace_offset(UtcOffset::UTC)
                        .format(&Rfc3339)
                        .map_err(|_| PluginError::Invalid)?;
                }
                results.push(row);
            }
        }
        super::compare_fixture(results, fixture.results)
    }

    pub(crate) fn document(&self, bytes: &[u8]) -> Result<Document, PluginError> {
        document(bytes, self.source.encoding)
    }

    pub(crate) fn list(&self, doc: &Document, keyword: &str) -> Result<Vec<Item>, PluginError> {
        let rule = &self.rule;
        let parse = match self.source.listing {
            Listing::Rows(parse) => parse,
            Listing::Custom(list) => {
                return list(
                    doc,
                    &self.base,
                    &rule.container.0,
                    [&rule.items.0, &rule.anchor.0],
                    rule.max_details,
                );
            }
        };
        let options = &self.source.options;
        if doc.select_single_matcher(&rule.container.0).is_empty() {
            if rule.output == "duoduo"
                && doc.select_single_matcher(&rule.items.0).is_empty()
                && super::mirror_catalog::empty_search(doc)
            {
                return Ok(Vec::new());
            }
            return Err(PluginError::Invalid);
        }
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        let nodes = doc.select_matcher(&rule.items.0);
        let mut filtered = false;
        for node in nodes.iter() {
            let mut anchor = node.select_single_matcher(&rule.anchor.0);
            if anchor.is_empty() && rule.output == "magnet" {
                anchor = node.select_single("a[href]");
            }
            let title = (options.title)(&anchor);
            let href = anchor.attr_or("href", "");
            if title.is_empty() || href.trim().is_empty() {
                continue;
            }
            let url = self.base.join(href.trim())?;
            if url.origin() != self.base.origin() || seen.contains(&url) {
                continue;
            }
            let mut item = Item {
                url,
                row: Record {
                    title,
                    ..Default::default()
                },
            };
            let Row::Keep(date) = parse(self, &mut item, &node, &href)? else {
                continue;
            };
            if options.filter_by_title && !item.row.title.to_lowercase().contains(keyword) {
                filtered = true;
                continue;
            }
            if options.unique_ids
                && items
                    .iter()
                    .any(|other: &Item| other.row.unique_id == item.row.unique_id)
            {
                continue;
            }
            if item.url.origin() != self.base.origin() || !seen.insert(item.url.clone()) {
                continue;
            }
            item.row.datetime = date.unwrap_or_else(|| {
                OffsetDateTime::now_utc()
                    .format(&Rfc3339)
                    .unwrap_or_default()
            });
            items.push(item);
            if items.len() == rule.max_details {
                break;
            }
        }
        if !filtered && items.is_empty() && !nodes.is_empty() {
            return Err(PluginError::Invalid);
        }
        Ok(items)
    }

    pub(crate) fn images(&self, nodes: &Selection<'_>) -> Vec<String> {
        let mut images = Vec::new();
        for node in nodes.iter() {
            let src = node.attr_or("src", "");
            if src.trim().is_empty() {
                continue;
            }
            let resolved = if self.source.options.https_images && src.trim().starts_with("//") {
                Url::parse(&format!("https:{}", src.trim()))
            } else {
                self.base.join(src.trim())
            };
            let Ok(url) = resolved else {
                continue;
            };
            if !matches!(url.scheme(), "http" | "https") || images.iter().any(|s| s == url.as_str())
            {
                continue;
            }
            if self.rule.output == "magnet" && url.as_str().to_ascii_lowercase().contains("logo") {
                continue;
            }
            images.push(url.to_string());
            if self.rule.output == "magnet" || images.len() >= 32 {
                break;
            }
        }
        images
    }

    #[cfg(test)]
    pub(crate) fn detail(&self, doc: &Document, item: Item) -> Result<Vec<Record>, PluginError> {
        self.detail_with_tags(doc, item, None)
    }

    fn detail_with_tags(
        &self,
        doc: &Document,
        item: Item,
        budget: Option<&mut pansou_core::MediaTagBudget>,
    ) -> Result<Vec<Record>, PluginError> {
        let content = self
            .rule
            .content
            .iter()
            .map(|css| doc.select_matcher(&css.0))
            .find(|node| !node.is_empty())
            .ok_or(PluginError::Invalid)?;
        (self.source.detail)(self, doc, &content, item, budget)
    }

    pub(crate) fn magnet_detail(
        &self,
        doc: &Document,
        content: &Selection<'_>,
        item: Item,
        budget: Option<&mut pansou_core::MediaTagBudget>,
    ) -> Result<Vec<Record>, PluginError> {
        let images = self.images(&doc.select("img[src]"));
        magnets(
            &self.rule,
            &doc.select("a[href]"),
            item,
            clean(&content.first().text()),
            images,
            budget,
        )
    }

    pub(crate) fn scoped_magnet_detail(
        &self,
        content: &Selection<'_>,
        item: Item,
        budget: Option<&mut pansou_core::MediaTagBudget>,
    ) -> Result<Vec<Record>, PluginError> {
        magnets(
            &self.rule,
            &content.select("a[href^='magnet:']"),
            item,
            clean(&content.select_single("p").text()),
            self.images(&content.select("img[src]")),
            budget,
        )
    }

    pub(crate) fn magnet_limit(&self) -> usize {
        self.rule.max_magnets_per_detail
    }

    async fn fetch(
        &self,
        ctx: &SearchContext,
        url: &Url,
        form: Option<&str>,
        detail: bool,
    ) -> Result<pansou_net::Body, PluginError> {
        let options = &self.source.options;
        let (max_bytes, attempts, seconds, cache_control) = if detail {
            (
                self.rule.max_detail_bytes,
                options.detail_attempts.unwrap_or(self.rule.max_attempts),
                options.detail_seconds.unwrap_or(self.rule.timeout_seconds),
                options.detail_cache_control,
            )
        } else {
            (
                self.rule.max_response_bytes,
                self.rule.max_attempts,
                self.rule.timeout_seconds,
                options.list_cache_control,
            )
        };
        HtmlRequest {
            base: &self.base,
            user_agent: &self.rule.user_agent,
            cache_control,
            max_bytes,
            retry_ms: &options.retry_ms[..attempts - 1],
            seconds,
        }
        .fetch(ctx, url, form)
        .await
    }

    async fn fetch_list(
        &self,
        ctx: &SearchContext,
        keyword: &str,
    ) -> Result<Vec<Item>, PluginError> {
        let mut url = self.base.join(&self.rule.path)?;
        let form = match self.source.search {
            Search::Form => {
                let query = escaped(keyword.trim(), self.source.encoding, true)?;
                Some(self.rule.form.replace("{keyword}", &query))
            }
            Search::Param(key) => {
                url.set_query(Some(&format!(
                    "{key}={}",
                    escaped(keyword, self.source.encoding, true)?
                )));
                None
            }
            Search::Get(build) => {
                build(&mut url, keyword, ctx)?;
                None
            }
        };
        let body = self.fetch(ctx, &url, form.as_deref(), false).await?;
        self.list(&self.document(&body.bytes)?, &keyword.to_lowercase())
    }

    async fn run(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        if let Some(mirrors) = self
            .source
            .options
            .mirrors
            .filter(|m| m.primary() == Some(self.base.as_str()))
        {
            return mirrors
                .first(ctx, |raw, attempt| async move {
                    let parser = Self {
                        base: Url::parse(raw)?,
                        ..self.clone()
                    };
                    parser.search_origin(ctx, keyword, attempt).await
                })
                .await;
        }
        self.search_origin(ctx, keyword, Attempt::default()).await
    }

    async fn search_origin(
        &self,
        ctx: &SearchContext,
        keyword: &str,
        attempt: Attempt,
    ) -> Result<(), PluginError> {
        let items = self.fetch_list(ctx, keyword).await?;
        let keyword = keyword.to_lowercase();
        let mut results = stream::iter(items)
            .map(|item| async move {
                let body = self.fetch(ctx, &item.url, None, true).await?;
                let doc = self.document(&body.bytes)?;
                self.detail_with_tags(&doc, item, ctx.tag_budget().as_deref_mut())
            })
            .buffer_unordered(self.rule.detail_concurrency);
        let mut failure = None;
        while let Some(result) = results.next().await {
            match result {
                Ok(mut rows) => {
                    if !self.source.options.filter_by_title {
                        rows.retain(|row| super::matches_keywords(row, &keyword));
                    }
                    if !rows.is_empty() {
                        attempt.publish(ctx, rows).await?;
                    }
                }
                Err(error) if error.stops_details(self.source.options.mirrors.is_some()) => {
                    return Err(error);
                }
                Err(error) => failure = Some(error),
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[async_trait]
impl AsyncPlugin for HtmlPlugin {
    fn name(&self) -> &str {
        &self.rule.id
    }
    fn priority(&self) -> u8 {
        self.source.options.priority
    }
    fn skip_service_filter(&self) -> bool {
        self.source.options.skip_service_filter
    }
    fn independent_details(&self) -> bool {
        self.rule.parse_error == "keep_verified_details"
    }
    fn cache_version(&self) -> &str {
        &self.version
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(PluginError::Cancelled),
            result = timeout_at(ctx.background_deadline, self.run(ctx, keyword)) => result.map_err(|_| PluginError::Timeout)?,
        }
    }
}

pub(crate) fn add_detail_link(
    links: &mut Vec<Link>,
    href: &str,
    aliases: &[&str],
    password: impl FnOnce(&Url) -> String,
) -> Result<(), PluginError> {
    let Ok(url) = Url::parse(href) else {
        return Ok(());
    };
    let host = url.host_str().unwrap_or_default();
    let host = host.strip_prefix("www.").unwrap_or(host);
    let supported = match host {
        "pan.quark.cn" | "drive.uc.cn" | "pan.baidu.com" | "aliyundrive.com" | "alipan.com"
        | "pan.xunlei.com" | "cloud.189.cn" | "115.com" | "123pan.com" | "caiyun.139.com"
        | "mypikpak.com" => true,
        _ => aliases.contains(&host),
    };
    if !supported || !matches!(url.scheme(), "http" | "https") {
        return Ok(());
    }
    if links.len() >= 256 {
        return Err(PluginError::Budget);
    }
    links.push(Link {
        kind: link_type(&url).into(),
        url: href.into(),
        password: password(&url),
        datetime: super::ZERO_TIME.into(),
        ..Default::default()
    });
    Ok(())
}

// The Go plugin uses FNV-1a in result IDs, including the full magnet URI.
fn fnv32(value: &str) -> u32 {
    value.bytes().fold(2166136261, |hash, b| {
        (hash ^ u32::from(b)).wrapping_mul(16777619)
    })
}

pub(crate) fn numeric_html_id(url: &Url) -> Option<&str> {
    static DETAIL_ID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"/([0-9]+)\.html?$").unwrap_or_else(|error| panic!("{error}"))
    });
    DETAIL_ID
        .captures(url.as_str())?
        .get(1)
        .map(|id| id.as_str())
}

fn magnets(
    rule: &Rule,
    anchors: &Selection<'_>,
    item: Item,
    mut text: String,
    images: Vec<String>,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    static BTIH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)btih:([a-z0-9]+)").unwrap_or_else(|error| panic!("{error}"))
    });
    let id = numeric_html_id(&item.url)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{:x}", fnv32(item.url.as_str())));
    if text.is_empty() {
        text.clone_from(&rule.fallback_content);
    }
    if text.len() > 500 {
        text.truncate(text.floor_char_boundary(500));
        text.push_str("...");
    }
    let mut seen = std::collections::HashMap::<String, usize>::new();
    let mut evidence = Vec::<Option<pansou_core::MediaEvidence>>::new();
    let mut rows = Vec::new();
    let mut bytes = 0;
    for anchor in anchors.iter() {
        let raw = anchor.attr_or("href", "");
        let url = raw.trim();
        if !url
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("magnet:?"))
        {
            continue;
        }
        let duplicate = seen.get(url).copied();
        if duplicate.is_some() && budget.is_none() {
            continue;
        }
        let mut subtitle = clean(&anchor.text());
        if subtitle.is_empty()
            && let Ok(uri) = Url::parse(url)
        {
            subtitle = uri
                .query_pairs()
                .find_map(|(k, v)| (k == "dn").then(|| clean(&v)))
                .unwrap_or_default();
        }
        if let Some(budget) = &mut budget {
            let tags = budget.read(&subtitle, 512);
            if let Some(index) = duplicate {
                evidence[index] =
                    Option::zip(evidence[index], tags).map(|(old, next)| old.combine(next));
                continue;
            }
            evidence.push(tags);
        }
        if rows.len() >= rule.max_magnets_per_detail {
            return Err(PluginError::Budget);
        }
        seen.insert(url.to_owned(), rows.len());
        let key = BTIH
            .captures(url)
            .map(|m| format!("{}-{:x}", m[1].to_ascii_lowercase(), fnv32(url)))
            .unwrap_or_else(|| rows.len().to_string());
        let unique_id = format!("{}-{id}-{key}", rule.id);
        let mut title = item.row.title.clone();
        if !subtitle.is_empty() {
            title.push_str(" - ");
            title.push_str(&subtitle);
        }
        let record = Record {
            message_id: unique_id.clone(),
            unique_id,
            datetime: item.row.datetime.clone(),
            title,
            content: text.clone(),
            links: vec![Link {
                kind: "magnet".into(),
                url: url.into(),
                work_title: item.row.title.clone(),
                datetime: "0001-01-01T00:00:00Z".into(),
                ..Default::default()
            }],
            images: images.clone(),
            ..Default::default()
        };
        bytes += record.payload_bytes();
        if bytes > 4 << 20 {
            return Err(PluginError::Budget);
        }
        rows.push(record);
    }
    for (row, evidence) in rows.iter_mut().zip(evidence) {
        // The raw download line is authoritative. A skipped target stays unknown.
        row.links[0].media_tags = evidence.unwrap_or_default().tags();
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::{HeaderMap, Uri},
        response::Redirect,
        routing::{get, post},
    };
    use serde_json::Value;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    #[derive(Deserialize)]
    struct Fixture {
        listing: String,
        detail: String,
        results: Vec<Value>,
    }

    #[tokio::test]
    async fn chinese_html_matches_go_with_one_attempt_permit()
    -> Result<(), Box<dyn std::error::Error>> {
        for name in ["5266ys", "dygang"] {
            let mut plugin = HtmlPlugin::builtin(name)?;
            let Fixture {
                listing,
                detail,
                mut results,
            } = serde_json::from_str(plugin.source.fixture)?;
            let encode = |text: &str| {
                let (bytes, _, errors) = plugin.source.encoding.encode(text);
                assert!(!errors);
                bytes.into_owned()
            };
            let listing = encode(&listing);
            let detail = encode(&detail);
            let app = Router::new()
                .route("/e/search/index.php", post(move |headers: HeaderMap, form: String| async move {
                    assert_eq!(headers["content-type"], "application/x-www-form-urlencoded");
                    if name == "dygang" {
                        assert_eq!(form, "tempid=1&tbname=article&keyboard=%C3%A8%B9%B7+%949%CF6&show=title%2Csmalltext&Submit=");
                    } else {
                    assert_eq!(form, "show=title%2Csmalltext&tempid=1&tbname=article&keyboard=%C3%A8%B9%B7+%949%CF6&submit=");
                    }
                    Redirect::to("/result")
                }))
                .route("/result",get(move || async move {listing}))
                .route("/movies/71.html",get(move || async move {detail}));
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            plugin.base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let (ctx, mut messages) = crate::common::test_context(name)?;
            plugin.search(&ctx, "猫狗 🐾").await?;
            let (source, rows) = messages.try_recv()?;
            assert_eq!(&*source, name);
            assert!(messages.try_recv().is_err());
            // Go's time.Local was UTC when the fixture was captured. Compare the local wall times.
            for (row, expected) in rows.iter().zip(&mut results) {
                let date = OffsetDateTime::parse(&row.datetime, &Rfc3339)?;
                assert_eq!(
                    date.replace_offset(UtcOffset::UTC).format(&Rfc3339)?,
                    expected["datetime"]
                );
                expected["datetime"] = Value::String(row.datetime.clone());
            }
            crate::common::compare_fixture(rows, Value::Array(results))?;
            assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
            assert_eq!(ctx.http.limits().available_attempts(), 1);
            server.abort();
        }
        Ok(())
    }

    #[tokio::test]
    async fn utf8_detail_sites_match_go_with_one_permit() -> Result<(), Box<dyn std::error::Error>>
    {
        for name in ["duoduo", "dyyjpro", "jutoushe", "kkv"] {
            let mut plugin = HtmlPlugin::builtin(name)?;
            let fixture: Value = serde_json::from_str(plugin.source.fixture)?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let base = format!("http://{}/", listener.local_addr()?);
            let listing = fixture["html"]
                .as_str()
                .ok_or(PluginError::Invalid)?
                .replace(plugin.base.as_str(), &base);
            plugin.base = Url::parse(&base)?;
            let detail = fixture["detail"]
                .as_str()
                .ok_or(PluginError::Invalid)?
                .to_owned();
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
                assert_eq!(headers["referer"], base);
                assert_eq!(
                    headers.contains_key("cache-control"),
                    name == "duoduo" && uri.path().contains("/search/")
                );
                let body = if counter.fetch_add(1, Ordering::Relaxed) == 0 {
                    let path = match name {
                        "kkv" => "/?s=",
                        "duoduo" => "/index.php/vod/search/wd/",
                        "dyyjpro" => "/?cat=&s=",
                        _ => "/search/?keyword=",
                    };
                    let suffix = if name == "duoduo" { ".html" } else { "" };
                    assert_eq!(uri.to_string(), format!("{path}%E4%BB%99%E9%80%86{suffix}"));
                    listing.clone()
                } else {
                    assert!(matches!(
                        uri.to_string().as_str(),
                        "/index.php/vod/detail/id/123.html"
                            | "/173.html"
                            | "/?p=31"
                            | "/dm/8100.html"
                            | "/film/test"
                    ));
                    detail.clone()
                };
                async move { body }
            }));
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let (ctx, mut messages) = crate::common::test_context(name)?;
            plugin.search(&ctx, "仙逆").await?;
            let mut results = Vec::new();
            while let Ok((_, rows)) = messages.try_recv() {
                results.extend(rows);
            }
            results.sort_by(|a, b| a.unique_id.cmp(&b.unique_id));
            if name == "jutoushe" {
                let date = OffsetDateTime::parse(&results[0].datetime, &Rfc3339)?;
                results[0].datetime = date.replace_offset(UtcOffset::UTC).format(&Rfc3339)?;
            }
            let mut expected = fixture["results"].clone();
            if name == "duoduo" {
                crate::common::mirror_catalog::replay_passwords(&mut expected)?;
            }
            crate::common::compare_fixture(results, expected)?;
            assert_eq!(
                calls.load(Ordering::Relaxed),
                if name == "jutoushe" { 3 } else { 2 }
            );
            assert_eq!(ctx.http.limits().reserved_bytes(), (0, 0));
            assert_eq!(ctx.http.limits().available_attempts(), 1);
            server.abort();
        }
        Ok(())
    }

    #[test]
    fn repeated_magnet_keeps_only_uncontested_declarations() -> Result<(), PluginError> {
        let plugin = HtmlPlugin::builtin("dygang")?;
        let doc = Document::from(concat!(
            "<a href='magnet:?xt=urn:btih:abcd'>60.1080p.HD国语中字</a>",
            "<a href='magnet:?xt=urn:btih:abcd'>60.2160p.HD国语中字</a>",
            "<a href='magnet:?xt=urn:btih:abcd'>60.1080p.HD国语中字</a>",
        ));
        let item = Item {
            url: plugin.base.clone(),
            row: Record::default(),
        };
        pansou_core::MediaTagBudget::warm_up();
        let rows = magnets(
            &plugin.rule,
            &doc.select("a[href]"),
            item,
            String::new(),
            vec![],
            Some(&mut Default::default()),
        )?;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].links[0].media_tags.names().collect::<Vec<_>>(),
            ["国语", "中字"]
        );
        Ok(())
    }

    #[test]
    fn long_series_respect_both_row_and_byte_budgets() -> Result<(), PluginError> {
        let html = (0..1025)
            .map(|i| format!(r#"<a href="magnet:?xt=urn:btih:{i}">Episode {i}</a>"#))
            .collect::<Vec<_>>();
        let series = Document::from(html[..300].concat().as_str());
        let oversized = Document::from(html.concat().as_str());
        for name in ["dygang", "5266ys"] {
            let plugin = HtmlPlugin::builtin(name)?;
            let item = || Item {
                url: plugin.base.clone(),
                row: Record {
                    title: "仙逆".into(),
                    ..Default::default()
                },
            };
            let rows = plugin.detail(&series, item())?;
            assert_eq!(rows.len(), 300);
            assert_eq!(rows[299].title, "仙逆 - Episode 299");
            assert!(matches!(
                plugin.detail(&oversized, item()),
                Err(PluginError::Budget)
            ));
            assert!(matches!(
                magnets(
                    &plugin.rule,
                    &series.select("a[href]"),
                    item(),
                    String::new(),
                    vec!["x".repeat(16384)],
                    None,
                ),
                Err(PluginError::Budget)
            ));
        }
        Ok(())
    }
}
