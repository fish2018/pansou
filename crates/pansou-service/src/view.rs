use crate::{Progress, Service, Source};
use pansou_cache::Snapshot;
use pansou_core::{PluginPolicy, SearchRequest, SearchResponse, snapshot_view};
use std::{
    collections::BTreeMap,
    hash::{Hash, Hasher},
    sync::{Arc, Weak},
};

pub struct SearchView {
    pub(super) req: SearchRequest,
    pub(super) plugins: Vec<Source>,
    pub(super) tg: Option<Progress>,
    pub(super) plugin_progress: Option<Progress>,
    pub(super) supplements: Vec<(String, Progress)>,
}

// A weak reference keeps the allocation identity unique, without retaining
// records after L1 eviction. Reloads and refreshes publish new snapshots.
struct SnapshotId(Weak<Snapshot>);
impl PartialEq for SnapshotId {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl Eq for SnapshotId {}
impl Hash for SnapshotId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.as_ptr().hash(state);
    }
}

#[derive(PartialEq, Eq, Hash)]
pub struct ViewKey {
    keyword: String,
    tags: bool,
    tg: Option<SnapshotId>,
    plugin: Option<SnapshotId>,
}

impl ViewKey {
    pub fn wants_tags(&self) -> bool {
        self.tags
    }
}

impl SearchView {
    // Cache the two unfiltered merged representations separately.
    // This lookup follows subscription, so expiry and backfill still run.
    pub fn cache_key(&self) -> Option<ViewKey> {
        let req = &self.req;
        if req.validity.is_some()
            || req.refresh
            || !self.supplements.is_empty()
            || req.kw.len() > 256
            || !req.cloud_types.is_empty()
            || !req.filter.include.is_empty()
            || !req.filter.exclude.is_empty()
            || !matches!(req.res.as_str(), "" | "merge" | "merged_by_type")
            || (self.tg.is_none() && self.plugin_progress.is_none())
            || self
                .tg
                .iter()
                .chain(&self.plugin_progress)
                .any(|p| p.state != "cached")
        {
            return None;
        }
        let identity = |p: &Progress| SnapshotId(Arc::downgrade(&p.snapshot));
        Some(ViewKey {
            keyword: req.kw.clone(),
            tags: req.tags,
            tg: self.tg.as_ref().map(identity),
            plugin: self.plugin_progress.as_ref().map(identity),
        })
    }

    pub fn render(self) -> SearchResponse {
        let Self {
            req,
            plugins,
            tg,
            plugin_progress,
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
        for (kind, progress) in [("tg", &tg), ("plugin", &plugin_progress)] {
            if let Some(progress) = progress {
                sources.insert(kind.to_owned(), progress.status());
            }
        }
        for (name, progress) in &supplements {
            sources.insert(name.clone(), progress.status());
        }
        let records = tg
            .iter()
            .chain(&plugin_progress)
            .chain(supplements.iter().map(|(_, progress)| progress))
            .flat_map(|p| &p.snapshot.records);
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
        let Some(mode) = mode else { return response };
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
            for link in &mut *links {
                link.activity =
                    observe(&link.kind, &link.source, &link.url, &link.password).map(Box::new);
                link.validity = Some(if let Some(a) = &link.activity {
                    crate::magnet::validity(a)
                } else {
                    lookup.get(&link.kind, &link.url, &link.password).await
                });
            }
            links.retain(|link| link.validity.is_some_and(|state| mode.keeps(state.status)));
        }
        response.merged_by_type.retain(|_, links| !links.is_empty());
        let mut kept_rows = Vec::with_capacity(response.results.len());
        for mut row in std::mem::take(&mut response.results) {
            let mut states = Vec::with_capacity(row.links.len());
            let mut kept_links = Vec::with_capacity(row.links.len());
            let source = row.source();
            for link in row.links {
                let state = if let Some(a) = observe(&link.kind, &source, &link.url, &link.password)
                {
                    crate::magnet::validity(&a)
                } else {
                    lookup.get(&link.kind, &link.url, &link.password).await
                };
                if mode.keeps(state.status) {
                    states.push(state);
                    kept_links.push(link);
                }
            }
            if !kept_links.is_empty() {
                row.links = kept_links;
                kept_rows.push(row);
                response.result_validity.push(states);
            }
        }
        response.results = kept_rows;
        response.total = if count_records {
            response.results.len()
        } else {
            response.merged_by_type.values().map(Vec::len).sum()
        };
        response
    }
}
