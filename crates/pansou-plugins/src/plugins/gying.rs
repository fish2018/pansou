use crate::common::{
    AsyncPlugin, PluginError, SearchContext, ZERO_TIME,
    accounts::{self, Change, Credentials, Protocol, Spec},
    bounded_list,
    html::CHROME_124,
    management::Registration,
    session::{add_link, format_time},
    utc_datetime,
};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use num_bigint::BigUint;
use pansou_core::{Record, message_links, parse_link};
use pansou_net::{Body, Error, Http, LoginSession};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::HashSet,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use time::{Month, OffsetDateTime};
use tokio::{
    sync::{Mutex, Semaphore},
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;
use url::{Url, form_urlencoded};
use zeroize::Zeroizing;

pub struct Gying {
    site: GyingSite,
    expired: CancellationToken,
    scope: [u8; 16],
}

impl Gying {
    pub fn new(cookie: &str, scope: [u8; 16]) -> Result<Self, PluginError> {
        Ok(Self {
            site: GyingSite::new(Some(cookie))?,
            expired: CancellationToken::new(),
            scope,
        })
    }

    async fn get<T>(
        &self,
        http: &Http,
        path: &str,
        parse: impl FnOnce(&str) -> Result<T, PluginError>,
    ) -> Result<T, PluginError> {
        let body = self.site.request(http, path, None).await?;
        let raw = std::str::from_utf8(&body.bytes).map_err(|_| PluginError::Invalid)?;
        check_login(raw)?;
        parse(raw)
    }

    async fn detail(&self, ctx: &SearchContext, item: Item) -> Result<Option<Record>, PluginError> {
        // Without a tab the site returns a literal 0, even for populated resources.
        let path = format!("/res/downurl/{}/{}", item.kind, item.id);
        let pan = format!("{path}?tab=pan");
        let bt = format!("{path}?tab=bt");
        let (pan, bt) = tokio::join!(
            self.get(&ctx.http, &pan, Detail::parse),
            self.get(&ctx.http, &bt, Detail::parse),
        );
        Ok(detail_record(
            item,
            Detail::merge(pan, bt)?,
            ctx.tag_budget().as_deref_mut(),
        ))
    }

    async fn search_items(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([("q", keyword), ("type", "0"), ("mode", "2")])
            .finish();
        let items = self
            .get(&ctx.http, &format!("/search?{query}"), |raw| {
                items(raw, keyword)
            })
            .await?;
        let mut pending = stream::iter(items)
            .map(|item| self.detail(ctx, item))
            .buffer_unordered(4);
        let mut failure = None;
        while let Some(result) = pending.next().await {
            match result {
                Ok(Some(row)) => ctx.publish(vec![row]).await?,
                Ok(None) => (),
                Err(
                    err @ (PluginError::Network(Error::SessionExpired) | PluginError::Protected),
                ) => return Err(err),
                Err(err) => failure = Some(err),
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[derive(Deserialize)]
struct SearchData {
    l: Option<SearchList>,
}

#[derive(Deserialize)]
#[serde(default)]
#[derive(Default)]
struct SearchList {
    #[serde(deserialize_with = "bounded_list")]
    title: Vec<String>,
    #[serde(rename = "d", deserialize_with = "bounded_list")]
    kinds: Vec<String>,
    #[serde(rename = "i", deserialize_with = "bounded_list")]
    ids: Vec<String>,
    #[serde(deserialize_with = "bounded_list")]
    info: Vec<String>,
    #[serde(deserialize_with = "bounded_list")]
    year: Vec<u16>,
    #[serde(rename = "daoyan", deserialize_with = "bounded_list")]
    directors: Vec<String>,
    #[serde(rename = "zhuyan", deserialize_with = "bounded_list")]
    cast: Vec<String>,
}

struct Item {
    id: String,
    kind: String,
    title: String,
    info: String,
    tags: Vec<String>,
}

fn items(raw: &str, keyword: &str) -> Result<Vec<Item>, PluginError> {
    static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"_obj\s*\.\s*search\s*=\s*").unwrap_or_else(|error| panic!("{error}"))
    });
    let start = ASSIGNMENT.find(raw).ok_or(PluginError::Invalid)?.end();
    let mut json = serde_json::Deserializer::from_str(&raw[start..]).into_iter::<SearchData>();
    let data = json.next().ok_or(PluginError::Invalid)??;
    if !raw[start + json.byte_offset()..]
        .trim_start()
        .starts_with(';')
    {
        return Err(PluginError::Invalid);
    }
    let Some(list) = data.l else {
        return Ok(Vec::new());
    };
    let lower = keyword.to_lowercase();
    Ok(list
        .ids
        .into_iter()
        .zip(list.kinds)
        .zip(list.title)
        .enumerate()
        .filter_map(|(i, ((id, kind), title))| {
            let mut title = html_escape::decode_html_entities(title.trim()).into_owned();
            if kind.is_empty()
                || kind.len() > 12
                || !kind.bytes().all(|b| b.is_ascii_alphanumeric())
                || id.is_empty()
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                || !title.to_lowercase().contains(&lower)
            {
                return None;
            }
            let mut tags = Vec::new();
            if let Some(year) = list.year.get(i).filter(|year| **year > 0) {
                title.push_str(&format!("（{year}）"));
                tags.push(year.to_string());
            }
            let mut info = Vec::new();
            for (field, prefix) in [
                (&list.info, ""),
                (&list.directors, "导演: "),
                (&list.cast, "主演: "),
            ] {
                if let Some(value) = field.get(i).filter(|s| !s.trim().is_empty()) {
                    info.push(format!("{prefix}{value}"));
                }
            }
            Some(Item {
                title,
                id,
                kind,
                info: info.join(" | "),
                tags,
            })
        })
        .collect())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Detail {
    code: serde_json::Value,
    panlist: Option<PanList>,
    downlist: Option<DownList>,
}

impl Detail {
    fn parse(raw: &str) -> Result<Self, PluginError> {
        let raw = raw.trim();
        if matches!(raw, "" | "0") {
            return Ok(Self::default());
        }
        let detail: Self = serde_json::from_str(raw)?;
        if matches!(detail.code.as_u64(), Some(401 | 403))
            || matches!(detail.code.as_str(), Some("401" | "403"))
        {
            return Err(Error::SessionExpired.into());
        }
        Ok(detail)
    }

    fn merge(
        pan: Result<Self, PluginError>,
        bt: Result<Self, PluginError>,
    ) -> Result<Self, PluginError> {
        match (pan, bt) {
            (Err(PluginError::Network(Error::SessionExpired)), _)
            | (_, Err(PluginError::Network(Error::SessionExpired))) => {
                Err(Error::SessionExpired.into())
            }
            (Ok(mut pan), Ok(bt)) => {
                if pan.panlist.as_ref().is_none_or(|p| p.url.is_empty()) {
                    pan.panlist = bt.panlist;
                }
                if bt
                    .downlist
                    .as_ref()
                    .and_then(|d| d.list.as_ref())
                    .is_some_and(|m| !m.m.is_empty())
                {
                    pan.downlist = bt.downlist;
                }
                Ok(pan)
            }
            (Err(error), Ok(data)) | (Ok(data), Err(error)) => {
                if data.panlist.as_ref().is_some_and(|p| !p.url.is_empty())
                    || data
                        .downlist
                        .as_ref()
                        .and_then(|d| d.list.as_ref())
                        .is_some_and(|m| !m.m.is_empty())
                {
                    Ok(data)
                } else {
                    Err(error)
                }
            }
            (Err(error), Err(_)) => Err(error),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PanList {
    url: Vec<String>,
    p: Vec<String>,
    time: Vec<String>,
    name: Vec<String>,
}

#[derive(Deserialize)]
struct DownList {
    list: Option<Magnets>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Magnets {
    m: Vec<String>,
    t: Vec<String>,
    s: Vec<String>,
    n: Vec<String>,
}

fn time_label(raw: Option<&String>, now: OffsetDateTime) -> String {
    let Some(raw) = raw else {
        return ZERO_TIME.into();
    };
    let raw = raw.trim();
    let days = match raw {
        "今天" => Some(0),
        "昨天" => Some(1),
        _ => raw
            .strip_suffix("天前")
            .and_then(|n| n.parse::<u32>().ok())
            .map(i64::from),
    };
    if let Some(days) = days {
        let date = now.date().checked_sub(time::Duration::days(days));
        return format_time(date.map(|date| date.midnight().assume_offset(now.offset())));
    }
    let months = raw
        .strip_suffix("月前")
        .and_then(|n| n.parse::<u32>().ok())
        .or_else(|| {
            raw.strip_suffix("年前")?
                .parse::<u32>()
                .ok()?
                .checked_mul(12)
        });
    if let Some(months) = months {
        let today = now.date();
        let month_index = today.year() * 12 + i32::from(u8::from(today.month())) - 1;
        let date = i32::try_from(months)
            .ok()
            .and_then(|months| month_index.checked_sub(months))
            .and_then(|index| {
                let month = Month::try_from((index.rem_euclid(12) + 1) as u8).ok()?;
                time::Date::from_calendar_date(index.div_euclid(12), month, 1).ok()
            })
            .and_then(|date| date.checked_add(time::Duration::days(i64::from(today.day() - 1))));
        return format_time(date.map(|date| date.midnight().assume_offset(now.offset())));
    }
    let full = format!("{raw} 00:00:00");
    utc_datetime(if raw.len() == 10 { &full } else { raw })
}

fn work_title(title: &str, name: &str) -> String {
    let name = name.trim();
    let key = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase()
    };
    let base = title
        .rsplit_once('（')
        .filter(|(_, year)| {
            year.strip_suffix('）')
                .is_some_and(|s| s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()))
        })
        .map_or(title, |(base, _)| base);
    if name.is_empty() {
        title.into()
    } else if key(name).contains(&key(base)) {
        name.into()
    } else {
        format!("{title} - {name}")
    }
}

fn pan_message<'a>(raw: &'a str, password: Option<&String>) -> Cow<'a, str> {
    static TIANYI: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)https?://(?:content\.21cn\.com|(?:h5\.)?cloud\.189\.cn)/[^\s<>]*?[?&]sharecode=([a-z0-9]+)[^\s<>（(]*")
            .unwrap_or_else(|e| panic!("{e}"))
    });
    let mut text = TIANYI.replace(raw, "https://cloud.189.cn/t/$1");
    if let Some(value) = password
        .and_then(|p| p.rsplit(['：', ':', '=']).next())
        .map(str::trim)
        && (3..=32).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        text.to_mut().push_str(" 提取码：");
        text.to_mut().push_str(value);
    }
    text
}

