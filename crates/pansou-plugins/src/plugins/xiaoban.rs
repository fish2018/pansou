use crate::common::{mirror_catalog::MirrorCatalog, mirrors::Mirrors};

// Prefer the direct entry point. A redirect alone cannot authorize a new origin.
pub(super) static SOURCE: MirrorCatalog = MirrorCatalog {
    name: "xiaoban",
    mirrors: Mirrors::new(&[
        "http://103.40.14.172:12512",
        "http://38.76.197.172:12521",
        "http://xsayang.fun:12512",
    ]),
    ..super::huban::SOURCE
};
