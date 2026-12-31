use anyhow::Result;
use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Request, State, rejection::BytesRejection},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{
    Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode, get_current_timestamp,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, env, sync::Arc};
use subtle::ConstantTimeEq;

pub type Settings = Option<Arc<Auth>>;

pub struct Auth {
    users: HashMap<String, String>,
    expiry_seconds: u64,
    signing: EncodingKey,
    verification: DecodingKey,
    validation: Validation,
    local_test: bool,
}

pub(super) fn plugin_admins(auth: Option<&Arc<Auth>>) -> Vec<String> {
    let Some(auth) = auth else { return Vec::new() };
    if auth.local_test {
        return vec!["local-test".into()];
    }
    let admins = pansou_core::csv(&env::var("PANSOU_PLUGIN_ADMINS").unwrap_or_default());
    if admins.iter().all(|name| auth.has_user(name)) {
        admins
    } else {
        Vec::new()
    }
}

#[derive(Serialize, Deserialize)]
struct Claims {
    username: String,
    exp: u64,
    iat: u64,
    iss: String,
}

#[derive(Clone)]
pub struct User(String);

impl Auth {
    pub fn local_test() -> Arc<Self> {
        let mut auth = Self::new("", "", b"unused local test key");
        auth.local_test = true;
        Arc::new(auth)
    }

    pub fn is_local_test(&self) -> bool {
        self.local_test
    }

    pub fn has_user(&self, name: &str) -> bool {
        self.users.contains_key(name)
    }

    pub fn from_env() -> Result<Settings> {
        if !matches!(env::var("AUTH_ENABLED").as_deref(), Ok("true" | "1")) {
            return Ok(None);
        }
        let users = env::var("AUTH_USERS").unwrap_or_default();
        let expiry = env::var("AUTH_TOKEN_EXPIRY").unwrap_or_default();
        let mut secret = env::var("AUTH_JWT_SECRET").unwrap_or_default().into_bytes();
        if secret.is_empty() {
            secret.resize(32, 0);
            getrandom::fill(&mut secret)
                .map_err(|err| anyhow::anyhow!("JWT key generation failed: {err}"))?;
        }
        Ok(Some(Arc::new(Self::new(&users, &expiry, &secret))))
    }

    pub(super) fn new(users: &str, expiry: &str, secret: &[u8]) -> Self {
        let users = users
            .split(',')
            .filter_map(|pair| {
                let (name, password) = pair.split_once(':')?;
                let (name, password) = (name.trim(), password.trim());
                (!name.is_empty() && !password.is_empty())
                    .then(|| (name.to_owned(), password.to_owned()))
            })
            .collect();
        let expiry_seconds = expiry
            .parse::<u64>()
            .ok()
            .filter(|hours| *hours > 0)
            .and_then(|hours| hours.checked_mul(3600))
            .filter(|seconds| *seconds <= i64::MAX as u64 / 1_000_000_000)
            .unwrap_or(24 * 3600);
        let mut validation = Validation::new(Algorithm::HS256);
        validation.leeway = 0;
        validation.validate_nbf = true;
        Self {
            users,
            expiry_seconds,
            signing: EncodingKey::from_secret(secret),
            verification: DecodingKey::from_secret(secret),
            validation,
            local_test: false,
        }
    }

    fn validate(&self, token: &str) -> Option<User> {
        let claims = decode::<Claims>(token, &self.verification, &self.validation)
            .ok()?
            .claims;
        // jsonwebtoken 9 accepts equality; Go considers the expiry second expired.
        (claims.exp > get_current_timestamp() && !claims.username.is_empty())
            .then_some(User(claims.username))
    }
}

impl User {
    pub fn name(&self) -> &str {
        &self.0
    }
}

#[derive(Deserialize)]
struct Login {
    username: String,
    password: String,
}

pub async fn login(
    Extension(settings): Extension<Settings>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let error = |status: StatusCode, message: &str| {
        (status, Json(json!({"error":message}))).into_response()
    };
    let bytes = match body {
        Ok(bytes) => bytes,
        Err(err) if err.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return error(err.status(), "请求体过大");
        }
        Err(err) => return error(err.status(), "读取请求数据失败"),
    };
    let Some(req) = serde_json::from_slice::<Login>(&bytes)
        .ok()
        .filter(|r| !r.username.is_empty() && !r.password.is_empty())
    else {
        return error(StatusCode::BAD_REQUEST, "参数错误：用户名和密码不能为空");
    };
    let Some(auth) = settings else {
        return error(StatusCode::FORBIDDEN, "认证功能未启用");
    };
    if auth.users.is_empty() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "认证系统未正确配置");
    }
    if !auth
        .users
        .get(&req.username)
        .is_some_and(|stored| bool::from(stored.as_bytes().ct_eq(req.password.as_bytes())))
    {
        return error(StatusCode::UNAUTHORIZED, "用户名或密码错误");
    }
    let iat = get_current_timestamp();
    let claims = Claims {
        username: req.username,
        iat,
        exp: iat + auth.expiry_seconds,
        iss: "pansou".into(),
    };
    let Ok(token) = encode(&Header::new(Algorithm::HS256), &claims, &auth.signing) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "生成令牌失败");
    };
    Json(json!({"token":token, "expires_at":claims.exp, "username":claims.username}))
        .into_response()
}

pub async fn authorize(
    State(auth): State<Arc<Auth>>,
    mut request: Request,
    next: Next,
) -> Response {
    if auth.local_test {
        let headers = request.headers();
        let local_host = headers
            .get("host")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|host| matches!(host.split(':').next(), Some("localhost" | "127.0.0.1")));
        let local_origin = headers.get("origin").is_none_or(|value| {
            value
                .to_str()
                .ok()
                .and_then(|origin| url::Url::parse(origin).ok())
                .is_some_and(|origin| {
                    origin.scheme() == "http"
                        && matches!(origin.host_str(), Some("localhost" | "127.0.0.1"))
                })
        });
        if !local_host || !local_origin {
            return StatusCode::FORBIDDEN.into_response();
        }
        request.extensions_mut().insert(User("local-test".into()));
        return next.run(request).await;
    }
    let unauthorized = |code: &str, error: &str| {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"code":code, "error":error})),
        )
            .into_response()
    };
    let Some(header) = request
        .headers()
        .get(AUTHORIZATION)
        .filter(|v| !v.is_empty())
    else {
        return unauthorized("AUTH_TOKEN_MISSING", "未授权：缺少认证令牌");
    };
    let Some(token) = header.to_str().ok().and_then(|h| h.strip_prefix("Bearer ")) else {
        return unauthorized("AUTH_TOKEN_INVALID_FORMAT", "未授权：令牌格式错误");
    };
    let Some(user) = auth.validate(token) else {
        return unauthorized("AUTH_TOKEN_INVALID", "未授权：令牌无效或已过期");
    };
    request.extensions_mut().insert(user);
    next.run(request).await
}

pub async fn verify(user: Option<Extension<User>>) -> Json<Value> {
    match user {
        Some(Extension(User(username))) => Json(json!({"valid":true, "username": username})),
        None => Json(json!({"valid":true, "message":"认证功能未启用"})),
    }
}

pub async fn logout() -> Json<Value> {
    Json(json!({"message":"退出成功"}))
}