fn detail_record(
    item: Item,
    data: Detail,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Option<Record> {
    let now = OffsetDateTime::now_utc()
        .to_offset(time::UtcOffset::from_hms(8, 0, 0).unwrap_or(time::UtcOffset::UTC));
    let mut links = Vec::new();
    let mut evidence = crate::common::media_tags::LinkEvidence::default();
    if let Some(pan) = data.panlist {
        for (i, raw) in pan.url.iter().take(512).enumerate() {
            let text = pan_message(raw, pan.p.get(i));
            for mut link in message_links(&text, &[], &item.title) {
                link.datetime = time_label(pan.time.get(i), now);
                if let Some(name) = pan.name.get(i).filter(|name| !name.trim().is_empty()) {
                    link.work_title = work_title(&item.title, name);
                }
                if let Some(budget) = &mut budget {
                    evidence.observe(
                        &link.url,
                        &link.password,
                        budget.read(pan.name.get(i).map_or("", String::as_str), 512),
                    );
                }
                add_link(&mut links, link);
            }
        }
    }
    if let Some(magnets) = data.downlist.and_then(|down| down.list) {
        let mut seen = HashSet::new();
        let mut tagged_hashes = std::collections::HashMap::<String, String>::new();
        for (i, hash) in magnets.m.iter().take(512).enumerate() {
            let hash = hash.trim();
            if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let hash = hash.to_ascii_lowercase();
            let name = magnets
                .t
                .get(i)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| magnets.s.get(i));
            if !seen.insert(hash.clone()) {
                if let (Some(budget), Some(url)) = (&mut budget, tagged_hashes.get(&hash)) {
                    evidence.observe(url, "", budget.read(name.map_or("", String::as_str), 512));
                }
                continue;
            }
            let mut url = Url::parse(&format!("magnet:?xt=urn:btih:{hash}")).ok()?;
            if let Some(name) = name {
                url.query_pairs_mut().append_pair("dn", name.trim());
            }
            if let Some(mut link) = parse_link(url.as_str(), "") {
                link.datetime = time_label(magnets.n.get(i), now);
                link.work_title =
                    name.map_or_else(|| item.title.clone(), |name| work_title(&item.title, name));
                if let Some(budget) = &mut budget {
                    evidence.observe(
                        &link.url,
                        &link.password,
                        budget.read(name.map_or("", String::as_str), 512),
                    );
                    tagged_hashes.insert(hash, link.url.clone());
                }
                add_link(&mut links, link);
            }
        }
    }
    if links.is_empty() {
        return None;
    }
    if budget.is_some() {
        evidence.apply(&mut links, None);
    }
    let datetime = links
        .iter()
        .map(|link| link.datetime.as_str())
        .filter(|datetime| *datetime != ZERO_TIME)
        .max()
        .map_or_else(|| format_time(Some(now)), str::to_owned);
    Some(Record {
        unique_id: format!("gying-{}-{}", item.kind, item.id),
        title: item.title,
        content: item.info,
        tags: item.tags,
        datetime,
        links,
        ..Default::default()
    })
}

