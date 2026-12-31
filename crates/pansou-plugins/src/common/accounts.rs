//! Shared account records, credential fallback and per-account login transactions.
use super::{
    management::{Host, Manager, Registration, Source, reject, success, valid_id},
    state::{self, AccountDirectory},
};
use anyhow::{Result, ensure};
use async_trait::async_trait;
use pansou_core::{SearchRequest, SearchResponse};
use pansou_net::{Error, Http};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    path::PathBuf,
    sync::{Arc, PoisonError, RwLock},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    sync::{Mutex, OwnedMutexGuard},
    time::{Instant, sleep_until},
};

const MAX_ACCOUNTS: usize = 32;
const RECORD_LIMIT: u64 = CredentialStore::BODY_LIMIT as u64;
const CREDENTIALS_FILE: &str = "credentials.json";

#[derive(Clone, Deserialize, Serialize)]
pub struct Credentials {
    pub(crate) cookie: String,
    #[serde(default)]
    pub(crate) mobile_cookie: Option<String>,
    #[serde(default)]
    pub(crate) targets: String,
}

impl Credentials {
    pub(crate) fn from_env(
        cookie: &str,
        mobile: Option<&str>,
        targets: Option<&str>,
    ) -> Option<Self> {
        Some(Self {
            cookie: env::var(cookie)
                .ok()
                .filter(|value| !value.trim().is_empty())?,
            mobile_cookie: mobile.and_then(|key| env::var(key).ok()),
            targets: targets
                .and_then(|key| env::var(key).ok())
                .unwrap_or_default(),
        })
    }
}

pub(crate) struct Spec {
    pub name: &'static str,
    pub default_salt: &'static str,
    pub days: i64,
    pub display: &'static str,
    pub invalid_credentials: &'static str,
    pub from_env: fn() -> Option<Credentials>,
    pub build: fn(&Credentials, [u8; 16]) -> Result<Source>,
}

impl Spec {
    fn source(&self, credentials: &Credentials) -> Result<Source> {
        let mut scope = [0; 16];
        getrandom::fill(&mut scope)
            .map_err(|error| anyhow::anyhow!("account plugin scope generation failed: {error}"))?;
        (self.build)(credentials, scope)
    }
}

pub enum SaveError {
    Invalid(&'static str),
    Write,
}

pub struct CredentialStore {
    directory: Arc<AccountDirectory>,
    spec: &'static Spec,
    writes: Mutex<()>,
    source: RwLock<Option<Source>>,
}

impl CredentialStore {
    pub const BODY_LIMIT: usize = 128 << 10;

    fn load(directory: Arc<AccountDirectory>, spec: &'static Spec) -> Result<Self> {
        let name = spec.name;
        let file = directory.root.join(name).join(CREDENTIALS_FILE);
        let legacy = directory.root.join(format!("{name}.json"));
        if fs::symlink_metadata(&legacy).is_ok() {
            state::move_record(&legacy, &file, RECORD_LIMIT)?;
        }
        let credentials = match state::read_record::<Option<Credentials>>(&file, RECORD_LIMIT) {
            Ok(Some(credentials)) => credentials,
            Ok(None) => (spec.from_env)(),
            Err(_) => {
                tracing::warn!(plugin = name, "ignoring unreadable account state");
                None
            }
        };
        let source = credentials.and_then(|credentials| match spec.source(&credentials) {
            Ok(source) => Some(source),
            Err(_) => {
                tracing::warn!(plugin = name, "ignoring invalid account configuration");
                None
            }
        });
        Ok(Self {
            directory,
            spec,
            writes: Mutex::new(()),
            source: RwLock::new(source),
        })
    }

