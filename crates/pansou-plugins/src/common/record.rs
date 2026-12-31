use pansou_core::Record;
use serde::{Deserialize, de};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) fn sha256_hex(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
}

pub(crate) const ZERO_TIME: &str = "0001-01-01T00:00:00Z";

pub(crate) fn datetime_or_now(value: Option<OffsetDateTime>) -> String {
    value
        .filter(|date| date.year() > 1)
        .unwrap_or_else(OffsetDateTime::now_utc)
        .format(&Rfc3339)
        .unwrap_or_default()
}

// Bound decoded objects even when the upstream sends mostly empty objects.
pub(crate) fn bounded_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: de::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct List<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for List<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an array of up to 512 items")
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut rows = Vec::new();
            while let Some(row) = seq.next_element()? {
                if rows.len() >= 512 {
                    return Err(de::Error::invalid_length(rows.len() + 1, &self));
                }
                rows.push(row);
            }
            Ok(rows)
        }
    }
    deserializer.deserialize_any(List(std::marker::PhantomData))
}

pub(crate) fn utc_datetime(raw: &str) -> String {
    let raw = raw.trim();
    if raw.as_bytes().get(10) != Some(&b' ') {
        return ZERO_TIME.into();
    }
    let date = format!("{}Z", raw.replace(' ', "T"));
    OffsetDateTime::parse(&date, &Rfc3339)
        .ok()
        .and_then(|v| v.format(&Rfc3339).ok())
        .unwrap_or_else(|| ZERO_TIME.into())
}

pub(crate) fn matches_keywords(row: &Record, lower_keyword: &str) -> bool {
    let title = row.title.to_lowercase();
    let mut content = None;
    lower_keyword.split_whitespace().all(|word| {
        title.contains(word)
            || content
                .get_or_insert_with(|| row.content.to_lowercase())
                .contains(word)
    })
}

pub(crate) fn query_password(url: &url::Url, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            let (_, value) = url.query_pairs().find(|(name, _)| name == *key)?;
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        })
        .unwrap_or_default()
}
