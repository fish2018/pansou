use crate::common::{
    AsyncPlugin, PluginError, SearchContext,
    accounts::{self, Credentials, Spec},
    datetime_or_now,
    management::Registration,
    qr::{QrCode, QrLogin, Scan, UA, timestamp_ms},
    session::{JSON, Session, add_link},
};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use dom_query::Document;
use futures_util::{StreamExt, stream};
use pansou_core::{Link, Record, csv, message_links_with_tags};
use pansou_net::{Body, Error, Http, LoginSession};
use serde_json::Value;
use std::sync::{Arc, LazyLock};
use time::{
    OffsetDateTime,
    format_description::{OwnedFormatItem, parse_owned},
};
use url::Url;

pub struct Weibo {
    desktop: Session,
    mobile: Option<Session>,
    users: Vec<String>,
    scope: [u8; 16],
}

impl Weibo {
    pub fn new(
        cookie: &str,
        mobile_cookie: Option<&str>,
        users: &str,
        scope: [u8; 16],
    ) -> Result<Self, PluginError> {
        let mut users = csv(users);
        users.sort_unstable();
        users.dedup();
        if users.is_empty() || users.iter().any(|id| !is_id(id)) {
            return Err(PluginError::Invalid);
        }
        Ok(Self {
            desktop: Session::new("https://weibo.com/", cookie)?,
            mobile: mobile_cookie
                .map(|cookie| Session::new("https://m.weibo.cn/", cookie))
                .transpose()?,
            users,
            scope,
        })
    }

    async fn comments(
        &self,
        ctx: &SearchContext,
        id: &str,
        row: &mut Record,
    ) -> Result<(), PluginError> {
        let Some(mobile) = self.mobile.as_ref().filter(|session| session.valid()) else {
            return Ok(());
        };
        let mut url = mobile.url("comments/hotflow")?;
        url.query_pairs_mut().extend_pairs([
            ("id", id),
            ("mid", id),
            ("max_id", "0"),
            ("max_id_type", "0"),
        ]);
        let response = json(mobile, &ctx.http, url).await?;
        if let Some(raw) = response["data"]["data"][0]["text"].as_str() {
            let (_, links) = html_links(
                raw,
                &[],
                if ctx.media_tags.is_some() {
                    ""
                } else {
                    &row.title
                },
                ctx.tag_budget().as_deref_mut(),
            );
            for mut link in links {
                row.title.clone_into(&mut link.work_title);
                link.datetime.clone_from(&row.datetime);
                add_link(&mut row.links, link);
            }
        }
        Ok(())
    }

    async fn user(&self, ctx: &SearchContext, uid: &str, keyword: &str) -> Result<(), PluginError> {
        let mut comment_failure = None;
        for page in ["1", "2", "3"] {
            let rows = {
                let mut url = self.desktop.url("ajax/profile/searchblog")?;
                url.query_pairs_mut().extend_pairs([
                    ("uid", uid),
                    ("feature", "0"),
                    ("q", keyword),
                    ("page", page),
                ]);
                let response = json(&self.desktop, &ctx.http, url).await?;
                let posts = response["data"]["list"]
                    .as_array()
                    .ok_or(PluginError::Invalid)?;
                if posts.is_empty() {
                    break;
                }
                let mut budget = ctx.tag_budget();
                posts
                    .iter()
                    .take(64)
                    .filter_map(|post| record(post, uid, budget.as_deref_mut()))
                    .collect::<Vec<_>>()
            };
            let mut comments = Vec::new();
            let mut direct = Vec::new();
            for (id, row) in rows {
                if row.links.is_empty() {
                    comments.push((id, row));
                } else {
                    direct.push(row);
                }
            }
            if !direct.is_empty() {
                ctx.publish(direct).await?;
            }
            let mut pending = stream::iter(comments)
                .map(|(id, mut row)| async move {
                    let result = self.comments(ctx, &id, &mut row).await;
                    (row, result)
                })
                .buffer_unordered(3);
            while let Some((row, result)) = pending.next().await {
                if !row.links.is_empty() {
                    ctx.publish(vec![row]).await?;
                }
                if let Err(error) = result {
                    comment_failure = Some(error);
                }
            }
        }
        comment_failure.map_or(Ok(()), Err)
    }
}

