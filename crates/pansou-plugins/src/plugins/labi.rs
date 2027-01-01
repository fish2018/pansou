use crate::common::{mirror_catalog::MirrorCatalog, mirrors::Mirrors};

pub(super) static SOURCE: MirrorCatalog = MirrorCatalog {
    name: "labi",
    mirrors: Mirrors::new(&["http://tvpanpan.site", "https://www.mmpanpan.site"]),
    ..super::muou::SOURCE
};