#[async_trait]
impl AsyncPlugin for Gying {
    fn name(&self) -> &str {
        MANAGEMENT.name
    }
    fn retain_on_empty_refresh(&self) -> bool {
        true
    }
    fn cache_version(&self) -> &str {
        "2"
    }
    fn cache_scope(&self) -> Option<&[u8; 16]> {
        Some(&self.scope)
    }
    fn session_valid(&self) -> bool {
        !self.expired.is_cancelled()
    }
    fn revoke_session(&self) {
        self.expired.cancel();
    }
    fn independent_details(&self) -> bool {
        true
    }

    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let result = self
            .expired
            .run_until_cancelled(self.search_items(ctx, keyword))
            .await
            .ok_or(Error::SessionExpired)?;
        if matches!(result, Err(PluginError::Network(Error::SessionExpired))) {
            self.revoke_session();
        }
        result
    }
}

const HOST: &str = "www.xn--wcv59z.com";
const PROOF_ENDPOINT: &str = "/res/pow";

/// One cookie jar for the entire login (including manual verification) or signed-in search.
pub struct GyingSite {
    home: Url,
    session: LoginSession,
    verification: Mutex<()>,
    generation: AtomicU64,
}

impl GyingSite {
    pub fn new(cookie: Option<&str>) -> Result<Self, PluginError> {
        let home = Url::parse(&format!("https://{HOST}/"))?;
        Ok(Self {
            session: LoginSession::for_site(&home, cookie, 4 << 20)?,
            home,
            verification: Mutex::new(()),
            generation: AtomicU64::new(0),
        })
    }

