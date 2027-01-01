mod aipan;
mod btbtlb;
mod buerchen;
mod clxiong;
mod cyg;
mod detail_search;
mod duoduo;
mod dygang;
mod dyyjpro;
mod erxiaopan;
mod gying;
mod haitunsou;
mod hjzhencai;
mod huban;
mod ikantv;
mod imjiaozi;
mod jutoushe;
mod kkv;
mod labi;
mod leso;
mod lou1;
mod meitizy;
mod melost;
mod miosou;
mod muou;
mod nyaa;
pub(crate) mod ouge;
mod qqpd;
mod quark4k;
mod quarkres;
mod quarktv;
mod share_search;
mod susu;
mod telegram;
mod thepiratebay;
#[cfg(test)]
mod ting77;
mod u3c3;
pub(crate) mod wanou;
mod weibo;
mod woniu;
mod xb6v;
mod xiaoban;
#[cfg(test)]
mod xiaokupan;
mod xiaoyu;
mod xkykmovie;
mod xuexizhinan;
#[path = "5266ys.rs"]
mod ys5266;
mod yunso;
#[cfg(test)]
mod zlxapp;

pub use aipan::Aipan;
pub use btbtlb::Btbtlb;
pub use erxiaopan::Erxiaopan;
pub use gying::{Gying, GyingSite};
pub use haitunsou::Haitunsou;
pub use hjzhencai::Hjzhencai;
pub use ikantv::IkanTv;
pub use imjiaozi::Imjiaozi;
pub use lou1::Lou1;
pub use meitizy::Meitizy;
pub use melost::Melost;
pub use miosou::Miosou;
pub use nyaa::Nyaa;
pub use qqpd::Qqpd;
pub use quarkres::QuarkRes;
pub use quarktv::QuarkTv;
pub use susu::Susu;
pub use telegram::Telegram;
pub use thepiratebay::ThePirateBay;
pub use u3c3::U3c3;
pub use weibo::Weibo;
pub use woniu::Woniu;
pub use xiaoyu::Xiaoyu;
pub use xkykmovie::XkykMovie;
pub use yunso::Yunso;

use crate::common::{
    AsyncPlugin, HtmlPlugin, PluginError, SearchContext, html::HtmlSource,
    mirror_catalog::MirrorCatalog,
};
use async_trait::async_trait;
use pansou_core::Config;
use std::sync::Arc;

// Keep the public selectors for callers that construct individual sources directly.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Vod {
    Huban,
    Muou,
    Labi,
    Xiaoban,
}

impl Vod {
    pub(crate) fn site(self) -> &'static MirrorCatalog {
        match self {
            Self::Huban => &huban::SOURCE,
            Self::Muou => &muou::SOURCE,
            Self::Labi => &labi::SOURCE,
            Self::Xiaoban => &xiaoban::SOURCE,
        }
    }
}

#[async_trait]
impl AsyncPlugin for Vod {
    fn cache_version(&self) -> &str {
        "2"
    }

    fn name(&self) -> &str {
        self.site().name
    }

    fn priority(&self) -> u8 {
        2
    }

    fn independent_details(&self) -> bool {
        true
    }

    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        self.site().search(ctx, keyword).await
    }
}

#[derive(Clone, Copy)]
pub enum Woog {
    Ouge,
    Wanou,
}

#[async_trait]
impl AsyncPlugin for Woog {
    fn name(&self) -> &str {
        match self {
            Self::Ouge => ouge::SOURCE.name,
            Self::Wanou => wanou::SOURCE.name,
        }
    }
    fn priority(&self) -> u8 {
        match self {
            Self::Ouge => 2,
            Self::Wanou => 1,
        }
    }
    fn independent_details(&self) -> bool {
        true
    }
    fn cache_version(&self) -> &str {
        "3"
    }
    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        match self {
            Self::Ouge => ouge::SOURCE.search(ctx, keyword).await,
            Self::Wanou => wanou::SOURCE.search(ctx, keyword).await,
        }
    }
}

pub const HTML_RULES: [&str; 9] = [
    "clxiong", "duoduo", "dyyjpro", "5266ys", "dygang", "jutoushe", "kkv", "leso", "xb6v",
];

