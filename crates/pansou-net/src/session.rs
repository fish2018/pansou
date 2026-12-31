use super::{Body, Error, Http, JsonHeaders, ResponseBody};
use cookie_store::{Cookie, CookieExpiration, CookieStore};
use reqwest::{StatusCode, header};
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, MutexGuard, PoisonError};
use url::Url;

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionCookies(Vec<Cookie<'static>>);

pub struct SessionHeader {
    origin: url::Origin,
    value: header::HeaderValue,
}

impl SessionHeader {
    pub fn new(base: &Url, cookie: &str) -> Result<Self, Error> {
        same_origin(base, base)?;
        if base.scheme() != "https" || cookie.trim().is_empty() || cookie.len() > 16 << 10 {
            return Err(Error::Address);
        }
        let mut value = header::HeaderValue::from_str(cookie).map_err(|_| Error::Address)?;
        value.set_sensitive(true);
        Ok(Self {
            origin: base.origin(),
            value,
        })
    }
}

pub struct SessionPost<'a> {
    pub headers: &'a [(&'static str, &'a str)],
    pub json: Vec<u8>,
}

pub struct LoginSession {
    cookies: Mutex<CookieStore>,
    origin: Option<url::Origin>,
    max_bytes: usize,
}

impl Default for LoginSession {
    fn default() -> Self {
        Self {
            cookies: Mutex::default(),
            origin: None,
            max_bytes: 128 << 10,
        }
    }
}

impl LoginSession {
    /// A signed-in site can rotate cookies while several detail requests are in flight.
    /// Lock only while reading or applying headers, never during a network await.
    pub fn for_site(base: &Url, cookie: Option<&str>, max_bytes: usize) -> Result<Self, Error> {
        same_origin(base, base)?;
        if base.scheme() != "https" || base.path() != "/" {
            return Err(Error::Address);
        }
        let mut cookies = CookieStore::default();
        if let Some(header) = cookie {
            SessionHeader::new(base, header)?;
            for pair in header
                .split(';')
                .map(str::trim)
                .filter(|pair| !pair.is_empty())
            {
                cookies.parse(pair, base).map_err(|_| Error::Address)?;
            }
            if cookies.iter_any().take(129).count() > 128
                || cookies.get_request_values(base).next().is_none()
            {
                return Err(Error::Address);
            }
        }
        Ok(Self {
            cookies: Mutex::new(cookies),
            origin: Some(base.origin()),
            max_bytes,
        })
    }

    fn store(&self) -> MutexGuard<'_, CookieStore> {
        self.cookies.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn cookie(&self, url: &Url, name: &str) -> Option<String> {
        self.store()
            .get_request_values(url)
            .find_map(|(key, value)| (key == name && !value.is_empty()).then(|| value.to_owned()))
    }