    pub fn source(&self) -> Option<Source> {
        self.source
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub async fn update(
        self: &Arc<Self>,
        credentials: Option<Credentials>,
    ) -> Result<Option<Source>, SaveError> {
        let next = credentials
            .as_ref()
            .map(|value| self.spec.source(value))
            .transpose()
            .map_err(|_| SaveError::Invalid(self.spec.invalid_credentials))?;
        let store = self.clone();
        // Finish the commit even on disconnect. An explicit null masks environment defaults.
        tokio::spawn(async move {
            let _guard = store.writes.lock().await;
            let root = store.directory.root.join(store.spec.name);
            tokio::task::spawn_blocking(move || {
                state::write_record(&root, CREDENTIALS_FILE, &credentials, RECORD_LIMIT)
            })
            .await??;
            let mut source = store.source.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(old) = std::mem::replace(&mut *source, next.clone()) {
                old.revoke_session();
            }
            Ok::<_, anyhow::Error>(next)
        })
        .await
        .map_err(|_| SaveError::Write)?
        .map_err(|_| SaveError::Write)
    }
}

pub(crate) enum Change {
    Reply(Value),
    Login(Credentials, String, Value),
    Targets(Vec<String>, Value),
}

/// Only the pending login is site-specific. It never enters a serialized record.
#[async_trait]
pub(crate) trait Protocol: Sized + Send + Sync + 'static {
    const SPEC: Spec;
    type Action: DeserializeOwned + Send;
    fn expires(&self) -> Instant;
    fn ready(_targets: &[String]) -> bool {
        true
    }
    async fn status(
        _http: &Http,
        _pending: &mut Option<Self>,
        _logged_in: bool,
        _targets: &[String],
        _data: &mut Value,
    ) -> Result<()> {
        Ok(())
    }
    async fn handle(
        http: &Http,
        pending: &mut Option<Self>,
        logged_in: bool,
        display: &str,
        action: Self::Action,
    ) -> Result<Change>;
    fn check_search(_response: &SearchResponse) -> Result<()> {
        Ok(())
    }
    fn search_targets(_data: &mut Value, _targets: &[String]) {}
    fn message(_data: &Value) -> &'static str {
        "操作成功"
    }
    fn error(error: &anyhow::Error) -> String {
        error_message(error)
    }
}

pub(crate) const fn register<P: Protocol>() -> Registration {
    Registration {
        name: P::SPEC.name,
        default_salt: P::SPEC.default_salt,
        body_limit: CredentialStore::BODY_LIMIT,
        optional: false,
        open: |directory| Ok(Arc::new(Accounts::<P>::load(directory)?)),
    }
}

struct Accounts<P> {
    root: PathBuf,
    slots: RwLock<BTreeMap<String, Arc<Mutex<Slot<P>>>>>,
    active: Arc<RwLock<BTreeMap<String, Active>>>,
    credentials: Arc<CredentialStore>,
}

struct Active {
    source: Source,
    login_time: i64,
    expire_time: i64,
}

struct Slot<P> {
    record: Record,
    pending: Option<P>,
    timer: bool,
}

impl<P: Protocol> Slot<P> {
    fn new(record: Record) -> Self {
        Self {
            record,
            pending: None,
            timer: false,
        }
    }

    fn track_pending(slot: &mut OwnedMutexGuard<Self>) {
        let Some(login) = &slot.pending else { return };
        let mut expires = login.expires();
        if slot.timer {
            return;
        }
        // Keep one expiry timer per account, including after a refresh or a new login.
        slot.timer = true;
        let weak = Arc::downgrade(OwnedMutexGuard::mutex(slot));
        tokio::spawn(async move {
            loop {
                sleep_until(expires).await;
                let Some(slot) = weak.upgrade() else { return };
                let mut slot = slot.lock().await;
                if let Some(login) = &slot.pending
                    && login.expires() > Instant::now()
                {
                    expires = login.expires();
                    continue;
                }
                slot.pending = None;
                slot.timer = false;
                return;
            }
        });
    }
}

#[derive(Default, Clone, Deserialize, Serialize)]
struct Record {
    credentials: Option<Credentials>,
    targets: Vec<String>,
    display: String,
    login_time: i64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Command<A> {
    Account(Action),
    Site(A),
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    GetStatus {
        #[serde(default)]
        summary_only: bool,
    },
    Logout,
    TestSearch {
        keyword: String,
        max_results: Option<usize>,
    },
}

impl Record {
    fn expires_at(&self, spec: &Spec) -> i64 {
        self.login_time.saturating_add(spec.days * 86_400)
    }

