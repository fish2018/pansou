use crate::{Progress, Service, Source, combinations::Combination};
use pansou_core::{
    PluginPolicy, SearchRequest, SearchResponse, SourceStatus, ValidityMode, snapshot_view,
};
use std::{collections::BTreeMap, sync::Arc};

pub struct SearchView {
    pub(super) req: SearchRequest,
    pub(super) plugins: Vec<Source>,
    pub(super) tg: Option<Progress>,
    pub(super) plugin_progress: Vec<Progress>,
    pub(super) combination: Option<Arc<Combination>>,
    pub(super) supplements: Vec<(String, Progress)>,
}

// Keep the public "plugin" progress group while borrowing each plugin's own
// snapshot. A refresh of any member advances the group's generation.
fn plugin_status(parts: &[Progress]) -> Option<SourceStatus> {
    let mut status = parts.first()?.status();
    if parts.len() == 1 {
        return Some(status);
    }
    for part in &parts[1..] {
        status.generation = status.generation.max(part.snapshot.generation);
        status.revision += part.snapshot.revision;
        status.pending += part.pending;
    }
    let has = |state| parts.iter().any(|part| part.state == state);
    status.state = if has("running") {
        "running"
    } else if parts.iter().all(|p| p.state == "cached") {
        "cached"
    } else if parts
        .iter()
        .all(|p| matches!(p.state, "succeeded" | "cached"))
    {
        "succeeded"
    } else if parts.iter().any(|p| !p.snapshot.records.is_empty()) {
        "partial"
    } else if has("budget_exhausted") {
        "budget_exhausted"
    } else if has("timed_out") {
        "timed_out"
    } else if parts.iter().all(|p| p.state == "overloaded") {
        "overloaded"
    } else {
        "failed"
    };
    Some(status)
}

impl SearchView {
    pub fn render(self) -> SearchResponse {
        let Self {
            req,
            plugins,
            tg,
            plugin_progress,
            combination,
            supplements,
        } = self;
        let policies = plugins
            .iter()
            .enumerate()
            .map(|(order, source)| {
                (
                    source.name(),
                    PluginPolicy {
                        priority: source.priority(),
                        skip_service_filter: source.skip_service_filter(),
                        order,
                    },
                )
            })
            .collect();
        let mut sources = BTreeMap::new();
        if let Some(progress) = &tg {
            sources.insert("tg".to_owned(), progress.status());
        }
        if let Some(status) = plugin_status(&plugin_progress) {
            sources.insert("plugin".to_owned(), status);
        }
        for (name, progress) in &supplements {
            sources.insert(name.clone(), progress.status());
        }
        let telegram = tg
            .as_ref()
            .map(|p| p.snapshot.records.as_slice())
            .unwrap_or_default();
        let accounts = supplements.iter().flat_map(|(_, p)| &p.snapshot.records);
        if let Some(group) = combination {
            let parts: Vec<_> = plugin_progress
                .iter()
                .map(|p| p.snapshot.records.as_slice())
                .collect();
            return group
                .index
                .render(&req, &parts, telegram, accounts, sources, &policies);
        }
        let records = telegram
            .iter()
            .chain(plugin_progress.iter().flat_map(|p| &p.snapshot.records))
            .chain(accounts);
        snapshot_view(&req, records, sources, &policies)
    }
}

impl Service {
    pub async fn render_search(&self, view: SearchView) -> SearchResponse {
        self.render_search_for(view, None).await
    }
    pub async fn render_search_for(&self, view: SearchView, user: Option<&str>) -> SearchResponse {
        let mode = view.req.validity;
        let count_records = matches!(view.req.res.as_str(), "results" | "all");
        let mut response = view.render();
        let mut lookup = self.check.status_lookup("");
        let mut remaining = 1 << 20;
        let mut observe = |kind: &str, source: &str, url: &str, password: &str| {
            if kind != "magnet" || url.len() + 128 > remaining {
                return None;
            }
            let service = self.check.magnets.as_ref()?;
            remaining -= url.len() + 128;
            Some(service.search(user, source, url, password))
        };
        for links in response.merged_by_type.values_mut() {
            for link in links {
                link.activity =
                    observe(&link.kind, &link.source, &link.url, &link.password).map(Box::new);
                link.validity = Some(if let Some(a) = &link.activity {
                    crate::magnet::validity(a)
                } else {
                    lookup.get(&link.kind, &link.url, &link.password).await
                });
            }
        }
        response.result_validity.reserve(response.results.len());
        for row in &response.results {
            let mut states = Vec::with_capacity(row.links.len());
            let source = row.source();
            for link in &row.links {
                let state = if let Some(a) = observe(&link.kind, &source, &link.url, &link.password)
                {
                    crate::magnet::validity(&a)
                } else {
                    lookup.get(&link.kind, &link.url, &link.password).await
                };
                states.push(state);
            }
            response.result_validity.push(states);
        }
        if matches!(mode, ValidityMode::All) {
            return response;
        }
        response.merged_by_type.retain(|_, links| {
            links.retain(|link| link.validity.is_some_and(|state| mode.keeps(state.status)));
            !links.is_empty()
        });
        // ResultLinks serializes each link with the status at the same index.
        for (row, states) in response
            .results
            .iter_mut()
            .zip(&mut response.result_validity)
        {
            let mut by_link = states.iter();
            row.links
                .retain(|_| by_link.next().is_some_and(|state| mode.keeps(state.status)));
            states.retain(|state| mode.keeps(state.status));
        }
        response.results.retain(|row| !row.links.is_empty());
        response.result_validity.retain(|states| !states.is_empty());
        response.total = if count_records {
            response.results.len()
        } else {
            response.merged_by_type.values().map(Vec::len).sum()
        };
        response
    }
}
