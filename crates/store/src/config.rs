//! Config loading: built-in defaults deep-merged with `config.yaml`, then with
//! the `credentials.yaml` beside it.

use std::path::{Path, PathBuf};

use social_bot_domain::config::{CREDENTIALS_NAME, Config, known_destination};

use crate::{Paths, StoreError};

/// Load the config from an explicit path, or `<root>/config.yaml`.
///
/// A missing config file is not an error: the built-in defaults are used on
/// their own. A `credentials.yaml` sitting next to whichever config file is in
/// use is merged last, so the secret token stays out of the committed config.
///
/// # Errors
/// Returns [`StoreError`] when a file cannot be read or decoded, or when the
/// merged configuration fails validation.
pub fn load_config(root: &Path, path: Option<&Path>) -> Result<Config, StoreError> {
    let source = path.map_or_else(|| config_path(root), Path::to_path_buf);
    let mut merged = Config::defaults_value();
    if source.exists() {
        merged = deep_merge(merged, read_yaml(&source)?);
    }
    let credentials = credentials_path(&source);
    if credentials.exists() {
        merged = deep_merge(merged, read_yaml(&credentials)?);
    }
    // The typed `Config` cannot see a block for a platform it does not know, so
    // the mapping is checked before it is dropped.
    reject_unknown_destinations(&merged, &source)?;
    let config: Config = serde_yaml::from_value(merged)
        .map_err(|exc| invalid(&source, format!("cannot decode config: {exc}")))?;
    config
        .validate()
        .map_err(|exc| invalid(&source, exc.to_string()))?;
    Ok(config)
}

/// The config path for a root.
#[must_use]
pub fn config_path(root: &Path) -> PathBuf {
    root.join("config.yaml")
}

/// The credentials path beside a config file.
#[must_use]
pub fn credentials_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name(CREDENTIALS_NAME)
}

/// Load config through [`Paths`].
///
/// # Errors
/// As [`load_config`].
pub fn load(paths: &Paths, path: Option<&Path>) -> Result<Config, StoreError> {
    load_config(&paths.root, path)
}

/// Deep-merge a decoded override into a decoded base (override wins).
#[must_use]
pub fn deep_merge(base: serde_yaml::Value, over: serde_yaml::Value) -> serde_yaml::Value {
    use serde_yaml::Value;
    match (base, over) {
        (Value::Mapping(mut base), Value::Mapping(over)) => {
            for (key, value) in over {
                match base.remove(&key) {
                    Some(existing) => {
                        base.insert(key, deep_merge(existing, value));
                    }
                    None => {
                        base.insert(key, value);
                    }
                }
            }
            Value::Mapping(base)
        }
        (_, over) => over,
    }
}

/// Decode a YAML document into a mapping (`{}` for an empty document).
fn read_yaml(path: &Path) -> Result<serde_yaml::Value, StoreError> {
    let text = std::fs::read_to_string(path).map_err(|source| StoreError::io(path, source))?;
    let value: serde_yaml::Value = serde_yaml::from_str(&text)
        .map_err(|exc| invalid(path, format!("cannot decode yaml: {exc}")))?;
    Ok(match value {
        serde_yaml::Value::Null => serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
        other => other,
    })
}

/// Refuse a `destinations.<name>` block for a platform the registry does not know.
fn reject_unknown_destinations(merged: &serde_yaml::Value, path: &Path) -> Result<(), StoreError> {
    let Some(blocks) = merged
        .get("destinations")
        .and_then(serde_yaml::Value::as_mapping)
    else {
        return Ok(());
    };
    for key in blocks.keys() {
        if let Some(name) = key.as_str() {
            if !known_destination(name) {
                return Err(invalid(
                    path,
                    format!("config: unknown destination {name:?}"),
                ));
            }
        }
    }
    Ok(())
}

