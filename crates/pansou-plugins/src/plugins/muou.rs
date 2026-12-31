use crate::common::mirror_catalog::{Downloads, MirrorCatalog, serial_info};
use regex::Regex;
use std::sync::LazyLock;

pub(super) static SOURCE: MirrorCatalog = MirrorCatalog {
    name: "muou",
    mirrors: MIRRORS,
    detail_id: &DETAIL,
    retry_ms: &[200, 400],
    cache_control: Some("max-age=0"),
    title: |anchor| Some(anchor.text().trim().to_owned()),
    info: serial_info,
    downloads: Downloads::ClipboardAndLinks,
};

const MIRRORS: &[&str] = &[
    "https://www.muoua.top",
    "http://www.muoua.top",
    "https://333.333291.xyz",
    "http://333.333291.xyz",
    "https://666.666291.xyz",
    "http://666.666291.xyz",
];

static DETAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"/vod/detail/id/([0-9]+)\.html").unwrap_or_else(|e| panic!("{e}"))
});
