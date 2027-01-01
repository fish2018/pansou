use crate::common::{mirror_catalog::MirrorCatalog, mirrors::Mirrors};

// The old JSON feed now answers with a domain notice. The public catalog
// still exposes per-title downloads on each of the three origins.
pub(crate) static SOURCE: MirrorCatalog = MirrorCatalog {
    name: "ouge",
    mirrors: Mirrors::new(&[
        "https://woog.nxog.eu.org/",
        "https://woog.430520.xyz/",
        "https://ogkk.nxog.eu.org/",
    ]),
    ..super::muou::SOURCE
};
