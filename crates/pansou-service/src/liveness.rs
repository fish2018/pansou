use serde::Serialize;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};
use time::{OffsetDateTime, format_description};
const WINDOW: usize = 20;
const MIN_ROUNDS: usize = 5;
const MAX_NAMES: usize = 4096;
const TOP: usize = 40;
#[derive(Clone, Default)]
struct Entry {
    samples: Vec<u8>,
    last_yield: Option<String>,
    last_error: Option<String>,
}
#[derive(Default)]
pub(super) struct Registry {
    plugins: BTreeMap<String, Entry>,
    channels: BTreeMap<String, Entry>,
}
impl Registry {
    pub(super) fn record(
        &mut self,
        name: &str,
        channel: bool,
        yielded: usize,
        error: Option<&str>,
    ) {
        if name.is_empty() {
            return;
        }
        let m = if channel {
            &mut self.channels
        } else {
            &mut self.plugins
        };
        if !m.contains_key(name) && m.len() >= MAX_NAMES {
            return;
        }
        let e = m.entry(name.to_owned()).or_default();
        let code = if error.is_some() {
            2
        } else if yielded > 0 {
            0
        } else {
            1
        };
        if e.samples.len() == WINDOW {
            e.samples.remove(0);
        }
        e.samples.push(code);
        if let Some(err) = error {
            e.last_error = Some(err.chars().take(120).collect());
        } else if yielded > 0 {
            e.last_yield = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|d| {
                    OffsetDateTime::from_unix_timestamp(d.as_secs().try_into().ok()?).ok()
                })
                .and_then(|date| {
                    let format = format_description::parse_borrowed::<2>(
                        "[year]-[month]-[day] [hour]:[minute]:[second]",
                    )
                    .ok()?;
                    date.format(&format).ok()
                });
            e.last_error = None;
        }
    }
    pub(super) fn snapshot(&self) -> Report {
        let mut r=Report{note:"20-round sliding window. Entries with fewer than 5 rounds are not classified. zero_yield can still receive results from background completion.".into(),..Default::default()};
        r.plugin_total = self.plugins.len();
        r.channel_total = self.channels.len();
        fill(
            &self.plugins,
            &mut r.plugin_status,
            &mut r.failing_plugins,
            &mut r.zero_yield_plugins,
            &mut r.degraded_plugins,
        );
        fill(
            &self.channels,
            &mut r.channel_status,
            &mut r.failing_channels,
            &mut r.zero_yield_channels,
            &mut Vec::new(),
        );
        r.failing_plugin_count = *r.plugin_status.get("failing").unwrap_or(&0);
        r.zero_yield_plugin_count = *r.plugin_status.get("zero_yield").unwrap_or(&0);
        r.degraded_plugin_count = *r.plugin_status.get("degraded").unwrap_or(&0);
        r.failing_channel_count = *r.channel_status.get("failing").unwrap_or(&0);
        r.zero_yield_channel_count = *r.channel_status.get("zero_yield").unwrap_or(&0);
        let categories = [
            (
                "failing_plugins",
                r.failing_plugin_count,
                r.failing_plugins.len(),
            ),
            (
                "zero_yield_plugins",
                r.zero_yield_plugin_count,
                r.zero_yield_plugins.len(),
            ),
            (
                "degraded_plugins",
                r.degraded_plugin_count,
                r.degraded_plugins.len(),
            ),
            (
                "failing_channels",
                r.failing_channel_count,
                r.failing_channels.len(),
            ),
            (
                "zero_yield_channels",
                r.zero_yield_channel_count,
                r.zero_yield_channels.len(),
            ),
        ];
        r.truncated = categories
            .into_iter()
            .filter(|(_, total, shown)| total > shown)
            .map(|(name, total, shown)| format!("{name} has {} hidden entries", total - shown))
            .collect();
        r
    }
}
fn classify(s: &[u8]) -> &'static str {
    if s.len() < MIN_ROUNDS {
        return "insufficient_data";
    }
    let y = s.iter().filter(|&&v| v == 0).count();
    let f = s.iter().filter(|&&v| v == 2).count();
    if y == 0 {
        if f > 0 { "failing" } else { "zero_yield" }
    } else if f * 2 > s.len() {
        "degraded"
    } else {
        "ok"
    }
}
#[derive(Serialize, Default)]
pub struct Report {
    pub plugin_total: usize,
    pub channel_total: usize,
    pub plugin_status: BTreeMap<String, usize>,
    pub channel_status: BTreeMap<String, usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failing_plugins: Vec<Item>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub zero_yield_plugins: Vec<Item>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub degraded_plugins: Vec<Item>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failing_channels: Vec<Item>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub zero_yield_channels: Vec<Item>,
    pub failing_plugin_count: usize,
    pub zero_yield_plugin_count: usize,
    pub degraded_plugin_count: usize,
    pub failing_channel_count: usize,
    pub zero_yield_channel_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub truncated: Vec<String>,
    pub note: String,
}
#[derive(Serialize)]
pub struct Item {
    name: String,
    status: &'static str,
    rounds: usize,
    yielded: usize,
    failed: usize,
    zero_yield: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_yield: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
}
fn fill(
    m: &BTreeMap<String, Entry>,
    st: &mut BTreeMap<String, usize>,
    f: &mut Vec<Item>,
    z: &mut Vec<Item>,
    d: &mut Vec<Item>,
) {
    for (n, e) in m {
        let status = classify(&e.samples);
        *st.entry(status.into()).or_default() += 1;
        let i = Item {
            name: n.clone(),
            status,
            rounds: e.samples.len(),
            yielded: e.samples.iter().filter(|&&v| v == 0).count(),
            failed: e.samples.iter().filter(|&&v| v == 2).count(),
            zero_yield: e.samples.iter().filter(|&&v| v == 1).count(),
            last_yield: e.last_yield.clone(),
            last_error: e.last_error.clone(),
        };
        match status {
            "failing" => f.push(i),
            "zero_yield" => z.push(i),
            "degraded" => d.push(i),
            _ => (),
        }
    }
    for l in [f, z, d] {
        l.sort_by(|a, b| b.failed.cmp(&a.failed).then_with(|| a.name.cmp(&b.name)));
        l.truncate(TOP);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rolling_classification_and_error_truncation() {
        let mut r = Registry::default();
        for _ in 0..5 {
            r.record("bad", false, 0, Some(&"x".repeat(200)));
        }
        let report = r.snapshot();
        assert_eq!(report.plugin_status["failing"], 1);
        assert_eq!(
            report.failing_plugins[0]
                .last_error
                .as_ref()
                .map(|error| error.chars().count()),
            Some(120)
        );
        for _ in 0..20 {
            r.record("bad", false, 1, None);
        }
        assert_eq!(r.snapshot().plugin_status["ok"], 1);
    }
    #[test]
    fn insufficient_and_zero_yield_are_distinct() {
        let mut r = Registry::default();
        r.record("cold", false, 0, None);
        for _ in 0..5 {
            r.record("empty", false, 0, None);
        }
        let report = r.snapshot();
        assert_eq!(report.plugin_status["insufficient_data"], 1);
        assert_eq!(report.plugin_status["zero_yield"], 1);
    }
}