    fn active<P: Protocol>(&self) -> Result<Option<Active>> {
        let Some(credentials) = &self.credentials else {
            return Ok(None);
        };
        let expire_time = self.expires_at(&P::SPEC);
        if expire_time <= OffsetDateTime::now_utc().unix_timestamp() || !P::ready(&self.targets) {
            return Ok(None);
        }
        let mut credentials = credentials.clone();
        credentials.targets = self.targets.join(",");
        Ok(Some(Active {
            source: P::SPEC.source(&credentials)?,
            login_time: self.login_time,
            expire_time,
        }))
    }
}

impl<P: Protocol> Accounts<P> {
    fn load(directory: Arc<AccountDirectory>) -> Result<Self> {
        let name = P::SPEC.name;
        let root = directory.root.join(name);
        state::private_directory(&root)?;
        let credentials = Arc::new(CredentialStore::load(directory.clone(), &P::SPEC)?);
        let mut accounts = Self {
            root,
            slots: RwLock::default(),
            active: Arc::default(),
            credentials,
        };
        let legacy_prefix = format!("{name}-");
        for entry in fs::read_dir(&directory.root)? {
            let entry = entry?;
            let file = entry.file_name();
            let Some(id) = file
                .to_str()
                .and_then(|name| name.strip_prefix(&legacy_prefix))
                .and_then(|file| file.strip_suffix(".json"))
                .filter(|id| valid_id(id))
            else {
                continue;
            };
            state::move_record(
                &entry.path(),
                &accounts.root.join(format!("{id}.json")),
                RECORD_LIMIT,
            )?;
        }
        accounts.load_records()?;
        Ok(accounts)
    }

    fn load_records(&mut self) -> Result<()> {
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let file = entry.file_name();
            let Some(hash) = file
                .to_str()
                .and_then(|file| file.strip_suffix(".json"))
                .filter(|hash| valid_id(hash))
            else {
                continue;
            };
            if !entry.file_type()?.is_file() {
                continue;
            }
            let slots = self.slots.get_mut().unwrap_or_else(PoisonError::into_inner);
            if slots.len() >= MAX_ACCOUNTS {
                continue;
            }
            match state::read_record::<Record>(&entry.path(), RECORD_LIMIT) {
                Ok(Some(record)) => {
                    if let Some(active) = record.active::<P>()? {
                        self.active
                            .write()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(hash.into(), active);
                    }
                    slots.insert(hash.into(), Arc::new(Mutex::new(Slot::new(record))));
                }
                Ok(None) => (),
                Err(_) => tracing::warn!(
                    plugin = P::SPEC.name,
                    "ignoring unreadable native account state"
                ),
            }
        }
        Ok(())
    }

    fn slot(&self, hash: &str) -> Option<Arc<Mutex<Slot<P>>>> {
        let mut slots = self.slots.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = slots.get(hash) {
            return Some(slot.clone());
        }
        if slots.len() >= MAX_ACCOUNTS {
            // Reclaim abandoned login attempts without evicting persisted accounts.
            slots.retain(|_, slot| {
                Arc::strong_count(slot) > 1
                    || slot.try_lock().map_or(true, |slot| {
                        slot.record.login_time > 0
                            || !slot.record.targets.is_empty()
                            || slot
                                .pending
                                .as_ref()
                                .is_some_and(|login| login.expires() > Instant::now())
                    })
            });
        }
        if slots.len() >= MAX_ACCOUNTS {
            return None;
        }
        let slot = Arc::new(Mutex::new(Slot::new(Record::default())));
        slots.insert(hash.into(), slot.clone());
        Some(slot)
    }