    pub fn cookie_header(&self, url: &Url) -> String {
        self.store()
            .get_request_values(url)
            .filter(|(_, value)| !value.is_empty())
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

impl SessionCookies {
    pub fn expires_at(&self) -> Option<i64> {
        self.0
            .iter()
            .filter_map(|cookie| match cookie.expires {
                CookieExpiration::AtUtc(date) => Some(date.unix_timestamp()),
                CookieExpiration::SessionEnd => None,
            })
            .min()
    }

    fn header(&self, url: &Url) -> Result<header::HeaderValue, Error> {
        let value = self
            .0
            .iter()
            .filter(|c| !c.is_expired() && c.matches(url) && !c.value().is_empty())
            .map(|c| format!("{}={}", c.name(), c.value()))
            .collect::<Vec<_>>()
            .join("; ");
        if value.is_empty() {
            return Err(Error::SessionExpired);
        }
        let mut value = header::HeaderValue::from_str(&value).map_err(|_| Error::Address)?;
        value.set_sensitive(true);
        Ok(value)
    }
}

pub(super) fn collect_cookies(
    session: &LoginSession,
    url: &Url,
    headers: &header::HeaderMap,
) -> Result<(), Error> {
    if !headers.contains_key(header::SET_COOKIE) {
        return Ok(());
    }
    let mut current = session.store();
    let mut store = current.clone();
    let mut bytes = 0usize;
    for value in headers.get_all(header::SET_COOKIE) {
        bytes += value.as_bytes().len();
        if bytes > 4096 {
            return Err(Error::TooLarge);
        }
        if let Ok(value) = value.to_str() {
            let _ = store.parse(value, url);
        }
    }
    if session.origin.is_some() && store.iter_any().take(129).count() > 128 {
        return Err(Error::TooLarge);
    }
    *current = store;
    Ok(())
}

fn same_origin(url: &Url, base: &Url) -> Result<(), Error> {
    if url.origin() != base.origin() || !url.username().is_empty() || url.password().is_some() {
        return Err(Error::Address);
    }
    Ok(())
}

impl Http {
    pub async fn login_request(
        &self,
        session: &LoginSession,
        mut url: Url,
        allowed_hosts: &[&str],
        referer: &Url,
        user_agent: &str,
        mut form: Option<String>,
    ) -> Result<Body, Error> {
        for _ in 0..=5 {
            if url.scheme() != "https"
                || session
                    .origin
                    .as_ref()
                    .is_some_and(|origin| *origin != url.origin())
                || url.port().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
                || !url
                    .host_str()
                    .is_some_and(|host| allowed_hosts.contains(&host))
            {
                return Err(Error::Address);
            }
            let posting = form.is_some();
            let request = if let Some(form) = form.take() {
                self.client
                    .post(url.clone())
                    .header(
                        header::CONTENT_TYPE,
                        "application/x-www-form-urlencoded; charset=UTF-8",
                    )
                    .header(header::ORIGIN, url.origin().ascii_serialization())
                    .header("X-Requested-With", "XMLHttpRequest")
                    .body(form)
            } else {
                self.client.get(url.clone())
            };
            let mut request = Self::html_headers(request, referer, user_agent)
                .header(header::CACHE_CONTROL, "no-cache");
            let cookie = session.cookie_header(&url);
            if !cookie.is_empty() {
                let mut value =
                    header::HeaderValue::from_str(&cookie).map_err(|_| Error::Address)?;
                value.set_sensitive(true);
                request = request.header(header::COOKIE, value);
            }
            match self
                .send_once(&url, request, session.max_bytes, Some(session))
                .await?
            {
                ResponseBody::Complete(body) => return Ok(body),
                ResponseBody::Redirect(next) if !posting => url = next,
                ResponseBody::Redirect(_) => return Err(Error::Address),
            }
        }
        Err(Error::Address)
    }

    pub async fn request_session(
        &self,
        url: Url,
        session: &SessionHeader,
        headers: JsonHeaders<'_>,
        accept: &str,
        post: Option<SessionPost<'_>>,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        if url.origin() != session.origin || !url.username().is_empty() || url.password().is_some()
        {
            return Err(Error::Address);
        }
        let request = match post {
            Some(post) => {
                let mut request = self
                    .client
                    .post(url.clone())
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(post.json);
                for (name, value) in post.headers {
                    request = request.header(*name, *value);
                }
                request
            }
            None => self.client.get(url.clone()),
        };
        let request = Self::feed_headers(request, headers, accept)?
            .header(header::COOKIE, session.value.clone());
        match self.send_once(&url, request, max_bytes, None).await {
            Err(Error::Http(err)) if err.status() == Some(StatusCode::UNAUTHORIZED) => {
                Err(Error::SessionExpired)
            }
            // These fixed API endpoints never need to replay credentials at a redirect.
            Ok(ResponseBody::Redirect(_)) => Err(Error::Address),
            Ok(ResponseBody::Complete(body)) => Ok(body),
            Err(error) => Err(error),
        }
    }

    pub async fn login_form(
        &self,
        url: Url,
        referer: &Url,
        user_agent: &str,
        form: String,
    ) -> Result<(Body, SessionCookies), Error> {
        same_origin(&url, referer)?;
        let request = Self::html_headers(self.client.post(url.clone()), referer, user_agent)
            .header(header::CACHE_CONTROL, "no-cache")
            .header("X-Requested-With", "XMLHttpRequest")
            .header(
                header::CONTENT_TYPE,
                "application/x-www-form-urlencoded; charset=UTF-8",
            )
            .body(form);
        let session = LoginSession::default();
        match self
            .send_once(&url, request, 64 << 10, Some(&session))
            .await?
        {
            ResponseBody::Complete(body) => {
                let mut cookies = session
                    .store()
                    .iter_unexpired()
                    .cloned()
                    .collect::<Vec<_>>();
                cookies.sort_by(|a, b| {
                    String::from(&b.path)
                        .len()
                        .cmp(&String::from(&a.path).len())
                        .then_with(|| a.name().cmp(b.name()))
                });
                Ok((body, SessionCookies(cookies)))
            }
            ResponseBody::Redirect(_) => Err(Error::Address),
        }
    }

    pub async fn session_html(
        &self,
        mut url: Url,
        base: &Url,
        login: &Url,
        user_agent: &str,
        cookies: &SessionCookies,
        max_bytes: usize,
    ) -> Result<Body, Error> {
        for _ in 0..=3 {
            same_origin(&url, base)?;
            let path = url.path().trim_end_matches('/');
            if path == login.path() || login.path().strip_suffix(".html") == Some(path) {
                return Err(Error::SessionExpired);
            }
            let request = Self::html_headers(self.client.get(url.clone()), base, user_agent)
                .header(header::CACHE_CONTROL, "no-cache")
                .header(header::COOKIE, cookies.header(&url)?);
            let body = match self.send_once(&url, request, max_bytes, None).await {
                Err(Error::Http(err)) if err.status() == Some(StatusCode::UNAUTHORIZED) => {
                    return Err(Error::SessionExpired);
                }
                result => result?,
            };
            match body {
                ResponseBody::Complete(body) => return Ok(body),
                ResponseBody::Redirect(location) => url = location,
            }
        }
        Err(Error::Address)
    }
}