/// Original rule bytes used for both default compilation and cache versioning.
pub fn builtin_rule(name: &str) -> Option<&'static str> {
    html_source(name).map(|source| source.rule)
}

pub fn validated_rule(name: &str, raw: &str) -> Result<Arc<dyn AsyncPlugin>, PluginError> {
    let rule = HtmlPlugin::compile(name, Some(raw))?;
    rule.replay()?;
    Ok(Arc::new(rule))
}

#[test]
fn builtins_pass_offline_replay_and_changed_selectors_must_match_go() -> Result<(), PluginError> {
    for name in HTML_RULES {
        HtmlPlugin::builtin(name)?.replay()?;
    }
    let mirror = dyyjpro::SOURCE
        .rule
        .replace("https://dyyjpro.com/", "http://127.0.0.1:8889/");
    assert!(validated_rule("dyyjpro", &mirror)?.independent_details());
    let raw = kkv::SOURCE.rule;
    let mirror = raw.replace("http://kkv.q-23.cn/", "http://127.0.0.1:8889/");
    validated_rule("kkv", &mirror)?;
    let mirror = xb6v::SOURCE
        .rule
        .replace("https://www.66ss.org/", "https://www.xb6v.com/");
    assert!(validated_rule("xb6v", &mirror)?.independent_details());
    for invalid in [
        raw.replace(".entry-content", ".missing"),
        raw.replace("max_pages = 1", "max_pages = 2"),
        raw.replace("path = \"/\"", "path = \"//other.invalid/\""),
    ] {
        assert!(validated_rule("kkv", &invalid).is_err());
    }
    Ok(())
}

impl HtmlPlugin {
    pub fn builtin(name: &str) -> Result<Self, PluginError> {
        Self::compile(name, None)
    }

    pub(crate) fn compile(name: &str, replacement: Option<&str>) -> Result<Self, PluginError> {
        let source = html_source(name).ok_or(PluginError::Invalid)?;
        Self::from_source(name, source, replacement.unwrap_or(source.rule))
    }
}

fn html_source(name: &str) -> Option<&'static HtmlSource> {
    Some(match name {
        "clxiong" => &clxiong::SOURCE,
        "duoduo" => &duoduo::SOURCE,
        "dyyjpro" => &dyyjpro::SOURCE,
        "leso" => &leso::SOURCE,
        "jutoushe" => &jutoushe::SOURCE,
        "kkv" => &kkv::SOURCE,
        "5266ys" => &ys5266::SOURCE,
        "dygang" => &dygang::SOURCE,
        "xb6v" => &xb6v::SOURCE,
        _ => return None,
    })
}

pub const ACCOUNT_PLUGINS: &[crate::management::Registration] = &[
    gying::MANAGEMENT,
    qqpd::MANAGEMENT,
    weibo::MANAGEMENT,
    woniu::MANAGEMENT,
];

pub fn builtin_accounts(
    config: &Config,
) -> anyhow::Result<Vec<Arc<crate::management::AccountPlugin>>> {
    crate::management::load(config, ACCOUNT_PLUGINS)
}

