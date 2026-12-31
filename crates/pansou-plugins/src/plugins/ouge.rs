use crate::common::movie_feed::MovieFeed;

pub(super) static SOURCE: MovieFeed = MovieFeed {
    name: "ouge",
    priority: 2,
    target: "https://woog.nxog.eu.org/",
    kind,
};

fn kind(tag: &str, detected: &'static str) -> &'static str {
    match tag.trim().to_ascii_uppercase().as_str() {
        "BD" => "baidu",
        "KG" => "quark",
        "UC" => "uc",
        "ALY" => "aliyun",
        "XL" => "xunlei",
        "TY" => "tianyi",
        "115" => "115",
        "MB" => "mobile",
        "123" => "123",
        "PK" => "pikpak",
        _ => detected,
    }
}
