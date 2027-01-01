use crate::common::{mirror_catalog::MirrorCatalog, mirrors::Mirrors};
use regex::Regex;
use std::sync::LazyLock;

static DETAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/voddetail/([0-9]+)\.html$").unwrap_or_else(|e| panic!("{e}")));

pub(crate) static SOURCE: MirrorCatalog = MirrorCatalog {
    name: "wanou",
    mirrors: Mirrors::new(&["https://woggpan.888484.xyz", "https://www.wogg.net"]),
    short_paths: true,
    detail_id: &DETAIL,
    ..super::muou::SOURCE
};