pub fn builtin_plugins(config: &mut Config) -> Result<Vec<Arc<dyn AsyncPlugin>>, url::ParseError> {
    // A service can be rebuilt from its effective config. Re-plan from the
    // original L1 allowance even if the set of enabled catalogs changed.
    config.budget.l1_bytes += std::mem::take(&mut config.budget.detail_cache_bytes)
        + std::mem::take(&mut config.budget.view_cache_bytes);
    let mut plugins: Vec<Arc<dyn AsyncPlugin>> = Vec::new();
    let enabled = |name: &str| {
        config.plugins_enabled && config.plugins.iter().any(|s| s.eq_ignore_ascii_case(name))
    };
    if enabled("btbtlb") {
        plugins.push(Arc::new(Btbtlb));
    }
    if enabled("buerchen") {
        plugins.push(Arc::new(buerchen::Buerchen));
    }
    if enabled("cyg") {
        plugins.push(Arc::new(cyg::Cyg::default()));
    }
    if enabled("lou1") {
        plugins.push(Arc::new(Lou1));
    }
    // Split the original detail allowance among enabled catalogs.
    let catalogs = ["hjzhencai", "erxiaopan", "xuexizhinan"]
        .into_iter()
        .filter(|id| enabled(id))
        .count();
    let detail_budget = (config.budget.l1_bytes / 8).min(1 << 20);
    if let Some(bytes) = detail_budget.checked_div(catalogs) {
        config.budget.detail_cache_bytes = bytes * catalogs;
        config.budget.l1_bytes -= config.budget.detail_cache_bytes;
        if enabled("hjzhencai") {
            plugins.push(Arc::new(Hjzhencai::new(bytes)));
        }
        if enabled("erxiaopan") {
            plugins.push(Arc::new(Erxiaopan::new(bytes)));
        }
        if enabled("xuexizhinan") {
            plugins.push(Arc::new(xuexizhinan::Guide::new(bytes)));
        }
    }
    if enabled("xiaoyu") {
        plugins.push(Arc::new(Xiaoyu));
    }
    if enabled("haitunsou") {
        plugins.push(Arc::new(Haitunsou));
    }
    if enabled("ikantv") {
        plugins.push(Arc::new(IkanTv));
    }
    if enabled("melost") {
        plugins.push(Arc::new(Melost));
    }
    if enabled("nyaa") {
        plugins.push(Arc::new(Nyaa));
    }
    if enabled("thepiratebay") {
        plugins.push(Arc::new(ThePirateBay::new()?));
    }
    if enabled("susu") {
        plugins.push(Arc::new(Susu));
    }
    if enabled("yunso") {
        plugins.push(Arc::new(Yunso));
    }
    if enabled("u3c3") {
        plugins.push(Arc::new(U3c3::new()?));
    }
    if enabled("meitizy") {
        plugins.push(Arc::new(Meitizy));
    }
    for source in [quark4k::QUARK4K, quark4k::DYYJ, quark4k::QUARKSOO] {
        if enabled(source.id) {
            plugins.push(Arc::new(source));
        }
    }
    if enabled("yunsou") {
        plugins.push(Arc::new(share_search::Yunsou));
    }
    for source in [
        share_search::ShareSearch::Duanjuw,
        share_search::ShareSearch::Feikuai,
    ] {
        if enabled(source.name()) {
            plugins.push(Arc::new(source));
        }
    }
    for source in [
        detail_search::DetailSearch::Diduan,
        detail_search::DetailSearch::Xiaozhang,
        detail_search::DetailSearch::Hdmoli,
        detail_search::DetailSearch::Sousou,
        detail_search::DetailSearch::Clmao,
        detail_search::DetailSearch::Zxzj,
    ] {
        if enabled(source.name()) {
            plugins.push(Arc::new(source));
        }
    }
    if enabled("quarkres") {
        plugins.push(Arc::new(QuarkRes));
    }
    if enabled("imjiaozi") {
        plugins.push(Arc::new(Imjiaozi));
    }
    if enabled("xkykmovie") {
        plugins.push(Arc::new(XkykMovie));
    }
    if enabled("quarktv") {
        plugins.push(Arc::new(QuarkTv));
    }
    for source in [Vod::Huban, Vod::Muou, Vod::Labi, Vod::Xiaoban] {
        if enabled(source.name()) {
            plugins.push(Arc::new(source));
        }
    }
    for source in [Woog::Ouge, Woog::Wanou] {
        if enabled(source.name()) {
            plugins.push(Arc::new(source));
        }
    }
    for name in HTML_RULES {
        if enabled(name) {
            match HtmlPlugin::builtin(name) {
                Ok(plugin) => plugins.push(Arc::new(plugin)),
                Err(error) => tracing::warn!(%name, %error, "could not load HTML plugin rule"),
            }
        }
    }
    Ok(plugins)
}

