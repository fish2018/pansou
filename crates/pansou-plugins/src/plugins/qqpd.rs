use crate::common::{
    AsyncPlugin, PluginError, SearchContext,
    accounts::{self, Credentials, Spec},
    datetime_or_now,
    management::Registration,
    qr::{QrCode, QrLogin, Scan, UA, timestamp_ms},
    session::{JSON, Session},
};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, stream};
use pansou_core::{Record, csv, message_links_with_tags};
use pansou_net::{Body, Http, LoginSession, SessionPost};
use prost::Message;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use time::OffsetDateTime;
use url::Url;

const BASE: &str = "https://pd.qq.com/";
const API: &str = "qunng/guild/gotrpc/auth/";
const RESOLVE: &str = "trpc.group_pro.cmd0x907e.Cmd0x907e/HandleProcess?forGuildId=1";
const SEARCH: &str = "trpc.group_pro.in_guild_search_svr.InGuildSearch/NewSearch";
const MAX_ENCODED_CONTENT: usize = 256 * 1024;

// The search response flattens link labels into content. The link targets
// are preserved in ori_contents, a base64-encoded protobuf.
#[derive(Message)]
struct RichFeed {
    #[prost(message, optional, tag = "6")]
    body: Option<RichBody>,
}

#[derive(Message)]
struct RichBody {
    #[prost(message, repeated, tag = "1")]
    elements: Vec<RichElement>,
}

#[derive(Message)]
struct RichElement {
    #[prost(message, optional, tag = "5")]
    link: Option<RichLink>,
}

#[derive(Message)]
struct RichLink {
    #[prost(string, tag = "1")]
    url: String,
    #[prost(string, tag = "2")]
    label: String,
}

fn rich_body(encoded: &str) -> Option<RichBody> {
    if encoded.len() > MAX_ENCODED_CONTENT {
        return None;
    }
    let bytes = STANDARD.decode(encoded).ok()?;
    RichFeed::decode(bytes.as_slice()).ok()?.body
}

pub struct Qqpd {
    session: Session,
    targets: Vec<String>,
    guild_ids: moka::future::Cache<String, String>,
    bkn: String,
    scope: [u8; 16],
}

fn numeric_id(id: &str) -> bool {
    matches!(id.as_bytes().first(), Some(b'1'..=b'9')) && id.parse::<u64>().is_ok()
}

fn bkn(key: &str) -> u32 {
    key.bytes().fold(5381_u32, |hash, byte| {
        hash.wrapping_mul(33).wrapping_add(byte.into())
    }) & 0x7fff_ffff
}

impl Qqpd {
    pub fn new(cookie: &str, channels: &str, scope: [u8; 16]) -> Result<Self, PluginError> {
        let key = cookie
            .split(';')
            .filter_map(|pair| pair.trim().split_once('='))
            .find_map(|(name, value)| (name == "p_skey" && !value.is_empty()).then_some(value))
            .ok_or(PluginError::Invalid)?;
        let mut targets = csv(channels);
        targets.sort_unstable();
        targets.dedup();
        if targets.is_empty()
            || targets
                .iter()
                .any(|id| !numeric_id(id) && !id.strip_prefix("pd").is_some_and(numeric_id))
        {
            return Err(PluginError::Invalid);
        }
        Ok(Self {
            session: Session::new(BASE, cookie)?,
            targets,
            guild_ids: moka::future::Cache::builder()
                .max_capacity(32)
                .time_to_live(std::time::Duration::from_secs(3600))
                .build(),
            bkn: bkn(key).to_string(),
            scope,
        })
    }

    async fn api(
        &self,
        http: &Http,
        endpoint: &str,
        oidb: &str,
        data: Value,
    ) -> Result<Value, PluginError> {
        let mut url = self.session.url(&format!("{API}{endpoint}"))?;
        url.query_pairs_mut().append_pair("bkn", &self.bkn);
        let post = SessionPost {
            headers: &[("x-qq-client-appid", "537246381"), ("x-oidb", oidb)],
            json: serde_json::to_vec(&data)?,
        };
        let body = self.session.request(http, url, JSON, Some(post)).await?;
        parse_api(&body.bytes)
    }

