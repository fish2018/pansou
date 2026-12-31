use super::quarkres;
use crate::common::{AsyncPlugin, PluginError, SearchContext, quark_feed};
use async_trait::async_trait;
use pansou_core::Record;
use tokio::time::{Duration, Instant, timeout};

const BASE: &str = "https://imjiaozi.cc.cd/";

pub struct Imjiaozi;

// The two hosts serve the same catalog, including legacy quarkres-* IDs.
// The search service uses the ID prefix for attribution and ranking.
fn assign_source(row: &mut Record) {
    let id = row.unique_id.trim();
    let id = id
        .strip_prefix("quarkres-")
        .or_else(|| id.strip_prefix("imjiaozi-"))
        .unwrap_or(id);
    let id = if id.is_empty() { &row.links[0].url } else { id };
    row.unique_id = format!("imjiaozi-{id}");
}

async fn fetch(ctx: &SearchContext, keyword: &str) -> Result<Vec<Record>, PluginError> {
    // Leave time for the original host on a standalone search. If quarkres
    // is in this batch it already owns that request, even with serial dispatch.
    let remaining = ctx
        .request_deadline
        .saturating_duration_since(Instant::now());
    let budget = (remaining / 2).max(Duration::from_secs(1));
    let result = timeout(budget, quark_feed::fetch(ctx, BASE, keyword))
        .await
        .unwrap_or(Err(PluginError::Timeout));
    let unavailable = match &result {
        Err(PluginError::Timeout) => true,
        Err(PluginError::Network(pansou_net::Error::Http(error))) => {
            error.is_connect() || error.is_timeout()
        }
        _ => false,
    };
    if unavailable && !ctx.batch_data.quarkres_selected && Instant::now() < ctx.background_deadline
    {
        return quark_feed::fetch(ctx, quarkres::BASE, keyword).await;
    }
    result
}

#[async_trait]
impl AsyncPlugin for Imjiaozi {
    fn name(&self) -> &str {
        "imjiaozi"
    }

    fn priority(&self) -> u8 {
        2
    }

    async fn search(&self, ctx: &SearchContext, keyword: &str) -> Result<(), PluginError> {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            return Ok(());
        }
        let mut rows = fetch(ctx, keyword).await?;
        for row in &mut rows {
            assign_source(row);
        }
        if !rows.is_empty() {
            ctx.publish(rows).await?;
        }
        Ok(())
    }
}

#[test]
fn keeps_quark_shares_and_identifies_the_selected_source() -> Result<(), PluginError> {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/fixtures/quarkres_go.json"))?;
    let raw = fixture["pages"]["/api/search"]
        .as_str()
        .ok_or(PluginError::Invalid)?;
    let mut rows = quark_feed::decode(raw.as_bytes(), None)?;
    assert_eq!(rows.len(), 1);
    let row = &mut rows[0];
    for id in ["quarkres-123", "imjiaozi-123", "123"] {
        row.unique_id = id.into();
        assign_source(row);
        assert_eq!(row.unique_id, "imjiaozi-123");
        assert_eq!(row.source(), "plugin:imjiaozi");
    }
    assert_eq!(row.links.len(), 1);
    assert_eq!(row.links[0].password, "abcd");
    assert_eq!(row.links[0].datetime, row.datetime);
    Ok(())
}