    pub async fn finish_login(&self, http: &Http) -> Result<String, PluginError> {
        // A detail page can issue additional cookies. A guest-only response
        // explicitly contradicts a successful form submission.
        match self.request(http, "/mv/wkMn", None).await {
            Ok(body) => {
                let html = std::str::from_utf8(&body.bytes).map_err(|_| PluginError::Invalid)?;
                check_login(html)?;
            }
            Err(e @ PluginError::Network(Error::SessionExpired)) => return Err(e),
            Err(error) if self.session.cookie(&self.home, "BT_auth").is_none() => {
                return Err(error);
            }
            Err(_) => (),
        }
        let cookie = self.session.cookie_header(&self.home);
        if cookie.is_empty() {
            return Err(Error::SessionExpired.into());
        }
        Ok(cookie)
    }

    async fn send(
        &self,
        http: &Http,
        path: &str,
        form: Option<String>,
    ) -> Result<Body, PluginError> {
        let url = self.home.join(path)?;
        match http
            .login_request(&self.session, url, &[HOST], &self.home, CHROME_124, form)
            .await
        {
            Ok(body) if body.status == 200 => Ok(body),
            Ok(_) => Err(PluginError::Invalid),
            Err(Error::Http(e)) if matches!(e.status().map(|s| s.as_u16()), Some(401 | 403)) => {
                Err(Error::SessionExpired.into())
            }
            Err(Error::Http(e)) if e.status().is_some_and(|s| s.as_u16() == 429) => {
                Err(PluginError::RateLimited)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub async fn request(
        &self,
        http: &Http,
        path: &str,
        form: Option<String>,
    ) -> Result<Body, PluginError> {
        let generation = self.generation.load(Ordering::Acquire);
        let body = self.send(http, path, form.clone()).await?;
        let Some(challenge) = verification_page(&body.bytes)? else {
            return Ok(body);
        };
        drop(body);
        // Concurrent pan/bt requests can both see the same verification page.
        let guard = self.verification.lock().await;
        if self.generation.load(Ordering::Acquire) == generation {
            self.verify(http, path, challenge).await?;
            self.generation.fetch_add(1, Ordering::Release);
        }
        drop(guard);
        let body = self.send(http, path, form).await?;
        if verification_page(&body.bytes)?.is_some() {
            return Err(PluginError::Protected);
        }
        Ok(body)
    }

    async fn verify(
        &self,
        http: &Http,
        path: &str,
        challenge: Challenge,
    ) -> Result<(), PluginError> {
        let (endpoint, proof, id) = match challenge {
            Challenge::Remote => {
                let body = self.send(http, PROOF_ENDPOINT, None).await?;
                let proof =
                    serde_json::from_slice(&body.bytes).map_err(|_| PluginError::Protected)?;
                (PROOF_ENDPOINT, proof, None)
            }
            Challenge::Inline { id, proof } => (path, proof, Some(id)),
        };
        let y = proof.evaluate().await?;
        let data = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            if let Some(id) = id {
                form.append_pair("action", "verify").append_pair("id", &id);
            }
            form.append_pair("y", &y).finish()
        };
        let body = self.send(http, endpoint, Some(data)).await?;
        #[derive(Deserialize)]
        struct Confirmation {
            success: bool,
        }
        if !serde_json::from_slice::<Confirmation>(&body.bytes).is_ok_and(|r| r.success) {
            return Err(PluginError::Protected);
        }
        Ok(())
    }
}

fn check_login(raw: &str) -> Result<(), PluginError> {
    if raw.trim_start().starts_with('<')
        && [
            "_BT.PC.HTML('login')",
            "_BT.PC.HTML(\"login\")",
            "_BT.PC.HTML('nologin')",
            "_BT.PC.HTML(\"nologin\")",
            "未登录，访问受限",
        ]
        .iter()
        .any(|marker| raw.contains(marker))
    {
        return Err(Error::SessionExpired.into());
    }
    Ok(())
}

enum Challenge {
    Remote,
    Inline { id: String, proof: Proof },
}

fn verification_page(bytes: &[u8]) -> Result<Option<Challenge>, PluginError> {
    if !bytes.trim_ascii_start().starts_with(b"<") {
        return Ok(None);
    }
    let html = std::str::from_utf8(bytes).map_err(|_| PluginError::Invalid)?;
    if ![
        "安全验证",
        "正在确认你是不是机器人",
        "正在进行浏览器计算验证",
    ]
    .iter()
    .any(|text| html.contains(text))
    {
        return if html.contains("EO-Bot-Js-Token") {
            Err(PluginError::Protected)
        } else {
            Ok(None)
        };
    }
    static INLINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)const\s+json\s*=\s*(\{.*?\})\s*;\s*const\s+jss\s*=")
            .unwrap_or_else(|error| panic!("{error}"))
    });
    if let Some(data) = INLINE.captures(html) {
        #[derive(Deserialize)]
        struct InlineProof {
            id: String,
            #[serde(flatten)]
            proof: Proof,
        }
        let InlineProof { id, proof } =
            serde_json::from_str(&data[1]).map_err(|_| PluginError::Protected)?;
        if id.is_empty() || id.len() > 256 {
            return Err(PluginError::Protected);
        }
        return Ok(Some(Challenge::Inline { id, proof }));
    }
    if ["powSolve-", "pow.worker-", PROOF_ENDPOINT]
        .iter()
        .any(|s| html.contains(s))
    {
        return Ok(Some(Challenge::Remote));
    }
    if html.contains("浏览器安全验证") {
        return Err(PluginError::Protected);
    }
    Ok(None)
}