    async fn resolve(&self, http: &Http, channel: &str) -> Result<String, PluginError> {
        if numeric_id(channel) {
            return Ok(channel.into());
        }
        self.guild_ids
            .try_get_with_by_ref(channel, async {
                let response = self.api(http, RESOLVE, r#"{"uint32_service_type":1}"#, json!({
                "guild_num": channel,
                "cmd0xf57_req": {
                    "msg_field_filter": {"msg_guild_info_filter": {"uint32_guild_number": 1}},
                    "rpt_req_guild_info_list": [{}]
                }
            })).await?;
                Ok::<_, PluginError>(guild_id(&response)?.to_owned())
            })
            .await
            .map_err(|error| std::sync::Arc::try_unwrap(error).unwrap_or(PluginError::Invalid))
    }

    async fn channel(
        &self,
        ctx: &SearchContext,
        target: &str,
        keyword: &str,
    ) -> Result<Vec<Record>, PluginError> {
        let guild = self.resolve(&ctx.http, target).await?;
        let response = self
            .api(
                &ctx.http,
                SEARCH,
                r#"{"uint32_command":"0x9287","uint32_service_type":"2"}"#,
                json!({
                    "guild_id": guild, "query": keyword, "cookie": "", "member_cookie": "",
                    "search_type": {"type": 0, "feed_type": 0},
                    "cond": {"channel_ids": [], "feed_rank_type": 0, "type_list": [2, 3]}
                }),
            )
            .await?;
        records(&response, target, ctx.tag_budget().as_deref_mut())
    }
}

fn parse_api(bytes: &[u8]) -> Result<Value, PluginError> {
    let raw = std::str::from_utf8(bytes).map_err(|_| PluginError::Invalid)?;
    if raw.trim_start().starts_with('<') && raw.contains("EO-Bot-Js-Token") {
        return Err(PluginError::Protected);
    }
    let response: Value = serde_json::from_slice(bytes)?;
    if response["retcode"].as_i64() != Some(0)
        || response
            .pointer("/error/code")
            .is_some_and(|code| !code.is_null() && code.as_i64() != Some(0))
    {
        return Err(PluginError::Invalid);
    }
    Ok(response)
}

fn guild_id(response: &Value) -> Result<&str, PluginError> {
    let guild = &response["data"]["cmd0xf57_rsp"]["rpt_rsp_guild_info_list"][0];
    if guild
        .get("uint32_result")
        .is_some_and(|code| code.as_i64() != Some(0))
    {
        return Err(PluginError::Invalid);
    }
    guild["uint64_guild_id"]
        .as_str()
        .filter(|id| numeric_id(id))
        .ok_or(PluginError::Invalid)
}

fn records(
    response: &Value,
    target: &str,
    mut budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Result<Vec<Record>, PluginError> {
    #[derive(Deserialize)]
    struct Feed {
        #[serde(default)]
        title: String,
        #[serde(default)]
        content: String,
        #[serde(default)]
        create_time: Value,
        #[serde(default)]
        images: Vec<Image>,
    }
    #[derive(Deserialize)]
    struct Image {
        url: String,
    }

    let data = response
        .get("data")
        .filter(|data| data.is_object())
        .ok_or(PluginError::Invalid)?;
    let feeds = &data["union_result"]["guild_feeds"];
    if feeds.is_null() {
        return Ok(Vec::new());
    }
    let feeds = feeds.as_array().ok_or(PluginError::Invalid)?;
    Ok(feeds
        .iter()
        .take(512)
        .enumerate()
        .filter_map(|(index, feed)| {
            let encoded = feed["ori_contents"].as_str();
            let feed = Feed::deserialize(feed).ok()?;
            let title = feed.title.strip_prefix("名称：").unwrap_or(&feed.title);
            let title = title.lines().next()?.trim();
            if title.is_empty() {
                return None;
            }
            let anchors: Vec<_> = encoded
                .and_then(rich_body)
                .into_iter()
                .flat_map(|body| body.elements)
                .filter_map(|element| element.link)
                .filter(|link| !link.url.is_empty())
                .take(512)
                .map(|link| (link.url, link.label))
                .collect();
            let mut links =
                message_links_with_tags(&feed.content, &anchors, title, budget.as_deref_mut());
            if links.is_empty() {
                return None;
            }
            let timestamp = feed
                .create_time
                .as_i64()
                .or_else(|| feed.create_time.as_str()?.parse().ok());
            let datetime = datetime_or_now(
                timestamp.and_then(|ts| OffsetDateTime::from_unix_timestamp(ts).ok()),
            );
            for link in &mut links {
                link.datetime.clone_from(&datetime);
            }
            Some(Record {
                unique_id: format!("qqpd-{target}-{index}"),
                title: title.into(),
                content: feed.content,
                datetime,
                links,
                images: feed
                    .images
                    .into_iter()
                    .map(|image| image.url)
                    .filter(|url| !url.is_empty())
                    .collect(),
                ..Default::default()
            })
        })
        .collect())
}

#[async_trait]
impl AsyncPlugin for Qqpd {
    fn name(&self) -> &str {
        MANAGEMENT.name
    }
    fn cache_version(&self) -> &str {
        "3"
    }
    fn cache_scope(&self) -> Option<&[u8; 16]> {
        Some(&self.scope)
    }
    fn session_valid(&self) -> bool {
        self.session.valid()
    }
    fn revoke_session(&self) {
        self.session.expire();
    }
    fn independent_details(&self) -> bool {
        true
    }

    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let mut channels = stream::iter(self.targets.clone())
            .map(|target| async move { self.channel(ctx, &target, keyword).await })
            .buffer_unordered(3);
        let mut error = None;
        while let Some(result) = channels.next().await {
            match result {
                Ok(rows) if !rows.is_empty() => ctx.publish(rows).await?,
                Ok(_) => (),
                Err(err) => error = Some(err),
            }
        }
        error.map_or(Ok(()), Err)
    }
}

