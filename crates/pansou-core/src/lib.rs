mod budget;
pub use budget::Budget;
mod config;
mod links;
mod media_tags;
mod view;
pub use config::*;
pub use links::*;
pub use media_tags::{
    MEDIA_TAGS_REVISION, MEDIA_TAGS_VERSION, MediaEvidence, MediaTagBudget, MediaTags,
    restricted_media_scope,
};
pub use view::{PluginPolicy, snapshot_view, view, view_with_policies};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap};

pub type Ext = Map<String, Value>;

/// Use the same optional search term for the source key and the upstream query.
pub fn title_en(ext: &Ext) -> Option<&str> {
    ext.get("title_en")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
}

pub fn null_default<'de, D: serde::Deserializer<'de>, T: Deserialize<'de> + Default>(
    deserializer: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn request_concurrency<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<usize, D::Error> {
    let value: i64 = null_default(deserializer)?;
    Ok(usize::try_from(value).unwrap_or_default())
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidityMode {
    #[default]
    All,
    ValidOrUnknown,
    Valid,
}

impl ValidityMode {
    pub fn keeps(self, status: LinkStatus) -> bool {
        match self {
            Self::All => true,
            Self::ValidOrUnknown => status != LinkStatus::Invalid,
            Self::Valid => status == LinkStatus::Valid,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkStatus {
    Valid,
    Invalid,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct LinkValidity {
    pub status: LinkStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u128>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct SearchRequest {
    pub kw: String,
    #[serde(deserialize_with = "null_default")]
    pub channels: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    pub plugins: Vec<String>,
    #[serde(deserialize_with = "request_concurrency")]
    pub conc: usize,
    #[serde(deserialize_with = "null_default")]
    pub refresh: bool,
    #[serde(deserialize_with = "null_default")]
    pub src: String,
    #[serde(deserialize_with = "null_default")]
    pub res: String,
    pub validity: ValidityMode,
    pub tags: bool,
    #[serde(deserialize_with = "null_default")]
    pub ext: Ext,
    #[serde(deserialize_with = "null_default")]
    pub filter: Filter,
    #[serde(deserialize_with = "null_default")]
    pub cloud_types: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Filter {
    #[serde(deserialize_with = "null_default")]
    pub include: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    pub exclude: Vec<String>,
}

struct NormalizedFilter {
    include: Vec<String>,
    exclude: Vec<String>,
}

impl NormalizedFilter {
    fn new(filter: &Filter) -> Self {
        Self {
            include: filter
                .include
                .iter()
                .map(|word| word.to_lowercase())
                .collect(),
            exclude: filter
                .exclude
                .iter()
                .map(|word| word.to_lowercase())
                .collect(),
        }
    }

    fn matches(&self, text: &str) -> bool {
        if self.include.is_empty() && self.exclude.is_empty() {
            return true;
        }
        let text = text.to_lowercase();
        let contains = |word: &String| text.contains(word);
        !self.exclude.iter().any(contains)
            && (self.include.is_empty() || self.include.iter().any(contains))
    }
}

// JSON encoding preserves field boundaries and scalar types. serde_json maps sort keys by default.
pub fn cache_key(
    source: &str,
    kw: &str,
    names: &[String],
    ext: &Ext,
) -> Result<String, serde_json::Error> {
    cache_key_with_rules(
        source,
        kw,
        names.iter().map(|name| (name.as_str(), "1")),
        ext,
    )
}

pub fn cache_key_with_rules<'a>(
    source: &str,
    kw: &str,
    sources: impl Iterator<Item = (&'a str, &'a str)>,
    ext: &Ext,
) -> Result<String, serde_json::Error> {
    cache_key_with_scopes(
        source,
        kw,
        sources.map(|(name, version)| (name, version, None)),
        ext,
    )
}

pub fn cache_key_with_scopes<'a>(
    source: &str,
    kw: &str,
    sources: impl Iterator<Item = (&'a str, &'a str, Option<&'a [u8; 16]>)>,
    ext: &Ext,
) -> Result<String, serde_json::Error> {
    // Keep the existing two-field source tuple for public cache entries.
    #[derive(Serialize, Eq, Ord, PartialEq, PartialOrd)]
    #[serde(untagged)]
    enum Source<'a> {
        Public(&'a str, &'a str),
        Scoped(&'a str, &'a str, &'a [u8; 16]),
    }
    let mut names: Vec<_> = sources
        .map(|(name, version, scope)| match scope {
            Some(scope) => Source::Scoped(name, version, scope),
            None => Source::Public(name, version),
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    // Only query inputs used by this batch split flights and snapshots. Keep
    // the v2 representation ({} for default plugin searches, null for TG).
    let shaping = (source == "plugin").then(|| {
        let mut query = BTreeMap::new();
        if let Some(title) = title_en(ext)
            && names.iter().any(|source| {
                let (Source::Public(name, _) | Source::Scoped(name, _, _)) = source;
                matches!(*name, "ikantv" | "nyaa" | "thepiratebay")
            })
        {
            query.insert("title_en", title);
        }
        query
    });
    let inputs = (
        "v2",
        if names
            .iter()
            .any(|source| matches!(source, Source::Scoped(..)))
        {
            "scoped"
        } else {
            "public"
        },
        if source == "tg" {
            "telegram-3"
        } else {
            "plugin-2"
        },
        source,
        kw.trim().to_lowercase(),
        names,
        shaping,
    );
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&inputs)?)))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Link {
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    pub password: String,
    #[serde(default)]
    pub datetime: String,
    #[serde(default)]
    pub work_title: String,
    #[serde(skip)]
    pub media_tags: MediaTags,
}

impl Link {
    // Keep payload admission independent of optional media metadata.
    pub const PAYLOAD_SIZE: usize = size_of::<Self>() - size_of::<MediaTags>();
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq)]
pub struct Record {
    pub message_id: String,
    pub unique_id: String,
    pub channel: String,
    #[serde(default)]
    pub datetime: String,
    pub title: String,
    pub content: String,
    pub links: Vec<Link>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub images: Vec<String>,
}

impl Record {
    pub fn fill_plugin_datetime(&mut self, searched_at: &str) {
        if self.channel.is_empty() && omit_datetime(&self.datetime) {
            searched_at.clone_into(&mut self.datetime);
        }
    }

    pub fn estimated_bytes(&self) -> usize {
        self.payload_bytes() + self.links.len() * size_of::<MediaTags>()
    }

    pub fn payload_bytes(&self) -> usize {
        let strings = |items: &[String]| {
            items
                .iter()
                .map(|s| s.len() + size_of::<String>())
                .sum::<usize>()
        };
        let links = self
            .links
            .iter()
            .map(|link| {
                Link::PAYLOAD_SIZE
                    + link.kind.len()
                    + link.url.len()
                    + link.password.len()
                    + link.datetime.len()
                    + link.work_title.len()
            })
            .sum::<usize>();
        size_of::<Self>()
            + self.message_id.len()
            + self.unique_id.len()
            + self.channel.len()
            + self.datetime.len()
            + self.title.len()
            + self.content.len()
            + links
            + strings(&self.tags)
            + strings(&self.images)
    }

    fn score(&self) -> usize {
        10 * usize::from(!self.unique_id.is_empty())
            + 5 * usize::from(!self.links.is_empty())
            + self.links.len()
            + 3 * usize::from(!self.content.is_empty())
            + self.title.len() / 10
            + 2 * usize::from(!self.channel.is_empty())
            + self.tags.len()
    }
    pub fn source(&self) -> String {
        if !self.channel.is_empty() {
            return format!("tg:{}", self.channel);
        }
        self.unique_id
            .split_once('-')
            .map(|(name, _)| format!("plugin:{name}"))
            .unwrap_or_else(|| "unknown".into())
    }
}

#[derive(PartialEq, Eq, Hash)]
enum RecordKey<S> {
    Id(S),
    Title(S, S),
}

impl Record {
    fn key<'a, S: From<&'a str>>(&'a self) -> RecordKey<S> {
        if !self.unique_id.is_empty() {
            RecordKey::Id(self.unique_id.as_str().into())
        } else if !self.message_id.is_empty() {
            RecordKey::Id(self.message_id.as_str().into())
        } else {
            RecordKey::Title(self.title.as_str().into(), self.channel.as_str().into())
        }
    }
}

pub fn merge<T: Borrow<Record>>(records: &mut Vec<T>, incoming: impl IntoIterator<Item = T>) {
    merge_by_key(records, incoming, |row| row.borrow().key::<String>());
}

// Snapshots keep the original strings alive even when a richer row wins.
pub fn unique_records<'a>(incoming: impl Iterator<Item = &'a Record>) -> Vec<&'a Record> {
    let mut rows = Vec::with_capacity(incoming.size_hint().0);
    merge_by_key(&mut rows, incoming, |row| row.key::<&str>());
    rows
}

fn merge_by_key<T: Borrow<Record>, S: Eq + std::hash::Hash>(
    records: &mut Vec<T>,
    incoming: impl IntoIterator<Item = T>,
    key: impl Fn(&T) -> RecordKey<S>,
) {
    let mut positions: HashMap<_, _> = records
        .iter()
        .enumerate()
        .map(|(index, row)| (key(row), index))
        .collect();
    let incoming = incoming.into_iter();
    positions.reserve(incoming.size_hint().0);
    for row in incoming {
        let index = *positions.entry(key(&row)).or_insert(records.len());
        if index == records.len() {
            records.push(row);
        } else if row.borrow().score() > records[index].borrow().score() {
            records[index] = row;
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct MagnetTrackerReport {
    pub id: &'static str,
    pub operator: String,
    pub transport: &'static str,
    pub embedded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seeders: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leechers: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MagnetActivity {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grade: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seeders: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leechers: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_by: Option<String>,
    pub reports: usize,
    pub consulted: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tracker_reports: Vec<MagnetTrackerReport>,
    pub partial: bool,
    pub budget_limited: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<u128>,
}

// Go's zero time and dates parsed without a year can both occur in old snapshots.
fn omit_datetime(value: &str) -> bool {
    let value = value.trim();
    matches!(value, "" | "0") || value.starts_with("0001-") || value.starts_with("0000-")
}

#[derive(Serialize)]
pub struct MergedLink {
    #[serde(skip)]
    pub kind: String,
    pub url: String,
    pub password: String,
    pub note: String,
    #[serde(skip_serializing_if = "omit_datetime")]
    pub datetime: String,
    pub source: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validity: Option<LinkValidity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<Box<MagnetActivity>>,
    #[serde(rename = "tags", skip_serializing_if = "MediaTags::is_empty")]
    pub media_tags: MediaTags,
}

// HTTP-only views keep the positional postcard cache format unchanged.
struct ResultLinks<'a> {
    links: &'a [Link],
    validity: &'a [LinkValidity],
    include_empty_metadata: bool,
    include_media_tags: bool,
}

impl Serialize for ResultLinks<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct LinkView<'a> {
            #[serde(rename = "type")]
            kind: &'a str,
            url: &'a str,
            password: &'a str,
            #[serde(skip_serializing_if = "omit_datetime")]
            datetime: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            work_title: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            validity: Option<&'a LinkValidity>,
            #[serde(rename = "tags", skip_serializing_if = "MediaTags::is_empty")]
            media_tags: MediaTags,
        }
        serializer.collect_seq(self.links.iter().enumerate().map(|(index, link)| {
            LinkView {
                kind: &link.kind,
                url: &link.url,
                password: &link.password,
                datetime: &link.datetime,
                work_title: (self.include_empty_metadata || !link.work_title.is_empty())
                    .then_some(link.work_title.as_str()),
                validity: self.validity.get(index),
                media_tags: if self.include_media_tags {
                    link.media_tags
                } else {
                    MediaTags::default()
                },
            }
        }))
    }
}

struct ResultRows<'a> {
    response: &'a SearchResponse,
    include_empty_metadata: bool,
}

impl Serialize for ResultRows<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct ResultRow<'a> {
            message_id: &'a str,
            unique_id: &'a str,
            channel: &'a str,
            #[serde(skip_serializing_if = "omit_datetime")]
            datetime: &'a str,
            title: &'a str,
            content: &'a str,
            links: ResultLinks<'a>,
            #[serde(skip_serializing_if = "Option::is_none")]
            tags: Option<&'a [String]>,
            #[serde(skip_serializing_if = "Option::is_none")]
            images: Option<&'a [String]>,
        }
        let response = self.response;
        let include_empty_metadata = self.include_empty_metadata;
        let rows = response
            .results
            .iter()
            .enumerate()
            .map(|(index, row)| ResultRow {
                message_id: &row.message_id,
                unique_id: &row.unique_id,
                channel: &row.channel,
                datetime: &row.datetime,
                title: &row.title,
                content: &row.content,
                links: ResultLinks {
                    links: &row.links,
                    validity: response
                        .result_validity
                        .get(index)
                        .map_or(&[], Vec::as_slice),
                    include_empty_metadata,
                    include_media_tags: !include_empty_metadata && response.tags_version.is_some(),
                },
                tags: (include_empty_metadata || !row.tags.is_empty())
                    .then_some(row.tags.as_slice()),
                images: (include_empty_metadata || !row.images.is_empty())
                    .then_some(row.images.as_slice()),
            });
        serializer.collect_seq(rows)
    }
}