#[derive(Deserialize)]
struct Proof {
    #[serde(rename = "N")]
    modulus: String,
    x: String,
    t: u32,
}

impl Proof {
    async fn evaluate(self) -> Result<String, PluginError> {
        // Follow the site's published client workload and minimum wait. Bound both
        // the input and the number of CPU jobs independently of HTTP concurrency.
        static JOBS: Semaphore = Semaphore::const_new(1);
        if !(1..=500_000).contains(&self.t) || self.modulus.len() > 1024 || self.x.len() > 1024 {
            return Err(PluginError::Protected);
        }
        let modulus = BigUint::parse_bytes(self.modulus.as_bytes(), 16)
            .filter(|n| n.bits() > 1 && n.bit(0))
            .ok_or(PluginError::Protected)?;
        let x = BigUint::parse_bytes(self.x.as_bytes(), 16).ok_or(PluginError::Protected)?;
        let permit = JOBS.acquire().await.map_err(|_| PluginError::Cancelled)?;
        let earliest = Instant::now() + Duration::from_secs(3);
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let exponent = BigUint::from(1u8) << self.t;
            x.modpow(&exponent, &modulus).to_str_radix(16)
        })
        .await
        .map_err(|_| PluginError::Invalid)?;
        sleep_until(earliest).await;
        Ok(result)
    }
}

const GYING_URL: &str = "https://教父.com";
const GYING_HOSTS: &[&str] = &[HOST, "xn--wcv59z.com"];