const QQ: &str = "https://xui.ptlogin2.qq.com/ssl/";
const QQ_HOSTS: &[&str] = &["xui.ptlogin2.qq.com", "ptlogin2.pd.qq.com", "pd.qq.com"];

pub(super) const MANAGEMENT: Registration = accounts::register::<QrCode<Login>>();

struct Login {
    session: LoginSession,
}

#[async_trait]
impl QrLogin for Login {
    const SPEC: Spec = Spec {
        name: "qqpd",
        default_salt: "pansou_qqpd_secret_2025",
        display: "qq_masked",
        days: 2,
        invalid_credentials: "请填写包含 p_skey 的 Cookie 和有效的频道号或 guild ID",
        from_env: || Credentials::from_env("QQPD_COOKIE", None, Some("QQPD_CHANNELS")),
        build: |credentials, scope| {
            Ok(Arc::new(Qqpd::new(
                credentials.cookie.trim(),
                &credentials.targets,
                scope,
            )?))
        },
    };
    const TARGETS: &'static str = "channels";
    const COUNT: &'static str = "channel_count";

    fn target(input: &str) -> Option<String> {
        let url = Url::parse(input).ok();
        let channel = match &url {
            Some(url) if url.host_str() == Some("pd.qq.com") => {
                url.path().trim_end_matches('/').strip_prefix("/g/")?
            }
            _ => input,
        };
        numeric_id(channel.strip_prefix("pd").unwrap_or(channel)).then(|| channel.to_owned())
    }

    fn saved(data: &mut Value) {
        data["guild_ids_cached"] = json!(0);
    }

    async fn create(http: &Http) -> Result<(Self, Body)> {
        let session = LoginSession::default();
        let url = Url::parse(QQ)?
            .join("ptqrshow?appid=1600001587&e=2&l=M&s=3&d=72&v=4&daid=823&pt_3rd_aid=0")?;
        let referer = Url::parse(BASE)?;
        let body = http
            .login_request(&session, url.clone(), QQ_HOSTS, &referer, UA, None)
            .await?;
        ensure!(
            session.cookie(&url, "qrsig").is_some(),
            "QQ 频道未返回扫码会话"
        );
        Ok((Self { session }, body))
    }

