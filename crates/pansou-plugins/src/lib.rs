mod common;
mod plugins;

pub use common::management;
pub use common::{AsyncPlugin, BatchData, HtmlPlugin, PluginError, SearchContext};
// Keep the old public constructor as an alias of the single registered source.
pub use plugins::QuarkRes as Imjiaozi;
pub use plugins::{
    ACCOUNT_PLUGINS, Aipan, Btbtlb, Erxiaopan, Gying, GyingSite, HTML_RULES, Haitunsou, Hjzhencai,
    IkanTv, Lou1, Meitizy, Melost, Miosou, Nyaa, Qqpd, QuarkRes, QuarkTv, Susu, Telegram,
    ThePirateBay, U3c3, Vod, Weibo, Woniu, Woog, Xiaoyu, XkykMovie, Yunso, builtin_accounts,
    builtin_plugins, builtin_rule, validated_rule,
};
