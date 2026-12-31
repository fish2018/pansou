use crate::common::{PluginError, ZERO_TIME, html::CHROME_124};
use pansou_core::Link;
use pansou_net::{Body, Error, Http, JsonHeaders, SessionHeader, SessionPost};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use tokio_util::sync::CancellationToken;
use url::Url;

pub(crate) const JSON: &str = "application/json, text/plain, */*";

pub(crate) struct Session {
    base: Url,
    cookie: SessionHeader,
    expired: CancellationToken,
}

impl Session {
    pub fn new(base: &str, cookie: &str) -> Result<Self, PluginError> {
        let base = Url::parse(base)?;
        Ok(Self {
            cookie: SessionHeader::new(&base, cookie)?,
            base,
            expired: CancellationToken::new(),
        })
    }

    pub fn url(&self, path: &str) -> Result<Url, PluginError> {
        Ok(self.base.join(path)?)
    }

    pub fn valid(&self) -> bool {
        !self.expired.is_cancelled()
    }

    pub fn expire(&self) -> PluginError {
        self.expired.cancel();
        Error::SessionExpired.into()
    }

    pub async fn request(
        &self,
        http: &Http,
        url: Url,
        accept: &str,
        post: Option<SessionPost<'_>>,
    ) -> Result<Body, PluginError> {
        if !self.valid() {
            return Err(Error::SessionExpired.into());
        }
        let headers = JsonHeaders {
            referer: self.base.as_str(),
            user_agent: CHROME_124,
            language: "zh-CN,zh;q=0.9",
            send_origin: post.is_some(),
            no_cache: true,
        };
        let result = self
            .expired
            .run_until_cancelled(http.request_session(
                url,
                &self.cookie,
                headers,
                accept,
                post,
                4 << 20,
            ))
            .await
            .ok_or(Error::SessionExpired)?;
        match result {
            Err(Error::SessionExpired) => Err(self.expire()),
            Ok(body) if body.status == 200 => Ok(body),
            Ok(_) => Err(PluginError::Invalid),
            Err(error) => Err(error.into()),
        }
    }
}

pub(crate) fn format_time(value: Option<OffsetDateTime>) -> String {
    value
        .and_then(|date| date.to_offset(UtcOffset::UTC).format(&Rfc3339).ok())
        .unwrap_or_else(|| ZERO_TIME.into())
}

pub(crate) fn add_link(links: &mut Vec<Link>, link: Link) {
    if let Some(old) = links.iter_mut().find(|old| old.url == link.url) {
        if old.password.is_empty() {
            old.password = link.password;
        }
    } else if links.len() < 256 {
        links.push(link);
    }
}
