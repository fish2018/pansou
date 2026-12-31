use super::{Service, Source};
use anyhow::{Context, Result, ensure};
use pansou_plugins::{builtin_rule, validated_rule};
use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};

const MAX_RULE_BYTES: u64 = 64 << 10;

fn read_rule(path: &Path) -> Result<String> {
    let name = path.display();
    let meta = fs::metadata(path).with_context(|| format!("reading {name} rule"))?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_RULE_BYTES,
        "invalid {name} rule file or size"
    );
    let mut text = String::new();
    File::open(path)?
        .take(MAX_RULE_BYTES + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("decoding {name} rule"))?;
    ensure!(text.len() as u64 <= MAX_RULE_BYTES, "oversized {name} rule");
    Ok(text)
}

fn prepare(dir: &Path, mut plugins: Vec<Source>) -> Result<(Vec<Source>, usize)> {
    let mut inputs = Vec::new();
    for plugin in &mut plugins {
        let name = plugin.name();
        if builtin_rule(name).is_none() {
            continue;
        }
        let path = dir.join(format!("{name}.toml"));
        let text = read_rule(&path)?;
        *plugin = validated_rule(name, &text)
            .with_context(|| format!("validating {name} rule and replaying fixture"))?;
        inputs.push((path, text));
    }
    // Reject a batch if a deployment rewrote files during compilation or replay.
    for (path, text) in &inputs {
        ensure!(read_rule(path)? == *text, "rules changed during reload");
    }
    Ok((plugins, inputs.len()))
}

impl Service {
    /// Publish a new upstream session if the caller still owns the old generation.
    /// The caller supplies a fresh opaque scope after a session or permission change.
    /// API authorization for selecting a private source belongs to the caller.
    pub async fn replace_plugin_session(&self, expected: [u8; 16], next: Source) -> Result<()> {
        ensure!(
            next.cache_scope().is_some_and(|scope| *scope != expected),
            "replacement requires a new plugin session scope"
        );
        let _reload = self.reload.lock().await;
        ensure!(
            !self.cancel.token().is_cancelled(),
            "service is shutting down"
        );
        let old = {
            let mut active = self
                .plugins
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current = active
                .iter_mut()
                .find(|source| source.name() == next.name())
                .context("plugin is not registered")?;
            ensure!(
                current.cache_scope() == Some(&expected),
                "stale plugin session"
            );
            std::mem::replace(current, next)
        };
        drop(old);
        Ok(())
    }

    /// Replace all enabled TOML rules in one operation. Native plugins keep their state.
    pub async fn reload_rules(&self, dir: &Path) -> Result<usize> {
        let _reload = self.reload.lock().await;
        let current = self
            .plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let dir = dir.to_owned();
        let (next, count) = tokio::task::spawn_blocking(move || prepare(&dir, current)).await??;
        let old = {
            let mut active = self
                .plugins
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *active, next)
        };
        drop(old);
        Ok(count)
    }
}
