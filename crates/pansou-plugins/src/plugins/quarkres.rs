use crate::common::{AsyncPlugin, PluginError, SearchContext, quark_feed};
use async_trait::async_trait;

pub(super) const BASE: &str = "https://squark.cc.cd/";

pub struct QuarkRes;

#[async_trait]
impl AsyncPlugin for QuarkRes {
    fn name(&self) -> &str {
        "quarkres"
    }
    fn priority(&self) -> u8 {
        2
    }

    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let rows = quark_feed::fetch(ctx, BASE, keyword).await?;
        if !rows.is_empty() {
            ctx.publish(rows).await?;
        }
        Ok(())
    }
}

#[test]
fn matches_go_and_requires_a_quark_host() -> Result<(), PluginError> {
    use quark_feed::decode;

    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/fixtures/quarkres_go.json"))?;
    let raw = fixture["pages"]["/api/search"]
        .as_str()
        .ok_or(PluginError::Invalid)?;
    crate::common::compare_fixture(decode(raw.as_bytes(), None)?, fixture["results"].clone())?;
    assert!(
        decode(
            raw.replace("pan.quark.cn", "pan.quark.cn.example.org")
                .as_bytes(),
            None,
        )?
        .is_empty()
    );
    assert!(decode(br#"{"code":403,"data":[]}"#, None).is_err());
    Ok(())
}
