use crate::common::{
    PluginError, bounded_list,
    html::{add_unique, clean, local_date},
};
use dom_query::Document;
use pansou_core::{Record, parse_link};
use serde::Deserialize;
use std::collections::HashSet;

#[derive(Deserialize)]
struct Category {
    name: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Share {
    url: String,
    code: Option<String>,
    target_name: Option<String>,
    source_title: Option<String>,
    status: i32,
    is_delete: i32,
}

#[derive(Deserialize)]
struct Item {
    id: u64,
    title: String,
    description: Option<String>,
    url: Option<String>,
    code: Option<String>,
    times: Option<String>,
    category: Option<Category>,
    #[serde(default, deserialize_with = "bounded_list")]
    tag_names: Vec<String>,
    #[serde(default, deserialize_with = "bounded_list")]
    links: Vec<Share>,
}

impl Item {
    fn row(mut self) -> Option<Record> {
        let title = clean(&self.title);
        if self.id == 0 || title.is_empty() {
            return None;
        }
        if self.links.is_empty()
            && let Some(url) = self.url
        {
            self.links.push(Share {
                url,
                code: self.code,
                ..Default::default()
            });
        }
        let mut links = Vec::new();
        let mut seen = HashSet::new();
        for source in self.links {
            if source.is_delete != 0 || source.status < 0 {
                continue;
            }
            let Some(mut link) = parse_link(&source.url, "") else {
                continue;
            };
            if !matches!(
                link.kind.as_str(),
                "quark" | "uc" | "baidu" | "aliyun" | "xunlei" | "guangya"
            ) {
                continue;
            }
            if let Some(code) = source.code.filter(|s| !s.trim().is_empty()) {
                link.password = code.trim().into();
            }
            if !seen.insert((link.url.clone(), link.password.clone())) {
                continue;
            }
            link.work_title = [source.target_name, source.source_title]
                .into_iter()
                .flatten()
                .map(|v| clean(&v))
                .find(|v| !v.is_empty())
                .unwrap_or_else(|| title.clone());
            links.push(link);
        }
        if links.is_empty() {
            return None;
        }
        if let Some(category) = self.category {
            add_unique(&mut self.tag_names, clean(&category.name));
        }
        let id = format!("zlxapp-{}", self.id);
        let content = clean(self.description.as_deref().unwrap_or_default());
        Some(Record {
            unique_id: id.clone(),
            message_id: id,
            links,
            content: if content.is_empty() {
                title.clone()
            } else {
                content
            },
            title,
            tags: self.tag_names,
            datetime: self
                .times
                .as_deref()
                .and_then(local_date)
                .unwrap_or_default(),
            ..Default::default()
        })
    }
}

pub(super) fn listing(doc: &Document) -> Result<Vec<Record>, PluginError> {
    for script in doc.select("script").iter() {
        let text = script.text();
        let Some((_, rest)) = text.split_once("const listItemsData") else {
            continue;
        };
        let data = rest
            .trim_start()
            .strip_prefix('=')
            .ok_or(PluginError::Invalid)?
            .trim_start();
        if !data.starts_with('[') {
            return Err(PluginError::Invalid);
        }
        // Read just the published JSON array. Other JavaScript on the page is ignored.
        let items: Vec<Item> = bounded_list(&mut serde_json::Deserializer::from_str(data))?;
        let mut seen = HashSet::new();
        return Ok(items
            .into_iter()
            .filter_map(Item::row)
            .filter(|row| seen.insert(row.unique_id.clone()))
            .take(50)
            .collect());
    }
    Err(PluginError::Invalid)
}

#[cfg(test)]
#[test]
fn list_items_keep_only_active_shares_and_use_fallback_when_no_links() -> Result<(), PluginError> {
    let doc = Document::from(
        r#"<script>const listItemsData = [
    {"id":1,"title":"demo [1]","tag_names":["动漫"],"category":{"name":"全网搜"},"links":[
    {"url":"https://pan.baidu.com/s/first?pwd=1111","target_name":"test","code":"2222"},
    {"url":"https://pan.baidu.com/s/hidden","is_delete":1},
    {"url":"https://pan.quark.cn/s/inactive","status":-1}]},
    {"id":2,"title":"demo 2","url":"https://pan.quark.cn/s/second"},
    {"id":3,"title":"other","url":"https://other.invalid/s/x"}];const unrelated = [1];</script>"#,
    );
    let rows = listing(&doc)?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].links.len(), 1);
    assert_eq!(rows[0].links[0].password, "2222");
    assert_eq!(rows[0].links[0].work_title, "test");
    assert_eq!(rows[0].tags, ["动漫", "全网搜"]);
    assert_eq!(rows[1].unique_id, "zlxapp-2");
    assert!(listing(&Document::from("<script>const listItemsData=[];</script>"))?.is_empty());
    assert!(listing(&Document::from("<script>const listItemsData=[</script>")).is_err());
    assert!(listing(&Document::from("<h1>verification</h1>")).is_err());
    Ok(())
}