#[derive(Default)]
pub struct SearchResponse {
    pub total: usize,
    pub results: Vec<Record>,
    pub result_validity: Vec<Vec<LinkValidity>>,
    pub merged_by_type: BTreeMap<String, Vec<MergedLink>>,
    pub snapshot_revision: u64,
    pub sources: BTreeMap<String, SourceStatus>,
    pub pending_sources: usize,
    pub tags_version: Option<u8>,
}

impl SearchResponse {
    /// Account test searches include empty tags, images and work titles.
    pub fn management_results(&self) -> impl Serialize + '_ {
        ResultRows {
            response: self,
            include_empty_metadata: true,
        }
    }
}

impl Serialize for SearchResponse {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let has_rows = !self.results.is_empty();
        let has_merged = !self.merged_by_type.is_empty();
        let mut state = serializer.serialize_struct(
            "SearchResponse",
            4 + usize::from(has_rows)
                + usize::from(has_merged)
                + usize::from(self.tags_version.is_some()),
        )?;
        state.serialize_field("total", &self.total)?;
        if has_rows {
            let rows = ResultRows {
                response: self,
                include_empty_metadata: false,
            };
            state.serialize_field("results", &rows)?;
        }
        if has_merged {
            state.serialize_field("merged_by_type", &self.merged_by_type)?;
        }
        state.serialize_field("snapshot_revision", &self.snapshot_revision)?;
        state.serialize_field("sources", &self.sources)?;
        state.serialize_field("pending_sources", &self.pending_sources)?;
        if let Some(version) = self.tags_version {
            state.serialize_field("tags_version", &version)?;
        }
        state.end()
    }
}

#[derive(Serialize, Clone)]
pub struct SourceStatus {
    pub generation: u64,
    pub revision: u64,
    pub state: &'static str,
    pub pending: usize,
}

pub fn cut_title(title: &str) -> &str {
    title
        .split("简介")
        .next()
        .unwrap_or_default()
        .split("描述")
        .next()
        .unwrap_or_default()
        .trim()
}