fn is_id(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= 20 && raw.bytes().all(|byte| byte.is_ascii_digit())
}

fn id_value(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|raw| is_id(raw))
        .map(str::to_owned)
        .or_else(|| value.as_u64().map(|number| number.to_string()))
}

async fn json(session: &Session, http: &Http, url: Url) -> Result<Value, PluginError> {
    let body = session.request(http, url, JSON, None).await?;
    let response: Value = serde_json::from_slice(&body.bytes)?;
    if matches!(&response["ok"], Value::Bool(true))
        || response["ok"].as_i64() == Some(1)
        || matches!(response["ok"].as_str(), Some("1" | "true"))
    {
        return Ok(response);
    }
    if response["url"]
        .as_str()
        .and_then(|raw| Url::parse(raw).ok())
        .is_some_and(|url| url.host_str() == Some("passport.weibo.com"))
    {
        return Err(session.expire());
    }
    Err(PluginError::Invalid)
}

fn html_links(
    raw: &str,
    expanded: &[(String, String)],
    title: &str,
    budget: Option<&mut pansou_core::MediaTagBudget>,
) -> (String, Vec<Link>) {
    if !raw.contains('<') {
        let text = html_escape::decode_html_entities(raw).into_owned();
        let links = message_links_with_tags(&text, expanded, title, budget);
        return (text, links);
    }
    let doc = Document::fragment(raw);
    let text = doc.formatted_text();
    let anchors = doc
        .select("a[href]")
        .iter()
        .take(128)
        .filter_map(|a| {
            let href = a.attr("href")?;
            let mut label = a.text().to_string();
            if let Some(next) = a.nodes().first().and_then(dom_query::NodeRef::next_sibling)
                && next.is_text()
            {
                let tail = next.text();
                label.push(' ');
                label.push_str(&tail[..tail.floor_char_boundary(tail.len().min(128))]);
            }
            let decoded = Url::parse(&href)
                .ok()
                .filter(|url| url.host_str() == Some("weibo.cn") && url.path() == "/sinaurl")
                .and_then(|url| {
                    url.query_pairs()
                        .find(|(key, _)| key == "u")
                        .map(|(_, val)| val.into_owned())
                });
            Some((decoded.unwrap_or_else(|| href.to_string()), label))
        })
        .chain(expanded.iter().cloned())
        .collect::<Vec<_>>();
    let links = message_links_with_tags(&text, &anchors, title, budget);
    (text.to_string(), links)
}

fn record(
    post: &Value,
    uid: &str,
    budget: Option<&mut pansou_core::MediaTagBudget>,
) -> Option<(String, Record)> {
    static DATE: LazyLock<OwnedFormatItem> = LazyLock::new(|| {
        parse_owned::<2>("[weekday repr:short] [month repr:short] [day] [hour]:[minute]:[second] [offset_hour sign:mandatory][offset_minute] [year]")
            .unwrap_or_else(|error| panic!("{error}"))
    });
    let id = id_value(&post["idstr"]).or_else(|| id_value(&post["id"]))?;
    let raw = post["text_raw"]
        .as_str()
        .filter(|raw| !raw.is_empty())
        .or_else(|| post["text"].as_str())
        .unwrap_or_default();
    let mut expanded = Vec::new();
    if let Some(urls) = post["url_struct"].as_array() {
        expanded.extend(urls.iter().take(128).filter_map(|url| {
            let href = url["long_url"].as_str()?;
            let label = url["url_title"].as_str().unwrap_or_default();
            let label = url["short_url"]
                .as_str()
                .and_then(|short| raw.split_once(short))
                .map_or(label, |(_, tail)| {
                    &tail[..tail.floor_char_boundary(tail.len().min(128))]
                });
            Some((href.into(), label.into()))
        }));
    }
    let (content, mut links) = html_links(raw, &expanded, "", budget);
    if content.trim().is_empty() {
        return None;
    }
    let title: String = content.chars().take(100).collect();
    let datetime = datetime_or_now(
        post["created_at"]
            .as_str()
            .and_then(|raw| OffsetDateTime::parse(raw.trim(), &*DATE).ok())
            .map(|date| date.to_offset(time::UtcOffset::UTC)),
    );
    for link in &mut links {
        link.work_title.clone_from(&title);
        link.datetime.clone_from(&datetime);
    }
    Some((
        id.clone(),
        Record {
            unique_id: format!("weibo-{uid}-{id}"),
            title,
            content,
            datetime,
            links,
            ..Default::default()
        },
    ))
}