    async fn save(
        &self,
        hash: String,
        mut slot: OwnedMutexGuard<Slot<P>>,
        record: Record,
    ) -> Result<()> {
        let next = record.active::<P>()?;
        let directory = self.credentials.directory.clone();
        let file = format!("{hash}.json");
        let active = self.active.clone();
        tokio::task::spawn_blocking(move || {
            state::write_record(
                &directory.root.join(P::SPEC.name),
                &file,
                &record,
                RECORD_LIMIT,
            )?;
            slot.record = record;
            slot.pending = None;
            let mut active = active.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(old) = active.remove(&hash) {
                old.source.revoke_session();
            }
            if let Some(next) = next {
                active.insert(hash, next);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    fn get_source(&self, hash: &str) -> Option<Source> {
        self.active
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(hash)
            .map(|entry| entry.source.clone())
    }

    fn logged_in(&self, hash: &str, record: &Record) -> bool {
        record.credentials.is_some()
            && record.expires_at(&P::SPEC) > OffsetDateTime::now_utc().unix_timestamp()
            && self
                .get_source(hash)
                .is_none_or(|source| source.session_valid())
    }

    async fn handle(
        &self,
        host: &dyn Host,
        hash: String,
        command: Command<P::Action>,
    ) -> Result<Value> {
        let slot = self
            .slot(&hash)
            .ok_or_else(|| anyhow::anyhow!("账号数量已达上限"))?;
        let mut slot = slot.lock_owned().await;
        let logged_in = self.logged_in(&hash, &slot.record);
        let Slot {
            record, pending, ..
        } = &mut *slot;
        let change = match command {
            Command::Account(Action::GetStatus { summary_only }) => {
                let now = OffsetDateTime::now_utc().unix_timestamp();
                let expire = record.expires_at(&P::SPEC);
                let mut data = json!({
                    "hash": hash, "logged_in": logged_in,
                    "status": if logged_in { "active" } else if record.credentials.is_some() { "expired" } else { "pending" },
                    "login_time": timestamp(record.login_time),
                    "expire_time": timestamp(if record.login_time > 0 { expire } else { 0 }),
                    "expires_in_days": if logged_in { (expire - now).max(0) / 86_400 } else { 0 },
                });
                // The account overview must not start a QR login or load the target list.
                if !summary_only {
                    data[P::SPEC.display] = json!(record.display);
                    P::status(host.http(), pending, logged_in, &record.targets, &mut data).await?;
                }
                Change::Reply(data)
            }
            Command::Account(Action::Logout) => {
                let next = Record {
                    targets: record.targets.clone(),
                    ..Record::default()
                };
                self.save(hash, slot, next).await?;
                return Ok(json!({"status": "pending"}));
            }
            Command::Account(Action::TestSearch {
                keyword,
                max_results,
            }) => {
                let source = self
                    .get_source(&hash)
                    .filter(|_| logged_in)
                    .ok_or_else(|| anyhow::anyhow!("请先登录并配置搜索来源"))?;
                let targets = record.targets.clone();
                drop(slot);
                let keyword = keyword.trim();
                ensure!(
                    !keyword.is_empty() && keyword.len() <= 512,
                    "请填写有效的搜索关键词"
                );
                let mut response = host
                    .test_search(
                        SearchRequest {
                            kw: keyword.into(),
                            src: "plugin".into(),
                            res: "all".into(),
                            plugins: vec![P::SPEC.name.into()],
                            refresh: true,
                            ..Default::default()
                        },
                        source.clone(),
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("搜索服务暂不可用"))?;
                ensure!(source.session_valid(), "上游登录态已失效或已更新");
                P::check_search(&response)?;
                let count = response.results.len();
                response
                    .results
                    .truncate(max_results.unwrap_or(10).clamp(1, 100));
                let mut data = json!({
                    "keyword": keyword,
                    "total_results": count,
                    "results": response.management_results(),
                });
                P::search_targets(&mut data, &targets);
                return Ok(data);
            }
            Command::Site(action) => {
                P::handle(host.http(), pending, logged_in, &record.display, action).await?
            }
        };
        self.apply(hash, slot, change).await
    }

    async fn apply(
        &self,
        hash: String,
        mut slot: OwnedMutexGuard<Slot<P>>,
        change: Change,
    ) -> Result<Value> {
        let record = &slot.record;
        match change {
            Change::Reply(data) => {
                Slot::track_pending(&mut slot);
                Ok(data)
            }
            Change::Login(credentials, display, data) => {
                let next = Record {
                    credentials: Some(credentials),
                    display,
                    targets: record.targets.clone(),
                    login_time: OffsetDateTime::now_utc().unix_timestamp(),
                };
                slot.pending = None;
                self.save(hash, slot, next).await?;
                Ok(data)
            }
            Change::Targets(targets, data) => {
                if record.targets != targets {
                    let next = Record {
                        targets,
                        ..record.clone()
                    };
                    self.save(hash, slot, next).await?;
                }
                Ok(data)
            }
        }
    }
}

#[async_trait]
impl<P: Protocol> Manager for Accounts<P> {
    fn credentials(&self) -> Option<&Arc<CredentialStore>> {
        Some(&self.credentials)
    }

    fn session(&self) -> Option<Source> {
        let active = self.active.read().unwrap_or_else(PoisonError::into_inner);
        let now = OffsetDateTime::now_utc().unix_timestamp();
        active
            .values()
            .filter(|entry| entry.expire_time > now && entry.source.session_valid())
            .max_by_key(|entry| entry.login_time)
            .map(|entry| entry.source.clone())
    }

    async fn manage(
        self: Arc<Self>,
        host: &dyn Host,
        id: String,
        body: Option<Value>,
    ) -> Result<Value> {
        let Some(command) = body.and_then(|value| serde_json::from_value(value).ok()) else {
            return Ok(reject("无效的账号管理请求"));
        };
        Ok(
            match self.handle(host, id.to_ascii_lowercase(), command).await {
                Ok(data) => success(P::message(&data), data),
                Err(error) => reject(&P::error(&error)),
            },
        )
    }
}

fn timestamp(value: i64) -> String {
    if value == 0 {
        return String::new();
    }
    OffsetDateTime::from_unix_timestamp(value)
        .ok()
        .and_then(|at| at.format(&Rfc3339).ok())
        .unwrap_or_default()
}

pub(crate) fn error_message(error: &anyhow::Error) -> String {
    if let Some(Error::Http(error)) = error.downcast_ref::<Error>() {
        return match error.status() {
            Some(status) => format!("登录上游返回 HTTP {}", status.as_u16()),
            None => "登录上游连接失败，请重试".into(),
        };
    }
    if error.is::<Error>()
        || error.is::<serde_json::Error>()
        || error.is::<url::ParseError>()
        || error.is::<std::str::Utf8Error>()
    {
        return "登录上游响应异常，请重试".into();
    }
    error.to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::management::TestHost;

    pub(crate) async fn check_activation<P: Protocol>(pending: P, login: Change) -> Result<()> {
        let root = tempfile::tempdir()?;
        let directory = Arc::new(AccountDirectory::open(root.path())?);
        let plugin = Accounts::<P>::load(directory.clone())?;
        let hash = "f".repeat(64);
        let slot = plugin
            .slot(&hash)
            .ok_or_else(|| anyhow::anyhow!("missing slot"))?;
        let mut locked = slot.clone().lock_owned().await;
        locked.pending = Some(pending);
        Slot::track_pending(&mut locked);
        assert!(plugin.session().is_none());
        assert_eq!(fs::read_dir(&plugin.root)?.count(), 0);
        plugin.apply(hash.clone(), locked, login).await?;
        let prior = plugin
            .session()
            .ok_or_else(|| anyhow::anyhow!("missing source"))?;
        assert!(slot.lock().await.pending.is_none());
        let file = fs::read_to_string(plugin.root.join(format!("{hash}.json")))?;
        assert!(!file.contains("never-persist-me"));
        assert!(Accounts::<P>::load(directory)?.session().is_some());
        plugin
            .handle(
                &TestHost(Http::new(1)?),
                hash,
                Command::Account(Action::Logout),
            )
            .await?;
        assert!(!prior.session_valid());
        assert!(plugin.session().is_none());
        Ok(())
    }
}
