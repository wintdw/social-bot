//! The draft queue on disk, with a decoded-JSON cache keyed by mtime and size.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use social_bot_domain::drafts::Draft;

use crate::{StoreError, write_atomic};

/// A cached decode of one queue file.
#[derive(Debug, Clone)]
struct CacheEntry {
    modified_ns: u128,
    size: u64,
    raw: Vec<serde_json::Value>,
}

/// The decoded queue, keyed by path. Every request used to re-read and
/// re-parse the whole file; on a warm queue that is the dominant cost of
/// `/review` and `/status`. The cached value is the raw decoded JSON, never
/// `Draft` objects, so each caller still gets its own mutable copies.
static CACHE: Mutex<Vec<(PathBuf, CacheEntry)>> = Mutex::new(Vec::new());

/// Read the raw decoded JSON array, using the cache when the file is unchanged.
///
/// # Errors
/// Returns [`StoreError`] when the file exists but cannot be read or decoded.
pub fn read_raw(path: &Path) -> Result<Vec<serde_json::Value>, StoreError> {
    let key = match std::fs::metadata(path) {
        Ok(metadata) => Some(cache_key(&metadata)),
        // A missing queue is an empty one; anything else is retried by the read
        // below so the error names the failure that actually happened.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => None,
    };
    if let Some(key) = key {
        if let Some(raw) = cached(path, key) {
            return Ok(raw);
        }
    }
    let bytes = std::fs::read(path).map_err(|source| StoreError::io(path, source))?;
    let raw: Vec<serde_json::Value> =
        serde_json::from_slice(&bytes).map_err(|exc| StoreError::Decode {
            path: path.to_path_buf(),
            message: exc.to_string(),
        })?;
    if let Some(key) = key {
        store(path, key, &raw);
    }
    Ok(raw)
}

/// Load the draft queue; an absent file is an empty queue.
///
/// # Errors
/// Returns [`StoreError`] when the file exists but cannot be read or decoded.
pub fn load(path: &Path) -> Result<Vec<Draft>, StoreError> {
    read_raw(path)?
        .into_iter()
        .map(|value| {
            Draft::from_json_value(value).map_err(|exc| StoreError::Decode {
                path: path.to_path_buf(),
                message: exc.to_string(),
            })
        })
        .collect()
}

/// Save the queue atomically.
///
/// # Errors
/// Returns [`StoreError`] when the queue cannot be encoded or written.
pub fn save(path: &Path, drafts: &[Draft]) -> Result<(), StoreError> {
    let values = drafts
        .iter()
        .map(Draft::to_json_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|exc| StoreError::Encode {
            what: "draft queue",
            message: exc.to_string(),
        })?;
    let payload = serde_json::to_string_pretty(&values).map_err(|exc| StoreError::Encode {
        what: "draft queue",
        message: exc.to_string(),
    })?;
    write_atomic(path, payload.as_bytes())?;
    invalidate(path);
    Ok(())
}

/// Drop one path from the decode cache.
pub fn invalidate(path: &Path) {
    if let Ok(mut cache) = CACHE.lock() {
        cache.retain(|(cached, _)| cached != path);
    }
}

fn cache_key(metadata: &std::fs::Metadata) -> (u128, u64) {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    (modified, metadata.len())
}

fn cached(path: &Path, (modified_ns, size): (u128, u64)) -> Option<Vec<serde_json::Value>> {
    // A poisoned lock only costs a cache miss: the value is valid JSON either
    // way, so rebuilding it is always safe.
    let cache = CACHE.lock().ok()?;
    cache
        .iter()
        .find(|(cached, _)| cached == path)
        .filter(|(_, entry)| entry.modified_ns == modified_ns && entry.size == size)
        .map(|(_, entry)| entry.raw.clone())
}

