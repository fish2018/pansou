use pansou_core::{MediaEvidence, MediaTagBudget, Record, restricted_media_scope};

// Only metadata fields with an explicit specification label are shared with a link.
fn specifications(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\n', '|']).take(32).filter_map(|line| {
        let (label, value) = line.split_once([':', '：'])?;
        matches!(
            label.trim(),
            "画质"
                | "畫質"
                | "质量"
                | "畫面"
                | "分辨率"
                | "音轨"
                | "音軌"
                | "字幕"
                | "版本"
                | "规格"
                | "規格"
                | "状态"
        )
        .then_some(value.trim())
    })
}

pub(crate) fn shared(
    budget: &mut MediaTagBudget,
    title: &str,
    content: &str,
    topics: &[String],
) -> Option<MediaEvidence> {
    if content.len() > 8 << 10 || restricted_media_scope(content) {
        return None;
    }
    let mut extras = MediaEvidence::default();
    for field in specifications(content).chain(
        topics
            .iter()
            .take(16)
            .flat_map(|topic| topic.split([',', '，', '、']))
            .take(16),
    ) {
        if let Some(evidence) = budget.read(field, 64) {
            extras = extras.combine(evidence);
        }
    }
    budget
        .read(title, 512)
        .map(|evidence| evidence.with_fallback(extras))
}

pub(crate) fn record(row: &mut Record, budget: &mut MediaTagBudget) {
    if row.links.iter().all(|link| link.media_tags.is_processed()) {
        return;
    }
    // TG applies positional evidence while parsing. Do not re-read its flattened body.
    if !row.channel.is_empty() {
        return;
    }
    let title = &row.title;
    let unscoped = row.content.len() <= 8 << 10 && !restricted_media_scope(&row.content);
    // Single-item feeds bind their title to the resource. Other posts need a
    // link name or source-specific grouping when there is more than one link.
    let single = row.links.len() == 1;
    let fallback = if single && unscoped {
        shared(budget, title, &row.content, &row.tags)
    } else {
        None
    };
    for link in &mut row.links {
        if link.media_tags.is_processed() {
            continue;
        }
        let name = link.work_title.trim();
        let local = if !name.is_empty() && name != row.title && name != title && unscoped {
            budget.read(name, 512)
        } else {
            None
        };
        let evidence = match (local, fallback) {
            (Some(a), Some(b)) => a.with_fallback(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) if budget.available() => MediaEvidence::default(),
            (None, None) => continue,
        };
        link.media_tags = evidence.tags();
    }
}

// Keep all occurrences until a source's existing URL/password deduplication
// finishes. Unknown evidence from any occurrence invalidates that target.
#[derive(Default)]
pub(crate) struct LinkEvidence {
    targets: std::collections::HashMap<(String, String), Option<MediaEvidence>>,
}

impl LinkEvidence {
    pub(crate) fn observe(&mut self, url: &str, password: &str, evidence: Option<MediaEvidence>) {
        self.targets
            .entry((url.to_owned(), password.to_owned()))
            .and_modify(|old| *old = old.zip(evidence).map(|(a, b)| a.combine(b)))
            .or_insert(evidence);
    }

    pub(crate) fn apply(self, links: &mut [pansou_core::Link], fallback: Option<MediaEvidence>) {
        self.apply_using(links, fallback, true);
    }

    pub(crate) fn apply_by_url(
        self,
        links: &mut [pansou_core::Link],
        fallback: Option<MediaEvidence>,
    ) {
        self.apply_using(links, fallback, false);
    }

    fn apply_using(
        self,
        links: &mut [pansou_core::Link],
        fallback: Option<MediaEvidence>,
        use_password: bool,
    ) {
        for link in links {
            let password = if use_password {
                link.password.clone()
            } else {
                String::new()
            };
            let local = self.targets.get(&(link.url.clone(), password));
            let evidence = match local {
                Some(Some(local)) => fallback.map_or(*local, |shared| local.with_fallback(shared)),
                Some(None) => MediaEvidence::default(),
                None => fallback.unwrap_or_default(),
            };
            link.media_tags = evidence.tags();
        }
    }
}