fn valid_gying_url(input: &str) -> bool {
    let input = input.trim();
    let input = if input.contains("://") {
        input.to_owned()
    } else {
        format!("https://{input}")
    };
    Url::parse(&input).is_ok_and(|url| {
        url.scheme() == "https"
            && url.port().is_none()
            && url.path() == "/"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url
                .host_str()
                .is_some_and(|host| GYING_HOSTS.contains(&host))
    })
}

const CAPTCHA: &str = "/res/captcha/2";
const WIDTH: u16 = 350;
const HEIGHT: u16 = 200;
const TTL: Duration = Duration::from_secs(600);
const EXPIRED: &str = "验证码会话已过期，请重新登录";

struct Pending {
    site: GyingSite,
    username: String,
    password: Zeroizing<String>,
    expires: Instant,
    captcha_id: String,
    points: usize,
}

#[derive(Deserialize)]
struct Image {
    #[serde(default, rename = "type")]
    kind: String,
    img: String,
    text_img: Vec<String>,
}

impl Image {
    fn into_json(self) -> Result<Value> {
        let kind = match self.kind.as_str() {
            "" | "jpeg" | "jpg" => "jpeg",
            "png" => "png",
            "webp" => "webp",
            _ => anyhow::bail!("观影验证码图片格式不支持"),
        };
        ensure!(
            !self.img.is_empty()
                && !self.text_img.is_empty()
                && self.text_img.iter().all(|s| !s.is_empty()),
            "观影验证码图片不完整，请换一张"
        );
        let glyphs: Vec<_> = self
            .text_img
            .into_iter()
            .map(|data| format!("data:image/png;base64,{data}"))
            .collect();
        Ok(
            json!({ "type": kind, "img": format!("data:image/{kind};base64,{}", self.img),
            "text_img": glyphs, "width": WIDTH, "height": HEIGHT }),
        )
    }
}

fn accepted(response: &Value) -> bool {
    response["code"] == 200 || response["code"] == "200"
}

fn valid_points(info: &str, expected: usize) -> bool {
    let mut parts = info.split(';');
    let points = parts.next().unwrap_or_default();
    let mut dimension = || parts.next().and_then(|v| v.parse::<u16>().ok());
    if dimension() != Some(WIDTH) || dimension() != Some(HEIGHT) || parts.next().is_some() {
        return false;
    }
    let mut count = 0;
    for point in points.split('-') {
        let Some((x, y)) = point.split_once(',') else {
            return false;
        };
        if !x.parse::<u16>().is_ok_and(|x| x < WIDTH) || !y.parse::<u16>().is_ok_and(|y| y < HEIGHT)
        {
            return false;
        }
        count += 1;
    }
    count == expected && expected > 0
}

impl Pending {
    fn new(username: String, password: String) -> Result<Self> {
        let password = Zeroizing::new(password);
        let username = username.trim();
        ensure!(
            !username.is_empty()
                && username.len() <= 256
                && !password.is_empty()
                && password.len() <= 1024,
            "请填写有效的用户名和密码"
        );
        Ok(Self {
            site: GyingSite::new(None)?,
            username: username.into(),
            password,
            captcha_id: String::new(),
            points: 0,
            expires: Instant::now() + TTL,
        })
    }

    fn matches(&self, id: Option<&str>) -> bool {
        // The original management client sends only the account hash.
        id.is_none_or(|v| v == self.captcha_id)
    }

    async fn refresh(&mut self, http: &Http) -> Result<Value> {
        let body = self
            .site
            .request(http, CAPTCHA, Some(String::new()))
            .await?;
        let image: Image =
            serde_json::from_slice(&body.bytes).context("观影验证码响应无效，请重试")?;
        let points = image.text_img.len();
        let image = image.into_json()?;
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|_| anyhow::anyhow!("生成验证码编号失败"))?;
        self.captcha_id = hex::encode(id);
        self.points = points;
        self.expires = Instant::now() + TTL;
        Ok(json!({"captcha_required": true, "captcha_id": self.captcha_id, "captcha": image}))
    }

    /// None means the site requires another manual verification in this same session.
    async fn login(&self, http: &Http, info: Option<&str>) -> Result<Option<Credentials>> {
        if let Some(info) = info {
            ensure!(
                valid_points(info, self.points),
                "请按顺序点选全部验证码字符"
            );
            let form = form_urlencoded::Serializer::new(String::new())
                .extend_pairs([("do", "check"), ("info", info)])
                .finish();
            let body = self.site.request(http, CAPTCHA, Some(form)).await?;
            if !accepted(&serde_json::from_slice(&body.bytes)?) {
                return Ok(None);
            }
        } else {
            self.site.request(http, "/", None).await?;
        }
        let form = form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("code", info.unwrap_or_default()),
                ("siteid", "1"),
                ("dosubmit", "1"),
                ("cookietime", "10506240"),
                ("username", self.username.as_str()),
                ("password", self.password.as_str()),
            ])
            .finish();
        let response: Value = {
            let body = self.site.request(http, "/user/login", Some(form)).await?;
            serde_json::from_slice(&body.bytes).context("观影登录响应格式无效")?
        };
        if !accepted(&response) {
            if response.get("captcha").is_some()
                || response["msg"]
                    .as_str()
                    .is_some_and(|msg| msg.contains("验证码"))
            {
                return Ok(None);
            }
            anyhow::bail!("观影登录失败，请检查用户名和密码");
        }
        let cookie = self.site.finish_login(http).await?;
        Ok(Some(Credentials {
            cookie,
            mobile_cookie: None,
            targets: String::new(),
        }))
    }
}