#[test]
fn screened_sources_register_once_and_retired_names_are_ignored() -> Result<(), url::ParseError> {
    let active = [
        "dyyjpro",
        "cyg",
        "duoduo",
        "haitunsou",
        "ikantv",
        "jutoushe",
        "kkv",
        "lou1",
        "melost",
        "meitizy",
        "ouge",
        "quarktv",
        "wanou",
        "xiaoyu",
        "yunso",
        "quarkres",
        "quark4k",
        "imjiaozi",
        "xkykmovie",
        "xuexizhinan",
        "duanjuw",
        "diduan",
        "xiaozhang",
        "hdmoli",
        "sousou",
        "clmao",
        "zxzj",
        "yunsou",
        "feikuai",
        "dyyj",
        "quarksoo",
        "huban",
        "labi",
        "xiaoban",
        "muou",
        "clxiong",
        "u3c3",
        "5266ys",
        "dygang",
        "leso",
        "btbtlb",
        "buerchen",
        "hjzhencai",
        "erxiaopan",
        "nyaa",
        "thepiratebay",
        "susu",
        "xb6v",
    ];
    let accounts: Vec<_> = ACCOUNT_PLUGINS.iter().map(|plugin| plugin.name).collect();
    assert_eq!(accounts, ["gying", "qqpd", "weibo", "woniu"]);
    let optional = ["imjiaozi", "xkykmovie"];
    let mut defaults: Vec<_> = active
        .into_iter()
        .filter(|name| !optional.contains(name))
        .chain(accounts)
        .collect();
    defaults.sort_unstable();
    assert_eq!(defaults.join(","), pansou_core::DEFAULT_PLUGINS);

    let mut config = Config {
        plugins: active
            .into_iter()
            .chain([
                "hunhepan",
                "yulinshufa",
                "NYAA",
                "pansearch",
                "jsnoteclub",
                "zhizhen",
                "sopanya",
                "panlian",
                "aipan",
                "libvio",
                "miosou",
                "ting77",
                "xiaokupan",
                "zlxapp",
            ])
            .map(String::from)
            .collect(),
        plugins_enabled: true,
        ..Config::with_workers(2)
    };
    let original = config.budget.l1_bytes;
    for _ in 0..2 {
        let plugins = builtin_plugins(&mut config)?;
        assert_eq!(plugins.len(), active.len());
        assert_eq!(
            config.budget.l1_bytes + config.budget.detail_cache_bytes,
            original
        );
        for name in active {
            let plugin = plugins.iter().find(|p| p.name() == name);
            assert!(plugin.is_some(), "{name}");
            if matches!(name, "huban" | "muou" | "leso" | "susu") {
                assert!(plugin.is_some_and(|p| p.independent_details()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod account_tests {
    use super::*;
    use crate::management::TestHost;
    use anyhow::Result;
    use pansou_net::Http;
    use serde_json::json;
    use std::fs;
    use time::OffsetDateTime;

    #[tokio::test]
    async fn saves_and_reloads_more_than_32_targets_per_plugin() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = Config {
            cache: Some(root.path().to_owned()),
            plugins_enabled: true,
            plugins: vec!["weibo".into(), "QQPD".into(), "qqpd".into()],
            ..Config::with_workers(2)
        };
        let host = TestHost(Http::new(1)?);
        let hash = "a".repeat(64);
        let ids: Vec<_> = (1000..1064).map(|id| id.to_string()).collect();
        let mut targets = ids.clone();
        targets.extend([ids[0].clone(), "invalid".into()]);
        for plugin in builtin_accounts(&config)? {
            let path = root
                .path()
                .join("accounts")
                .join(plugin.name)
                .join(format!("{hash}.json"));
            let record = json!({
                "credentials":{"cookie":"p_skey=test; SUB=test"}, "targets":[], "display":"fixture",
                "login_time":OffsetDateTime::now_utc().unix_timestamp()
            });
            fs::write(path, serde_json::to_vec(&record)?)?;
        }
        for reload in [false, true] {
            let plugins = builtin_accounts(&config)?;
            assert_eq!(plugins.len(), 2);
            for plugin in plugins {
                let field = if plugin.name == "weibo" {
                    "user_ids"
                } else {
                    "channels"
                };
                let action = if reload {
                    json!({"action":"get_status"})
                } else {
                    json!({"action":format!("set_{field}"), field:targets})
                };
                let result = plugin.manage(&host, hash.clone(), Some(action)).await?;
                assert_eq!(result["success"], true);
                assert_eq!(result["data"][field], json!(ids));
                if !reload {
                    assert_eq!(
                        result["data"][format!("invalid_{field}")],
                        json!(["invalid"])
                    );
                }
                assert!(plugin.session().is_some_and(|s| s.name() == plugin.name));
            }
        }
        Ok(())
    }
}