fn store(path: &Path, key: (u128, u64), raw: &[serde_json::Value]) {
    let entry = CacheEntry {
        modified_ns: key.0,
        size: key.1,
        raw: raw.to_vec(),
    };
    if let Ok(mut cache) = CACHE.lock() {
        cache.retain(|(cached, _)| cached != path);
        cache.push((path.to_path_buf(), entry));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn draft(id: &str, title: &str) -> Draft {
        Draft {
            id: id.into(),
            source: "atento-blog".into(),
            url: format!("https://x/blog/{id}"),
            title: title.into(),
            destinations: vec!["facebook".into()],
            ..Draft::default()
        }
    }

    #[test]
    fn round_trip_atomic() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queue.json");
        let drafts = vec![draft("post-one", ""), draft("post-two", "")];
        save(&path, &drafts).expect("save");
        let loaded = load(&path).expect("load");
        assert_eq!(
            loaded.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            ["post-one", "post-two"]
        );
        assert!(!dir.path().join("queue.json.tmp").exists());
    }

    #[test]
    fn cache_invalidates_on_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queue.json");
        save(&path, &[draft("post-one", "one")]).expect("save");
        assert_eq!(load(&path).expect("load")[0].title, "one");
        save(&path, &[draft("post-one", "two")]).expect("save");
        assert_eq!(load(&path).expect("load")[0].title, "two");
    }

    #[test]
    fn cache_reflects_external_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queue.json");
        save(&path, &[draft("post-one", "one")]).expect("save");
        load(&path).expect("warm the cache");
        // A different size is enough to invalidate the (mtime, size) key.
        std::fs::write(
            &path,
            serde_json::to_string(&[draft("post-one", "two-two")]).expect("encode"),
        )
        .expect("external write");
        assert_eq!(load(&path).expect("load")[0].title, "two-two");
    }

    #[test]
    fn load_returns_independent_copies() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queue.json");
        save(&path, &[draft("post-one", "one")]).expect("save");
        let mut first = load(&path).expect("load");
        first[0].title = "mutated".into();
        assert_eq!(load(&path).expect("load")[0].title, "one");
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let loaded = load(&dir.path().join("nope.json")).expect("empty queue");
        assert!(loaded.is_empty(), "got {loaded:?}");
    }

    #[test]
    fn load_reads_a_hand_written_queue() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queue.json");
        // Unknown keys are ignored and the legacy flat post fields migrate onto
        // the first destination, exactly as a queue written by an older build.
        std::fs::write(
            &path,
            r#"[{
                "id": "x",
                "title": "t",
                "destinations": ["facebook"],
                "state": "posted",
                "post_id": "1_2",
                "permalink": "https://www.facebook.com/1_2",
                "posted_at": "2026-09-10T12:00:00+07:00",
                "legacy": 1
            }]"#,
        )
        .expect("write");
        let loaded = load(&path).expect("load");
        assert_eq!(loaded[0].id, "x");
        assert_eq!(loaded[0].state, social_bot_domain::drafts::State::Posted);
        assert_eq!(loaded[0].posts["facebook"].post_id, "1_2");
    }

    #[test]
    fn invalidate_drops_the_cached_decode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queue.json");
        save(&path, &[draft("post-one", "one")]).expect("save");
        load(&path).expect("warm the cache");
        // Same byte length on purpose: only the explicit invalidation can make
        // the fresh read win over a cache entry with a matching (mtime, size).
        let text = std::fs::read_to_string(&path).expect("read");
        std::fs::write(&path, text.replace("\"one\"", "\"two\"")).expect("rewrite");
        invalidate(&path);
        assert_eq!(load(&path).expect("load")[0].title, "two");
    }

    #[test]
    fn a_malformed_queue_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queue.json");
        std::fs::write(&path, "{not json").expect("write");
        assert!(load(&path).is_err());
    }

    #[test]
    fn unicode_preserved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queue.json");
        save(&path, &[draft("post-one", "Cách luyện Speaking")]).expect("save");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("Cách luyện Speaking"));
        assert_eq!(load(&path).expect("load")[0].title, "Cách luyện Speaking");
    }

    #[test]
    fn the_file_is_pretty_printed_without_a_trailing_newline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queue.json");
        save(&path, &[draft("post-one", "one")]).expect("save");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.starts_with("[\n  {"), "got {text:?}");
        assert!(!text.ends_with('\n'));
    }
}
