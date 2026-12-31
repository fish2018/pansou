//! Shared QR presentation, polling lifetime and target list management.
use super::accounts::{Change, Credentials, Protocol, Spec};
use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use pansou_net::{Body, Http};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashSet, time::Duration};
use time::OffsetDateTime;
use tokio::time::Instant;

pub(crate) const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub(crate) enum Scan {
    Waiting,
    Expired,
    Confirmed(Credentials, String),
}

#[async_trait]
pub(crate) trait QrLogin: Sized + Send + Sync + 'static {
    const SPEC: Spec;
    const TARGETS: &'static str;
    const COUNT: &'static str;
    fn target(input: &str) -> Option<String>;
    fn saved(_data: &mut Value) {}
    async fn create(http: &Http) -> Result<(Self, Body)>;
    async fn check(&mut self, http: &Http) -> Result<Scan>;
}

pub(crate) struct QrCode<T> {
    login: T,
    image: String,
    created: Instant,
}

impl<T: QrLogin> QrCode<T> {
    async fn create(http: &Http) -> Result<Self> {
        let (login, body) = T::create(http).await?;
        let format = if body.bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            "png"
        } else if body.bytes.starts_with(b"\xff\xd8\xff") {
            "jpeg"
        } else {
            bail!("站点未返回二维码图片");
        };
        Ok(Self {
            login,
            image: format!(
                "data:image/{format};base64,{}",
                STANDARD.encode(&body.bytes)
            ),
            created: Instant::now(),
        })
    }

    fn targets(targets: Vec<String>) -> Result<Change> {
        let mut valid = Vec::new();
        let mut invalid = Vec::new();
        let mut seen = HashSet::new();
        for raw in targets {
            if let Some(candidate) = T::target(raw.trim()) {
                if seen.insert(candidate.clone()) {
                    valid.push(candidate);
                }
            } else {
                invalid.push(raw);
            }
        }
        ensure!(!valid.is_empty(), "请填写有效的搜索来源");
        let mut data = json!({(T::TARGETS): valid, (T::COUNT): valid.len(),
            (format!("invalid_{}", T::TARGETS)): invalid});
        T::saved(&mut data);
        Ok(Change::Targets(valid, data))
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum Action {
    RefreshQrcode,
    CheckLogin,
    SetChannels { channels: Vec<String> },
    SetUserIds { user_ids: Vec<String> },
}

#[async_trait]
impl<T: QrLogin> Protocol for QrCode<T> {
    const SPEC: Spec = T::SPEC;
    type Action = Action;

    fn expires(&self) -> Instant {
        self.created + Duration::from_secs(120)
    }
    fn ready(targets: &[String]) -> bool {
        !targets.is_empty()
    }
    fn search_targets(data: &mut Value, targets: &[String]) {
        data[format!("{}_searched", T::TARGETS)] = json!(targets);
    }

    async fn status(
        http: &Http,
        pending: &mut Option<Self>,
        logged_in: bool,
        targets: &[String],
        data: &mut Value,
    ) -> Result<()> {
        data[T::TARGETS] = json!(targets);
        data[T::COUNT] = json!(targets.len());
        if !logged_in {
            if pending
                .as_ref()
                .is_none_or(|qr| qr.created.elapsed() >= Duration::from_secs(30))
            {
                *pending = Some(Self::create(http).await?);
            }
            data["qrcode_base64"] = json!(pending.as_ref().map(|qr| &qr.image));
        }
        Ok(())
    }

    async fn handle(
        http: &Http,
        pending: &mut Option<Self>,
        logged_in: bool,
        display: &str,
        action: Action,
    ) -> Result<Change> {
        match action {
            Action::RefreshQrcode => {
                ensure!(!logged_in, "请先退出登录");
                let qr = Self::create(http).await?;
                let data = json!({"qrcode_base64": qr.image});
                *pending = Some(qr);
                Ok(Change::Reply(data))
            }
            Action::CheckLogin => {
                let success =
                    |name: &str| json!({"login_status": "success", (T::SPEC.display): name});
                if logged_in {
                    return Ok(Change::Reply(success(display)));
                }
                let scan = match pending {
                    Some(qr) if qr.expires() > Instant::now() => qr.login.check(http).await?,
                    _ => Scan::Expired,
                };
                match scan {
                    Scan::Waiting => Ok(Change::Reply(json!({"login_status": "waiting"}))),
                    Scan::Expired => {
                        *pending = None;
                        Ok(Change::Reply(json!({"login_status": "expired"})))
                    }
                    Scan::Confirmed(credentials, display) => {
                        let data = success(&display);
                        Ok(Change::Login(credentials, display, data))
                    }
                }
            }
            Action::SetChannels { channels: targets }
            | Action::SetUserIds { user_ids: targets } => {
                ensure!(logged_in, "请先登录");
                Self::targets(targets)
            }
        }
    }
}

pub(crate) fn timestamp_ms() -> i128 {
    OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000
}