pub(super) const MANAGEMENT: Registration = accounts::register::<Pending>();

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    GetConfig,
    UpdateConfig {
        base_url: String,
    },
    Login {
        username: String,
        password: String,
    },
    CaptchaRefresh {
        captcha_id: Option<String>,
    },
    CaptchaSubmit {
        info: String,
        captcha_id: Option<String>,
    },
    CaptchaCancel {
        captcha_id: Option<String>,
    },
}

impl Pending {
    fn current<'a>(pending: &'a mut Option<Self>, id: Option<&str>) -> Result<&'a mut Self> {
        let login = pending
            .as_mut()
            .filter(|p| p.expires > Instant::now())
            .context(EXPIRED)?;
        ensure!(login.matches(id), "验证码已更换，请使用最新图片");
        Ok(login)
    }

    fn activate(username: String, credentials: Credentials) -> Change {
        let data = json!({"status":"active", "username":username, "captcha_required":false});
        Change::Login(credentials, username, data)
    }
}

#[async_trait]
impl Protocol for Pending {
    const SPEC: Spec = Spec {
        name: "gying",
        default_salt: "pansou_gying_secret_2025",
        display: "username",
        days: 121,
        invalid_credentials: "请填写观影站点的 Cookie",
        from_env: || Credentials::from_env("GYING_COOKIE", None, None),
        build: |credentials, scope| Ok(Arc::new(Gying::new(credentials.cookie.trim(), scope)?)),
    };
    type Action = Action;

    fn expires(&self) -> Instant {
        self.expires
    }

    async fn handle(
        http: &Http,
        pending: &mut Option<Self>,
        _logged_in: bool,
        _display: &str,
        action: Action,
    ) -> Result<Change> {
        let data = match action {
            Action::GetConfig => json!({"base_url": GYING_URL}),
            Action::UpdateConfig { base_url } => {
                ensure!(valid_gying_url(&base_url), "观影当前站点地址为 {GYING_URL}");
                json!({"base_url": GYING_URL})
            }
            Action::Login { username, password } => {
                let mut login = Self::new(username, password)?;
                *pending = None;
                if let Some(credentials) = login.login(http, None).await? {
                    return Ok(Self::activate(login.username, credentials));
                }
                let data = login.refresh(http).await?;
                *pending = Some(login);
                data
            }
            Action::CaptchaRefresh { captcha_id } => {
                Self::current(pending, captcha_id.as_deref())?
                    .refresh(http)
                    .await?
            }
            Action::CaptchaSubmit { info, captcha_id } => {
                let login = Self::current(pending, captcha_id.as_deref())?;
                if let Some(credentials) = login.login(http, Some(&info)).await? {
                    return Ok(Self::activate(login.username.clone(), credentials));
                }
                let mut data = login.refresh(http).await?;
                data["retry"] = json!(true);
                data
            }
            Action::CaptchaCancel { captcha_id } => {
                if pending
                    .as_ref()
                    .is_some_and(|p| p.matches(captcha_id.as_deref()))
                {
                    *pending = None;
                }
                json!({"captcha_required": false})
            }
        };
        Ok(Change::Reply(data))
    }

    fn check_search(response: &pansou_core::SearchResponse) -> Result<()> {
        if response.results.is_empty() {
            ensure!(
                !response.sources.get("plugin").is_some_and(|s| matches!(
                    s.state,
                    "failed" | "timed_out" | "running" | "budget_exhausted"
                )),
                "观影搜索未完成，请稍后重试或重新登录"
            );
        }
        Ok(())
    }