fn invalid(path: &Path, message: impl Into<String>) -> StoreError {
    StoreError::Decode {
        path: path.to_path_buf(),
        message: message.into(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use social_bot_domain::config::SourceType;

    fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write test yaml");
        path
    }

    #[test]
    fn defaults_when_config_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = load_config(dir.path(), Some(&dir.path().join("does-not-exist.yaml")))
            .expect("defaults");
        assert_eq!(config.destinations.facebook.api_version, "v26.0");
        assert_eq!(
            config.destinations.facebook.base_url,
            "https://graph.facebook.com"
        );
        assert_eq!(
            config.destinations.linkedin.base_url,
            "http://host.docker.internal:8082"
        );
        assert_eq!(config.feed.limit, 10);
    }

    #[test]
    fn deep_merge_overrides_nested() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(
            dir.path(),
            "config.yaml",
            "destinations:\n  facebook:\n    api_version: v25.0\nfeed:\n  limit: 3\n",
        );
        let config = load_config(dir.path(), Some(&path)).expect("merged config");
        assert_eq!(config.destinations.facebook.api_version, "v25.0");
        // The sibling key survives the nested merge.
        assert_eq!(
            config.destinations.facebook.base_url,
            "https://graph.facebook.com"
        );
        assert_eq!(
            config.destinations.linkedin.base_url,
            "http://host.docker.internal:8082"
        );
        assert_eq!(config.feed.limit, 3);
    }

    #[test]
    fn credentials_file_supplies_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(
            dir.path(),
            "config.yaml",
            "destinations:\n  facebook:\n    account_id: '1'\n",
        );
        write(
            dir.path(),
            "credentials.yaml",
            "destinations:\n  facebook:\n    token: cred-token\n",
        );
        let config = load_config(dir.path(), Some(&path)).expect("config with credentials");
        assert_eq!(config.destinations.facebook.token, "cred-token");
        assert_eq!(config.destinations.facebook.account_id, "1");
    }

    #[test]
    fn credentials_file_overrides_config_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(
            dir.path(),
            "config.yaml",
            "destinations:\n  facebook:\n    token: cfg-token\n",
        );
        write(
            dir.path(),
            "credentials.yaml",
            "destinations:\n  facebook:\n    token: cred-token\n",
        );
        let config = load_config(dir.path(), Some(&path)).expect("config with credentials");
        assert_eq!(config.destinations.facebook.token, "cred-token");
    }

    #[test]
    fn missing_credentials_file_keeps_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yaml");
        let config = load_config(dir.path(), Some(&path)).expect("defaults");
        assert_eq!(config.destinations.facebook.token, "");
    }

    #[test]
    fn env_beats_credentials_file() {
        use social_bot_domain::config::resolve_token;

        let dir = tempfile::tempdir().expect("tempdir");
        write(
            dir.path(),
            "credentials.yaml",
            "destinations:\n  facebook:\n    token: cred-token\n",
        );
        let path = dir.path().join("config.yaml");
        let config = load_config(dir.path(), Some(&path)).expect("config with credentials");
        let env = |key: &str| (key == "SOCIAL_BOT_TOKEN").then(|| "env-token".to_string());
        assert_eq!(resolve_token("facebook", &config, None, env), "env-token");
    }

    #[test]
    fn defaults_include_pipeline_sections() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config =
            load_config(dir.path(), Some(&dir.path().join("missing.yaml"))).expect("defaults");
        assert_eq!(config.sources[0].name, "atento-blog");
        assert_eq!(config.sources[0].kind, SourceType::Index);
        assert_eq!(config.publish.destinations, vec!["facebook", "linkedin"]);
        assert!(
            config.publish.post_at.is_empty(),
            "timed posting is off by default"
        );
        assert_eq!(config.publish.post_per_slot, 1);
        assert_eq!(config.publish.interval_days, 0);
        assert_eq!(config.publish.recent_captions, 12);
        assert_eq!(config.blog.scan_at, vec!["06:00"]);
        assert_eq!(config.blog.max_age_days, 0);
        assert_eq!(config.review.dir, "data/review");
        assert_eq!(config.publish.log_name, "published.jsonl");
    }

    #[test]
    fn defaults_include_the_ideas_section() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config =
            load_config(dir.path(), Some(&dir.path().join("missing.yaml"))).expect("defaults");
        assert_eq!(config.ideas.topics_file, "data/ideas/topics.md");
        assert_eq!(config.ideas.source_name, "atento-original");
    }

    #[test]
    fn validate_accepts_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        load_config(dir.path(), Some(&dir.path().join("missing.yaml"))).expect("defaults validate");
    }

    #[test]
    fn validate_accepts_a_configured_post_schedule() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(
            dir.path(),
            "config.yaml",
            "publish:\n  post_at:\n    - '09:00'\n    - '20:30'\n    - '19:30-21:00'\n  post_per_slot: 2\n  interval_days: 2\n",
        );
        load_config(dir.path(), Some(&path)).expect("a scheduled poster validates");
    }

    #[test]
    fn validate_accepts_destination_skip_days() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(
            dir.path(),
            "config.yaml",
            "publish:\n  destination_skip_days:\n    linkedin:\n      - Sat\n      - Sun\n",
        );
        load_config(dir.path(), Some(&path)).expect("skip days validate");
    }

    #[test]
    fn validate_rejects_bad_skip_days() {
        let cases = [
            (
                "bad-weekday",
                "publish:\n  destination_skip_days:\n    linkedin:\n      - Funday\n",
            ),
            (
                "out-of-range-weekday",
                "publish:\n  destination_skip_days:\n    linkedin:\n      - 7\n",
            ),
            (
                "not-a-list",
                "publish:\n  destination_skip_days:\n    linkedin: Sat\n",
            ),
            (
                "unknown-destination",
                "publish:\n  destination_skip_days:\n    mastodon:\n      - Sat\n",
            ),
        ];
        for (name, body) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = write(dir.path(), "config.yaml", body);
            assert!(load_config(dir.path(), Some(&path)).is_err(), "case {name}");
        }
    }

    /// The Python suite also rejects a malformed `api_version` and an `http`
    /// Facebook base URL; those two rules live in the destination adapter's
    /// `validate_config` upstream and are not part of the domain validator yet,
    /// so they are not asserted here.
    #[test]
    fn validate_rejects_bad_config() {
        let cases = [
            (
                "bad-timeout",
                "destinations:\n  facebook:\n    timeout_seconds: -1\n",
            ),
            (
                "bad-linkedin-visibility",
                "destinations:\n  linkedin:\n    visibility: FRIENDS\n",
            ),
            ("zero-limit", "feed:\n  limit: 0\n"),
        ];
        for (name, body) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = write(dir.path(), "config.yaml", body);
            assert!(load_config(dir.path(), Some(&path)).is_err(), "case {name}");
        }
    }

    #[test]
    fn validate_rejects_bad_pipeline_config() {
        let cases = [
            ("empty-sources", "sources: []\n"),
            (
                "sitemap-needs-prefix",
                "sources:\n  - name: x\n    type: sitemap\n    url: https://x\n",
            ),
            (
                "bad-source-type",
                "sources:\n  - name: x\n    type: ftp\n    url: https://x\n    path_prefix: /b/\n",
            ),
            (
                "http-source-url",
                "sources:\n  - name: x\n    type: rss\n    url: http://x\n",
            ),
            (
                "unknown-destination-block",
                "destinations:\n  mastodon: {}\n",
            ),
            ("no-destinations", "publish:\n  destinations: []\n"),
            (
                "unknown-destination",
                "publish:\n  destinations:\n    - mastodon\n",
            ),
            ("bad-post-at", "publish:\n  post_at:\n    - nope\n"),
            (
                "out-of-range-post-at",
                "publish:\n  post_at:\n    - '24:00'\n",
            ),
            (
                "post-at-window-triple",
                "publish:\n  post_at:\n    - 19:30-21:00-22:00\n",
            ),
            (
                "post-at-window-reversed",
                "publish:\n  post_at:\n    - 21:00-19:30\n",
            ),
            ("post-at-not-a-list", "publish:\n  post_at: '09:00'\n"),
            ("zero-post-per-slot", "publish:\n  post_per_slot: 0\n"),
            ("negative-interval-days", "publish:\n  interval_days: -1\n"),
            (
                "negative-recent-captions",
                "publish:\n  recent_captions: -1\n",
            ),
            ("bad-scan-at", "blog:\n  scan_at:\n    - nope\n"),
            ("empty-scan-at", "blog:\n  scan_at: []\n"),
            ("bad-blog-timeout", "blog:\n  timeout_seconds: 0\n"),
            ("zero-max-scan", "blog:\n  max_scan: 0\n"),
            ("negative-max-age-days", "blog:\n  max_age_days: -1\n"),
            ("blank-ideas-topics-file", "ideas:\n  topics_file: '   '\n"),
            ("blank-ideas-source-name", "ideas:\n  source_name: '  '\n"),
        ];
        for (name, body) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = write(dir.path(), "config.yaml", body);
            assert!(load_config(dir.path(), Some(&path)).is_err(), "case {name}");
        }
    }

    #[test]
    fn an_empty_yaml_document_is_the_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(dir.path(), "config.yaml", "");
        let config = load_config(dir.path(), Some(&path)).expect("empty yaml is valid");
        assert_eq!(config.feed.limit, 10);
    }

    #[test]
    fn a_relative_config_path_is_the_explicit_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(dir.path(), "custom.yaml", "feed:\n  limit: 2\n");
        let config = load_config(Path::new("/nonexistent"), Some(&path)).expect("explicit path");
        assert_eq!(config.feed.limit, 2);
    }
}
