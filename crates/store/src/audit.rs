//! The append-only publish audit log.

use std::io::Write;
use std::path::Path;

use crate::{StoreError, ensure_parent};

/// Append one JSON line to the audit log.
///
/// # Errors
/// Returns [`StoreError`] when the record cannot be encoded or written.
pub fn append(path: &Path, record: &serde_json::Value) -> Result<(), StoreError> {
    ensure_parent(path)?;
    let mut payload = serde_json::to_string(record).map_err(|exc| StoreError::Encode {
        what: "audit record",
        message: exc.to_string(),
    })?;
    payload.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|source| StoreError::io(path, source))?;
    file.write_all(payload.as_bytes())
        .map_err(|source| StoreError::io(path, source))
}

/// Read every audit record, oldest first.
///
/// A blank line or a line that does not decode is skipped, like the Python
/// reader: a half-written record must not hide the rest of the log. An absent
/// log is an empty one.
///
/// # Errors
/// Returns [`StoreError`] when the log exists but cannot be read or decoded.
pub fn read_all(path: &Path) -> Result<Vec<serde_json::Value>, StoreError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(StoreError::io(path, source)),
    };
    Ok(text
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            serde_json::from_str(line).ok()
        })
        .collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn append_audit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("published.jsonl");
        append(&path, &json!({"id": "x", "post_id": "1"})).expect("append");
        append(&path, &json!({"id": "y", "post_id": "2"})).expect("append");
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .expect("read")
            .lines()
            .map(|line| serde_json::from_str(line).expect("json line"))
            .collect();
        assert_eq!(
            lines
                .iter()
                .map(|line| line["id"].as_str())
                .collect::<Vec<_>>(),
            [Some("x"), Some("y"),]
        );
    }

    #[test]
    fn append_creates_the_parent_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("published.jsonl");
        append(&path, &json!({"id": "x"})).expect("append");
        assert!(path.is_file());
    }

    #[test]
    fn read_all_skips_blank_and_malformed_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("published.jsonl");
        std::fs::write(
            &path,
            "{\"id\": \"x\"}\n\nnot json\n{\"id\": \"y\"}\n{\"id\": \"z\"",
        )
        .expect("write");
        let records = read_all(&path).expect("read");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["id"], "x");
        assert_eq!(records[1]["id"], "y");
    }

    #[test]
    fn a_missing_log_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let records = read_all(&dir.path().join("nope.jsonl")).expect("empty log");
        assert!(records.is_empty(), "got {records:?}");
    }

    #[test]
    fn unicode_preserved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("published.jsonl");
        append(&path, &json!({"caption": "Cách luyện Speaking"})).expect("append");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("Cách luyện Speaking"));
    }
}