#[async_trait]
impl AsyncPlugin for Weibo {
    fn name(&self) -> &str {
        MANAGEMENT.name
    }
    fn cache_version(&self) -> &str {
        "2"
    }
    fn cache_scope(&self) -> Option<&[u8; 16]> {
        Some(&self.scope)
    }
    fn session_valid(&self) -> bool {
        self.desktop.valid()
    }
    fn revoke_session(&self) {
        self.desktop.expire();
        if let Some(mobile) = &self.mobile {
            mobile.expire();
        }
    }
    fn skip_service_filter(&self) -> bool {
        true
    }
    fn independent_details(&self) -> bool {
        true
    }

    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let mut users = stream::iter(self.users.clone())
            .map(|uid| async move { self.user(ctx, &uid, keyword).await })
            .buffer_unordered(2);
        let mut failure = None;
        while let Some(result) = users.next().await {
            match result {
                Err(error @ PluginError::Network(Error::SessionExpired))
                    if !self.desktop.valid() =>
                {
                    return Err(error);
                }
                Err(error) => failure = Some(error),
                Ok(()) => (),
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

const WEIBO: &str = "https://passport.weibo.com/sso/v2/qrcode/";
const WEIBO_HOSTS: &[&str] = &[
    "passport.weibo.com",
    "login.sina.com.cn",
    "weibo.com",
    "www.weibo.com",
    "passport.weibo.cn",
    "weibo.cn",
    "m.weibo.cn",
    "v2.qr.weibo.cn",
];
const MOBILE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 14_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";

pub(super) const MANAGEMENT: Registration = accounts::register::<QrCode<Login>>();

struct Login {
    session: LoginSession,
    qrid: String,
}

#[async_trait]
impl QrLogin for Login {
    const SPEC: Spec = Spec {
        name: "weibo",
        default_salt: "pansou_weibo_secret_2025",
        display: "uid",
        days: 30,
        invalid_credentials: "请填写微博 Cookie 和有效的数字 UID",
        from_env: || {
            Credentials::from_env(
                "WEIBO_COOKIE",
                Some("WEIBO_MOBILE_COOKIE"),
                Some("WEIBO_UIDS"),
            )
        },
        build: |credentials, scope| {
            let mobile = credentials
                .mobile_cookie
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            Ok(Arc::new(Weibo::new(
                credentials.cookie.trim(),
                mobile,
                &credentials.targets,
                scope,
            )?))
        },
    };
    const TARGETS: &'static str = "user_ids";
    const COUNT: &'static str = "user_id_count";

    fn target(input: &str) -> Option<String> {
        is_id(input).then(|| input.to_owned())
    }

    async fn create(http: &Http) -> Result<(Self, Body)> {
        let session = LoginSession::default();
        let referer = Url::parse("https://weibo.com/")?;
        let mut url = Url::parse(WEIBO)?.join("image?entry=miniblog&size=180")?;
        callback(&mut url);
        let body = http
            .login_request(&session, url, WEIBO_HOSTS, &referer, UA, None)
            .await?;
        let info = jsonp(&body.bytes)?;
        let qrid = info["data"]["qrid"]
            .as_str()
            .context("微博未返回二维码标识")?
            .into();
        let image = info["data"]["image"]
            .as_str()
            .context("微博未返回二维码地址")?;
        let image = referer.join(image)?;
        ensure!(
            image.host_str() == Some("v2.qr.weibo.cn"),
            "微博二维码地址无效"
        );
        drop(body);
        let body = http
            .login_request(&session, image, &["v2.qr.weibo.cn"], &referer, UA, None)
            .await?;
        Ok((Self { session, qrid }, body))
    }

    async fn check(&mut self, http: &Http) -> Result<Scan> {
        let desktop = Url::parse("https://weibo.com/")?;
        let mut url = Url::parse(WEIBO)?.join("check?entry=sso")?;
        url.query_pairs_mut().append_pair("qrid", &self.qrid);
        callback(&mut url);
        let body = http
            .login_request(&self.session, url, WEIBO_HOSTS, &desktop, UA, None)
            .await?;
        let response = jsonp(&body.bytes)?;
        drop(body);
        match response["retcode"].as_i64() {
            Some(50114004) => return Ok(Scan::Expired),
            Some(50114001 | 50114002) => return Ok(Scan::Waiting),
            Some(20000000) => (),
            _ => bail!("微博扫码未完成，请刷新二维码"),
        }
        let alt = response["data"]["url"]
            .as_str()
            .context("微博未返回登录票据")?;
        let alt = desktop.join(alt)?;
        http.login_request(&self.session, alt, WEIBO_HOSTS, &desktop, UA, None)
            .await?;
        let desktop_api = desktop.join("ajax/profile/searchblog")?;
        ensure!(
            self.session.cookie(&desktop_api, "SUB").is_some(),
            "微博未返回有效登录会话"
        );
        let mobile = Url::parse("https://m.weibo.cn/")?;
        let _ = http
            .login_request(
                &self.session,
                mobile.join("profile")?,
                WEIBO_HOSTS,
                &mobile,
                MOBILE_UA,
                None,
            )
            .await;
        let mobile_cookie = self
            .session
            .cookie_header(&mobile.join("comments/hotflow")?);
        Ok(Scan::Confirmed(
            Credentials {
                cookie: self.session.cookie_header(&desktop_api),
                mobile_cookie: (!mobile_cookie.is_empty()).then_some(mobile_cookie),
                targets: String::new(),
            },
            String::new(),
        ))
    }
}

fn jsonp(bytes: &[u8]) -> Result<Value> {
    let body = std::str::from_utf8(bytes)?.trim();
    let json = if body.starts_with('{') {
        body
    } else {
        let (_, data) = body.split_once('(').context("微博登录响应格式无效")?;
        data.trim_end_matches(';')
            .trim_end()
            .strip_suffix(')')
            .context("微博登录响应格式无效")?
    };
    Ok(serde_json::from_str(json)?)
}

fn callback(url: &mut Url) {
    url.query_pairs_mut()
        .append_pair("callback", &format!("STK_{}", timestamp_ms()));
}

#[test]
fn record_uses_fetch_time_only_when_created_at_is_unavailable() -> Result<()> {
    let mut post = serde_json::json!({
        "idstr": "123", "text_raw": "仙逆 https://pan.quark.cn/s/example",
        "created_at": "Fri Dec 27 15:04:05 +0800 2024"
    });
    let (_, row) = record(&post, "42", None).context("missing dated post")?;
    assert_eq!(row.datetime, "2024-12-27T07:04:05Z");

    post["created_at"] = "invalid".into();
    let started = OffsetDateTime::now_utc();
    let (_, row) = record(&post, "42", None).context("missing undated post")?;
    let fetched = OffsetDateTime::parse(
        &row.datetime,
        &time::format_description::well_known::Rfc3339,
    )?;
    assert!((started..=OffsetDateTime::now_utc()).contains(&fetched));
    assert_eq!(row.links[0].datetime, row.datetime);
    Ok(())
}
