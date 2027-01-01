use crate::common::mirror_catalog::{Downloads, MirrorCatalog, texts};
use dom_query::Selection;
use regex::Regex;
use std::sync::LazyLock;

pub(super) static SOURCE: MirrorCatalog = MirrorCatalog {
    name: "huban",
    mirrors: crate::common::mirrors::Mirrors::new(MIRRORS),
    short_paths: false,
    list_seconds: 8,
    detail_seconds: 6,
    detail_id: &DETAIL,
    retry_ms: &[100],
    cache_control: None,
    title: |anchor| {
        let title = anchor.first().text();
        let title = title.trim();
        (!title.is_empty()).then(|| title.to_owned())
    },
    info,
    downloads: Downloads::Clipboard {
        extra_hosts: &[
            "115cdn.com",
            "www.123912.com",
            "www.123865.com",
            "www.123684.com",
        ],
    },
};

const MIRRORS: &[&str] = &[
    "http://103.40.14.172:16968",
    "http://38.76.197.172:16969",
    "http://121.205.88.174:16969",
    "http://xhban.xyz:20720",
    "http://xhban.xyz",
];

static DETAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/id/([0-9]+)").unwrap_or_else(|e| panic!("{e}")));

fn info(item: &Selection<'_>) -> (String, Vec<String>) {
    let fields = item.select(".video-info-items");
    let category = fields.first().select_single(".video-info-item").text();
    let mut director = String::new();
    let mut cast = String::new();
    let mut plot = String::new();
    for field in fields.iter() {
        let label = field.select(".video-info-itemtitle").text();
        let value = field.select(".video-info-item").text();
        if label.contains("导演") {
            director.push_str(&value);
        }
        if label.contains("主演") {
            cast.push_str(&value);
        }
        if label.contains("剧情") {
            plot.push_str(&value);
        }
    }
    let quality = item.select(".video-info-header .video-info-remarks").text();
    let parts = [
        ("分类", category.trim()),
        ("导演", director.trim()),
        ("主演", cast.trim()),
        ("质量", quality.trim()),
        ("剧情", plot.trim()),
    ];
    let content = parts
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(key, value)| format!("{key}: {value}"))
        .collect::<Vec<_>>()
        .join(" | ");
    (
        content,
        texts(fields.last().select_single(".video-info-item")),
    )
}
