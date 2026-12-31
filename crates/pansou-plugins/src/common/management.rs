//! Transport-independent account management and lifecycle for registered plugins.
pub use super::accounts::{CredentialStore, Credentials, SaveError};
use super::{AsyncPlugin, state::AccountDirectory};
use anyhow::{Result, ensure};
use async_trait::async_trait;
use pansou_core::{Config, SearchRequest, SearchResponse};
use pansou_net::Http;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{env, sync::Arc};

pub type Source = Arc<dyn AsyncPlugin>;

/// Run management searches through the same limits and scheduler as normal searches.
#[async_trait]
pub trait Host: Sync {
    fn http(&self) -> &Http;
    async fn test_search(&self, request: SearchRequest, source: Source) -> Result<SearchResponse>;
}

pub struct Registration {
    pub name: &'static str,
    pub(crate) default_salt: &'static str,
    pub body_limit: usize,
    pub(crate) optional: bool,
    pub(crate) open: fn(Arc<AccountDirectory>) -> Result<Arc<dyn Manager>>,
}

impl Registration {
    pub fn enabled(&self, config: &Config) -> bool {
        config.plugins_enabled
            && config
                .plugins
                .iter()
                .any(|id| id.eq_ignore_ascii_case(self.name))
    }
}

pub enum AccountPage {
    Redirect(String),
    Data(Value),
}

#[async_trait]
pub(crate) trait Manager: Send + Sync {
    fn session(&self) -> Option<Source>;
    fn credentials(&self) -> Option<&Arc<CredentialStore>> {
        None
    }
    fn start(self: Arc<Self>, _http: Arc<Http>) {}
    async fn shutdown(&self) {}
    fn show(&self, id: &str) -> Value {
        success("操作成功", json!({"hash": id}))
    }
    fn invalid_id(&self) -> Value {
        reject("无效的 hash 参数")
    }
    async fn manage(
        self: Arc<Self>,
        host: &dyn Host,
        id: String,
        body: Option<Value>,
    ) -> Result<Value>;
}

pub struct AccountPlugin {
    pub name: &'static str,
    pub body_limit: usize,
    salt: String,
    manager: Arc<dyn Manager>,
}

impl AccountPlugin {
    pub fn credentials(&self) -> Option<&Arc<CredentialStore>> {
        self.manager.credentials()
    }
    pub fn session(&self) -> Option<Source> {
        self.manager
            .session()
            .or_else(|| self.credentials()?.source())
    }
    pub fn start(&self, http: &Arc<Http>) {
        self.manager.clone().start(http.clone());
    }
    pub async fn shutdown(&self) {
        self.manager.shutdown().await;
    }
    pub fn show(&self, param: &str) -> AccountPage {
        if valid_id(param) {
            return AccountPage::Data(self.manager.show(param));
        }
        let hash = Sha256::new()
            .chain_update(param)
            .chain_update(&self.salt)
            .finalize();
        AccountPage::Redirect(hex::encode(hash))
    }
    pub async fn manage(&self, host: &dyn Host, id: String, body: Option<Value>) -> Result<Value> {
        if !valid_id(&id) {
            return Ok(self.manager.invalid_id());
        }
        self.manager.clone().manage(host, id, body).await
    }
}

pub(crate) fn load(
    config: &Config,
    registrations: &[Registration],
) -> Result<Vec<Arc<AccountPlugin>>> {
    let enabled: Vec<_> = registrations.iter().filter(|r| r.enabled(config)).collect();
    if enabled.is_empty() {
        return Ok(Vec::new());
    }
    for (index, plugin) in enabled.iter().enumerate() {
        let name = plugin.name;
        ensure!(
            !name.is_empty()
                && name != "api"
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                && enabled[..index].iter().all(|p| p.name != name),
            "invalid or duplicate management route: {name}"
        );
    }
    let cache = config.cache.clone().unwrap_or_else(pansou_core::cache_root);
    let directory = match AccountDirectory::open(&cache) {
        Ok(dir) => Arc::new(dir),
        Err(error) if enabled.iter().all(|r| r.optional) => {
            tracing::warn!(%error, "plugin state directory unavailable");
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let mut plugins = Vec::new();
    for registration in enabled {
        let name = registration.name;
        let manager = match (registration.open)(directory.clone()) {
            Ok(manager) => manager,
            Err(error) if registration.optional => {
                tracing::warn!(plugin = name, %error, "account management initialization failed");
                continue;
            }
            Err(error) => return Err(error),
        };
        let salt = env::var(format!("{}_HASH_SALT", name.to_ascii_uppercase()))
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| registration.default_salt.into());
        plugins.push(Arc::new(AccountPlugin {
            name,
            salt,
            body_limit: registration.body_limit,
            manager,
        }));
    }
    Ok(plugins)
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn success(message: &str, data: Value) -> Value {
    json!({"success":true, "message":message, "data":data})
}

pub(crate) fn reject(message: &str) -> Value {
    json!({"success":false, "message":message, "data":null})
}

#[cfg(test)]
pub(crate) struct TestHost(pub Http);

#[cfg(test)]
#[async_trait]
impl Host for TestHost {
    fn http(&self) -> &Http {
        &self.0
    }
    async fn test_search(&self, _: SearchRequest, _: Source) -> Result<SearchResponse> {
        anyhow::bail!("unexpected search")
    }
}