    fn message(data: &Value) -> &'static str {
        if data["retry"] == true {
            "验证码未通过，请按顺序重新点选"
        } else if data["captcha_required"] == true {
            "请按顺序点选验证码"
        } else {
            "操作成功"
        }
    }

    fn error(error: &anyhow::Error) -> String {
        if let Some(error) = error.downcast_ref::<PluginError>() {
            return match error {
                PluginError::Protected => "观影站点的浏览器验证未通过，请稍后重试",
                PluginError::Network(Error::SessionExpired) => "观影会话已失效，请重新登录",
                PluginError::RateLimited => "观影请求过于频繁，请稍后重试",
                PluginError::Network(_) | PluginError::Timeout => "连接观影站点失败，请稍后重试",
                _ => "观影站点响应异常，请重试",
            }
            .into();
        }
        accounts::error_message(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gying_joins_tabs_and_deduplicates_hashes() -> Result<(), PluginError> {
        let list = r#"_obj.search = {"l":{"title":["仙逆","仙逆2"],"year":[2025],"d":["ac"],"i":["A1","A2"]}};"#;
        let mut rows = items(list, "仙逆")?;
        assert_eq!(rows.len(), 1);
        let pan = Detail::parse(
            r#"{"code":200,"panlist":{"url":["https://pan.quark.cn/s/id","https://content.21cn.com/image?shareCode=Xn8（访问码：1234）"],"p":["提取码：gy12"],"name":["仙逆 4K"]}}"#,
        );
        let bt = Detail::parse(
            r#"{"downlist":{"list":{"m":["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"],"t":["高清","重复"]}}}"#,
        );
        let row = detail_record(rows.remove(0), Detail::merge(pan, bt)?, None)
            .ok_or(PluginError::Invalid)?;
        assert_eq!(row.links.len(), 3);
        assert_eq!(row.links[0].work_title, "仙逆 4K");
        assert_eq!(row.links[0].password, "gy12");
        assert_eq!(row.links[1].url, "https://cloud.189.cn/t/Xn8");
        assert_eq!(row.links[1].password, "1234");
        assert_eq!(row.links[2].kind, "magnet");
        Ok(())
    }

    #[test]
    fn gying_keeps_a_good_tab_but_honors_expiry() -> Result<(), PluginError> {
        let pan = || Detail::parse(r#"{"panlist":{"url":["https://drive.uc.cn/s/id"]}}"#);
        for bt in [
            Detail::parse(" 0 "),
            Detail::parse(""),
            Err(PluginError::Timeout),
        ] {
            assert!(Detail::merge(pan(), bt)?.panlist.is_some());
        }
        assert!(matches!(
            Detail::merge(pan(), Detail::parse(r#"{"code":"403"}"#)),
            Err(PluginError::Network(Error::SessionExpired))
        ));
        assert!(check_login("<title>未登录，访问受限</title>").is_err());
        Ok(())
    }
    #[test]
    fn gying_manual_verification() -> Result<()> {
        assert!(accepted(&json!({"code":"200"})));
        assert!(!accepted(&json!({"code":403})));
        let image: Image =
            serde_json::from_value(json!({"img":"YQ==", "text_img":["Yg==", "Yw=="]}))?;
        let image = image.into_json()?;
        assert_eq!(image["img"], "data:image/jpeg;base64,YQ==");
        assert_eq!(image["text_img"][0], "data:image/png;base64,Yg==");
        assert!(valid_points("0,1-349,199;350;200", 2));
        for invalid in [
            "0,1;350;200",
            "1,2-350,1;350;200",
            "1,2-3,4;700;400",
            "1,2-3,4;350;200;extra",
        ] {
            assert!(!valid_points(invalid, 2));
        }
        Ok(())
    }

    #[tokio::test]
    async fn gying_pending_is_temporary_and_activation_survives_restart() -> Result<()> {
        let login = || Pending::new("demo".into(), "never-persist-me".into());
        let mut pending = Some(login()?);
        assert!(Pending::current(&mut pending, Some("stale")).is_err());
        let http = Http::new(1)?;
        Pending::handle(
            &http,
            &mut pending,
            false,
            "",
            Action::CaptchaCancel { captcha_id: None },
        )
        .await?;
        assert!(pending.is_none());
        let mut expired = login()?;
        expired.expires = Instant::now();
        assert!(Pending::current(&mut Some(expired), None).is_err());
        accounts::tests::check_activation(
            login()?,
            Pending::activate(
                "demo".into(),
                Credentials {
                    cookie: "sid=fixture".into(),
                    mobile_cookie: None,
                    targets: String::new(),
                },
            ),
        )
        .await
    }
}
