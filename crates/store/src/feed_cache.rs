//! The cached page feed written by `refresh` and served by `serve`.
//!
//! `latest.json` holds the decoded [`FeedItem`] array and `latest.html` the
//! rendered dashboard page. A cache written by the Python build holds the raw
//! Graph items instead (`created_time`, `from.name`, `full_picture`), so
//! [`read`] accepts both shapes and either build can run against the same tree.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use social_bot_domain::config::{FEED_HTML_NAME, FEED_JSON_NAME};
use social_bot_domain::feed::{FeedItem, parse_fb_datetime};

use crate::{StoreError, write_atomic};

/// Write `latest.json` and `latest.html` into the feed directory.
///
/// Returns the path of the rendered HTML page.
///
/// # Errors
/// Returns [`StoreError`] when the cache cannot be encoded or written.
pub fn write(dir: &Path, items: &[FeedItem], html: &str) -> Result<PathBuf, StoreError> {
    let json_path = dir.join(FEED_JSON_NAME);
    let payload = serde_json::to_string_pretty(items).map_err(|exc| StoreError::Encode {
        what: "feed cache",
        message: exc.to_string(),
    })?;
    write_atomic(&json_path, payload.as_bytes())?;
    let html_path = dir.join(FEED_HTML_NAME);
    write_atomic(&html_path, html.as_bytes())?;
    Ok(html_path)
}

/// Read the cached feed items, or `None` when nothing is cached.
///
/// An entry that is not a JSON object is skipped rather than failing the whole
/// cache.
///
/// # Errors
/// Returns [`StoreError`] when a cache file exists but cannot be decoded.
pub fn read(dir: &Path) -> Result<Option<Vec<FeedItem>>, StoreError> {
    let path = dir.join(FEED_JSON_NAME);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(StoreError::io(&path, source)),
    };
    let values: Vec<serde_json::Value> =
        serde_json::from_slice(&bytes).map_err(|exc| StoreError::Decode {
            path: path.clone(),
            message: exc.to_string(),
        })?;
    Ok(Some(values.iter().filter_map(item_from_value).collect()))
}

/// Read the cached feed HTML, or `None` when nothing is cached.
#[must_use]
pub fn read_html(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(FEED_HTML_NAME)).ok()
}

/// One cached entry as a [`FeedItem`], accepting the raw Graph field names too.
fn item_from_value(value: &serde_json::Value) -> Option<FeedItem> {
    let object = value.as_object()?;
    let mut item = FeedItem::deserialize(value).unwrap_or_default();
    if item.created.is_none() {
        item.created = object
            .get("created_time")
            .and_then(serde_json::Value::as_str)
            .and_then(|text| parse_fb_datetime(Some(text)));
    }
    if item.from_name.is_empty() {
        item.from_name = object
            .get("from")
            .and_then(|source| source.get("name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
    }
    if item.image.is_empty() {
        item.image = object
            .get("full_picture")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
    }
    Some(item)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const RAW: &str = r#"[
        {"id": "123_1", "message": "hi", "status_type": "mobile_status_update"}
    ]"#;

    #[test]
    fn writes_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let items = vec![FeedItem {
            id: "123_1".into(),
            message: "hi".into(),
            status_type: "mobile_status_update".into(),
            ..FeedItem::default()
        }];
        let html = write(dir.path(), &items, "<p>hi</p>").expect("write cache");
        assert!(html.ends_with("latest.html"));
        assert!(dir.path().join("latest.html").exists());
        let cached: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("latest.json")).expect("read"),
        )
        .expect("json");
        assert_eq!(cached[0]["id"], "123_1");
        assert!(read_html(dir.path()).expect("html").contains("hi"));
    }

    #[test]
    fn load_cached_items_none_when_absent() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(read(dir.path()).expect("no cache").is_none());
    }

    #[test]
    fn load_cached_items_parses_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("latest.json"), RAW).expect("write");
        let items = read(dir.path()).expect("read").expect("cached");
        assert_eq!(items[0].message, "hi");
        assert_eq!(items[0].id, "123_1");
        assert_eq!(items[0].status_type, "mobile_status_update");
    }

    #[test]
    fn load_cached_items_reads_the_raw_graph_shape() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw = r#"[{
            "id": "123_1",
            "created_time": "2026-12-03T13:17:00+0000",
            "message": "hi",
            "permalink_url": "https://www.facebook.com/123_1",
            "from": {"name": "Atento"},
            "full_picture": "https://cdn.example/a.png"
        }]"#;
        std::fs::write(dir.path().join("latest.json"), raw).expect("write");
        let items = read(dir.path()).expect("read").expect("cached");
        let item = &items[0];
        assert_eq!(item.from_name, "Atento");
        assert_eq!(item.image, "https://cdn.example/a.png");
        assert_eq!(item.permalink_url, "https://www.facebook.com/123_1");
        let created = item.created.expect("created time");
        assert_eq!(
            created.format("%Y-%m-%d %H:%M").to_string(),
            "2026-12-03 13:17"
        );
    }

    #[test]
    fn a_written_cache_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let original = FeedItem {
            id: "123_1".into(),
            created: parse_fb_datetime(Some("2026-12-03T13:17:00+0000")),
            message: "hi".into(),
            story: "Atento added a photo".into(),
            status_type: "added_photos".into(),
            permalink_url: "https://www.facebook.com/123_1".into(),
            from_name: "Atento".into(),
            image: "https://cdn.example/a.png".into(),
        };
        write(dir.path(), std::slice::from_ref(&original), "<p>hi</p>").expect("write");
        let loaded = read(dir.path()).expect("read").expect("cached");
        assert_eq!(loaded, vec![original]);
    }

    #[test]
    fn a_malformed_cache_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("latest.json"), "{not json").expect("write");
        assert!(read(dir.path()).is_err());
    }

    #[test]
    fn no_html_is_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(read_html(dir.path()).is_none());
    }
}
