//! The seen ledger: ids already scanned, so a source item is queued once.

use std::collections::BTreeSet;
use std::path::Path;

use crate::{StoreError, write_atomic};

/// Load the seen ids; an absent file is an empty set.
///
/// # Errors
/// Returns [`StoreError`] when the file exists but cannot be read or decoded.
pub fn load(path: &Path) -> Result<BTreeSet<String>, StoreError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(source) => return Err(StoreError::io(path, source)),
    };
    let ids: Vec<String> = serde_json::from_slice(&bytes).map_err(|exc| StoreError::Decode {
        path: path.to_path_buf(),
        message: exc.to_string(),
    })?;
    Ok(ids.into_iter().collect())
}

/// Save the seen ids.
///
/// # Errors
/// Returns [`StoreError`] when the ledger cannot be encoded or written.
pub fn save(path: &Path, seen: &BTreeSet<String>) -> Result<(), StoreError> {
    // A `BTreeSet<String>` iterates in code-point order, which is what the
    // Python ledger stores (`json.dumps(sorted(seen))`).
    let ids: Vec<&String> = seen.iter().collect();
    let payload = serde_json::to_string_pretty(&ids).map_err(|exc| StoreError::Encode {
        what: "seen ledger",
        message: exc.to_string(),
    })?;
    write_atomic(path, payload.as_bytes())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_ledger_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ids = load(&dir.path().join("seen.json")).expect("empty ledger");
        assert!(ids.is_empty(), "got {ids:?}");
    }

    #[test]
    fn the_ledger_round_trips_sorted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("seen.json");
        let seen: BTreeSet<String> = ["b", "a", "c"].iter().map(ToString::to_string).collect();
        save(&path, &seen).expect("save");
        assert_eq!(load(&path).expect("load"), seen);
        let text = std::fs::read_to_string(&path).expect("read");
        let first = text.find("\"a\"").expect("a");
        let second = text.find("\"b\"").expect("b");
        let third = text.find("\"c\"").expect("c");
        assert!(first < second && second < third);
    }

    #[test]
    fn the_ledger_is_a_json_array() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("seen.json");
        save(
            &path,
            &["atento-blog:mot-bai".to_string()].into_iter().collect(),
        )
        .expect("save");
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(value[0], "atento-blog:mot-bai");
    }

    #[test]
    fn a_malformed_ledger_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("seen.json");
        std::fs::write(&path, "{\"not\": \"a list\"}").expect("write");
        assert!(load(&path).is_err());
    }
}
