use super::{CacheUsage, Entry, Store, Write, layout, now};
use anyhow::{Result, ensure};
use pansou_core::Config;
use ring::{
    aead, hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::Deserialize;
use std::{fs, io::Write as _, path::Path};

const LEGACY_CHECK_ENCODING: u8 = 3;
const CHECK_ENCODING: u8 = 4;
const MAX_SEALED: usize = 16 << 10;

#[derive(Deserialize)]
pub struct CheckEntry {
    pub state: String,
    pub summary: String,
    pub checked_at: u128,
    pub expires_at: u128,
    pub classification_version: u8,
}

pub struct CheckStore {
    store: Store,
    index: hmac::Key,
    cipher: aead::LessSafeKey,
}

impl Store {
    pub fn open_with_checks(config: &Config) -> Result<(Self, Option<CheckStore>)> {
        let Some(root) = &config.cache else {
            return Ok((Self::open(config)?, None));
        };
        layout::migrate_directories(root)?;
        let mut search = config.clone();
        search.cache = Some(root.join("search"));
        let mut checks = config.clone();
        checks.cache_bytes /= 8;
        checks.budget.redb_bytes /= 8;
        checks.budget.queue_bytes = (config.budget.queue_bytes / 16).min(512 << 10);
        checks.budget.l1_bytes = 0; // CheckService owns its own weighted L1.
        search.cache_bytes -= checks.cache_bytes;
        search.budget.redb_bytes -= checks.budget.redb_bytes;
        search.budget.queue_bytes -= checks.budget.queue_bytes;
        let store = Self::open(&search)?;
        let disk = CheckStore::open(&root.join("checks"), &checks)
            .map_err(|error| {
                tracing::warn!(%error, "check cache unavailable, using memory only");
            })
            .ok();
        Ok((store, disk))
    }
}

// Called under the directory lock. A missing key makes pre-existing rows cold.
fn keys(dir: &Path) -> Result<[u8; 64]> {
    let path = dir.join("keys");
    if path.try_exists()? {
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            meta.is_file() && meta.len() == 64,
            "invalid check cache key file"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                meta.permissions().mode() & 0o077 == 0,
                "check cache key file must be private"
            );
        }
        return fs::read(path)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid check cache key length"));
    }
    let mut bytes = [0; 64];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("check cache key generation failed"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)?;
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(bytes)
}

impl CheckStore {
    fn open(dir: &Path, config: &Config) -> Result<Self> {
        let (lock, parts) = layout::open(dir, config, "checks")?;
        let keys = keys(dir)?;
        let cipher = aead::UnboundKey::new(&aead::AES_256_GCM, &keys[32..])
            .map_err(|_| anyhow::anyhow!("invalid check cache encryption key"))?;
        Ok(Self {
            store: Store::start(config, Some(lock), parts),
            index: hmac::Key::new(hmac::HMAC_SHA256, &keys[..32]),
            cipher: aead::LessSafeKey::new(cipher),
        })
    }

    pub fn key(&self, proxy: &str, disk: &str, url: &str, password: &str) -> String {
        let mut digest = hmac::Context::with_key(&self.index);
        digest.update(b"pansou/check/v1");
        for field in [proxy, disk, url, password] {
            digest.update(&(field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        hex::encode(digest.sign())
    }

    pub async fn get(&self, key: &str) -> Option<CheckEntry> {
        let shard = self.store.shard(key)?;
        let slot = self.store.locks.get(key).lock_owned().await;
        let (encoding, mut sealed) = Store::read_entry(shard, key, &slot, |entry| {
            (matches!(entry.encoding, LEGACY_CHECK_ENCODING | CHECK_ENCODING)
                && !entry.compressed
                && entry.expires_at > now()
                && entry.len == entry.body.len()
                && entry.len <= MAX_SEALED)
                .then(|| (entry.encoding, entry.body.to_vec()))
        })
        .await
        .ok()??;
        let (nonce, body) = sealed.split_at_mut_checked(aead::NONCE_LEN)?;
        let bytes = self
            .cipher
            .open_in_place(
                aead::Nonce::try_assume_unique_for_key(nonce).ok()?,
                aead::Aad::from(key.as_bytes()),
                body,
            )
            .ok()?;
        if encoding == CHECK_ENCODING {
            return postcard::from_bytes(bytes).ok();
        }
        let (state, summary, checked_at, expires_at) = postcard::from_bytes(bytes).ok()?;
        Some(CheckEntry {
            state,
            summary,
            checked_at,
            expires_at,
            classification_version: 0,
        })
    }

    pub async fn put(
        &self,
        key: String,
        state: &str,
        summary: &str,
        checked_at: u128,
        expires_at: u128,
        classification_version: u8,
    ) -> Result<Write> {
        let expiry = u64::try_from(expires_at.div_ceil(1000))?;
        if expiry <= now() || checked_at >= expires_at || summary.len() > MAX_SEALED - 128 {
            return Ok(Write::L1Only);
        }
        let fields = (state, summary, checked_at, expires_at);
        let (encoding, mut body) = if classification_version == 0 {
            (LEGACY_CHECK_ENCODING, postcard::to_allocvec(&fields)?)
        } else {
            (
                CHECK_ENCODING,
                postcard::to_allocvec(&(
                    state,
                    summary,
                    checked_at,
                    expires_at,
                    classification_version,
                ))?,
            )
        };
        let mut nonce = [0; aead::NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("nonce generation failed"))?;
        self.cipher
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(key.as_bytes()),
                &mut body,
            )
            .map_err(|_| anyhow::anyhow!("check cache encryption failed"))?;
        let sealed = [nonce.as_slice(), &body].concat();
        let Some(shard) = self.store.shard(&key) else {
            return Ok(Write::Disabled);
        };
        let slot = self.store.locks.get(&key);
        let mut pending = slot.lock().await;
        let generation = self.store.next_generation();
        let bytes = postcard::to_allocvec(&Entry {
            schema: 1,
            generation,
            revision: 0,
            expires_at: expiry,
            encoding,
            compressed: false,
            len: sealed.len(),
            body: &sealed,
        })?;
        Ok(self.store.enqueue(
            shard,
            key,
            (generation, 0),
            bytes,
            slot.clone(),
            &mut pending,
        ))
    }

    pub fn usage(&self) -> CacheUsage {
        self.store.usage()
    }
    pub async fn shutdown(self) -> Result<()> {
        self.store.shutdown().await
    }
}