    async fn check(&mut self, http: &Http) -> Result<Scan> {
        let referer = Url::parse(BASE)?;
        let mut url = Url::parse(QQ)?.join("ptqrlogin?u1=https%3A%2F%2Fpd.qq.com%2Fexplore&ptredirect=1&h=1&t=1&g=1&from_ui=1&ptlang=2052&js_ver=25100115&js_type=1&login_sig=&pt_uistyle=40&aid=1600001587&daid=823&o1vId=11f3315cde61b7b5da200e4a09fe308c&pt_js_version=28d22679")?;
        let sig = self
            .session
            .cookie(&url, "qrsig")
            .context("请刷新 QQ 频道二维码")?;
        let token = sig.bytes().fold(0_u32, |hash, byte| {
            hash.wrapping_mul(33).wrapping_add(u32::from(byte))
        }) & 0x7fff_ffff;
        url.query_pairs_mut()
            .append_pair("ptqrtoken", &token.to_string())
            .append_pair("action", &format!("0-0-{}", timestamp_ms()));
        let body = http
            .login_request(&self.session, url, QQ_HOSTS, &referer, UA, None)
            .await?;
        let response = std::str::from_utf8(&body.bytes)?.trim();
        let mut fields = response
            .strip_prefix("ptuiCB(")
            .context("QQ 频道扫码响应无效")?
            .splitn(4, ',');
        match fields.next().map(|field| field.trim().trim_matches('\'')) {
            Some("65") => return Ok(Scan::Expired),
            Some("66" | "67") => return Ok(Scan::Waiting),
            Some("0") => (),
            _ => bail!("QQ 频道扫码未完成，请刷新二维码"),
        }
        let callback = fields.nth(1).context("QQ 频道未返回换票地址")?;
        let ticket = Url::parse(callback.trim().trim_matches('\''))?;
        let parameter = |name| {
            ticket
                .query_pairs()
                .find_map(|(key, value)| (key == name).then(|| value.into_owned()))
        };
        let uin = parameter("uin")
            .filter(|uin| uin.len() <= 20 && uin.bytes().all(|byte| byte.is_ascii_digit()))
            .context("QQ 频道未返回有效 QQ 号")?;
        let ptsigx = parameter("ptsigx").context("QQ 频道未返回登录票据")?;
        drop(body);
        let mut exchange = Url::parse(
            "https://ptlogin2.pd.qq.com/check_sig?pttype=1&service=ptqrlogin&nodirect=1&s_url=https%3A%2F%2Fpd.qq.com%2Fexplore&f_url=&ptlang=2052&ptredirect=101&aid=1600001587&daid=823&j_later=0&low_login_hour=0&regmaster=0&pt_login_type=3&pt_aid=0&pt_aaid=16&pt_light=0&pt_3rd_aid=0",
        )?;
        exchange
            .query_pairs_mut()
            .append_pair("uin", &uin)
            .append_pair("ptsigx", &ptsigx);
        http.login_request(&self.session, exchange, QQ_HOSTS, &referer, UA, None)
            .await?;
        let search_api = referer.join(API)?;
        ensure!(
            self.session.cookie(&search_api, "p_skey").is_some(),
            "QQ 频道未返回有效登录会话"
        );
        let masked = if uin.len() > 5 {
            format!("{}***{}", &uin[..3], &uin[uin.len() - 2..])
        } else {
            "***".into()
        };
        Ok(Scan::Confirmed(
            Credentials {
                cookie: self.session.cookie_header(&search_api),
                mobile_cookie: None,
                targets: String::new(),
            },
            masked,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_extract_hyperlinks_and_keep_plain_text_fallback() -> Result<()> {
        let quark = "https://pan.quark.cn/s/example";
        let baidu = "https://pan.baidu.com/s/example?pwd=1234";
        let guangya = "https://www.guangyapan.com/s/example?code=1234";
        let elements = [(quark, "夸"), (baidu, "度"), (guangya, "鸭")]
            .into_iter()
            .map(|(url, label)| RichElement {
                link: Some(RichLink {
                    url: url.into(),
                    label: label.into(),
                }),
            })
            .collect();
        let encoded = STANDARD.encode(
            RichFeed {
                body: Some(RichBody { elements }),
            }
            .encode_to_vec(),
        );
        let response = json!({"data": {"union_result": {"guild_feeds": [
            {"title": "名称：奥德赛", "content": format!("夸：\n度：1234\n鸭：\n{quark}"), "ori_contents": encoded},
            {"title": "纯文本", "content": quark, "ori_contents": "!", "create_time": "1704067200"}
        ]}}});

        let started = OffsetDateTime::now_utc();
        let rows = records(&response, "pd1", None)?;
        assert_eq!(rows.len(), 2);
        let fetched = OffsetDateTime::parse(
            &rows[0].datetime,
            &time::format_description::well_known::Rfc3339,
        )?;
        assert!((started..=OffsetDateTime::now_utc()).contains(&fetched));
        assert!(
            rows[0]
                .links
                .iter()
                .all(|link| link.datetime == rows[0].datetime)
        );
        assert_eq!(rows[1].datetime, "2024-01-01T00:00:00Z");
        assert_eq!(rows[0].title, "奥德赛");
        let actual: Vec<_> = rows[0]
            .links
            .iter()
            .map(|link| {
                (
                    link.kind.as_str(),
                    link.url.as_str(),
                    link.password.as_str(),
                )
            })
            .collect();
        assert_eq!(
            actual,
            [
                ("quark", quark, ""),
                ("baidu", baidu, "1234"),
                ("guangya", guangya, "1234"),
            ]
        );
        assert_eq!(rows[1].links.len(), 1);
        assert_eq!(rows[1].links[0].url, quark);
        Ok(())
    }
}
