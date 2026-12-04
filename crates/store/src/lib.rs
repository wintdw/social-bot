//! Persistence for the social bot: configuration, the draft queue, media,
//! the seen ledger, the feed cache and the publish audit.
//!
//! Every path is resolved against one project root. Nothing here knows about a
//! platform.

pub mod audit;
pub mod config;
pub mod drafts_store;
pub mod feed_cache;
pub mod media;
pub mod seen;

use std::path::{Path, PathBuf};

/// A storage failure.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A file could not be read or written.
    #[error("{path}: {source}")]
    Io {
        /// The file involved.
        path: PathBuf,
        /// The operating-system error.
        #[source]
        source: std::io::Error,
    },
    /// A document could not be decoded.
    #[error("{path}: {message}")]
    Decode {
        /// The file involved.
        path: PathBuf,
        /// What was wrong.
        message: String,
    },
    /// A document could not be encoded.
    #[error("cannot encode {what}: {message}")]
    Encode {
        /// What was being encoded.
        what: &'static str,
        /// What was wrong.
        message: String,
    },
}

impl StoreError {
    /// Wrap an I/O error with the path it happened on.
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// The project root and the data paths derived from a [`social_bot_domain::config::Config`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// Project root; relative config paths resolve against it.
    pub root: PathBuf,
}

impl Paths {
    /// Paths rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Resolve a configured path against the project root.
    #[must_use]
    pub fn resolve(&self, value: &str) -> PathBuf {
        let path = Path::new(value);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        }
    }

    /// The review data directory.
    #[must_use]
    pub fn review_dir(&self, config: &social_bot_domain::config::Config) -> PathBuf {
        self.resolve(&config.review.dir)
    }

    /// The draft queue file.
    #[must_use]
    pub fn queue_path(&self, config: &social_bot_domain::config::Config) -> PathBuf {
        self.review_dir(config).join(&config.review.queue_name)
    }

    /// The scan dedupe ledger.
    #[must_use]
    pub fn seen_path(&self, config: &social_bot_domain::config::Config) -> PathBuf {
        self.review_dir(config).join(&config.review.seen_name)
    }

    /// The publish audit log.
    #[must_use]
    pub fn published_path(&self, config: &social_bot_domain::config::Config) -> PathBuf {
        self.resolve(&config.publish.dir)
            .join(&config.publish.log_name)
    }

    /// The feed cache directory.
    #[must_use]
    pub fn feed_dir(&self, config: &social_bot_domain::config::Config) -> PathBuf {
        self.resolve(&config.feed.dir)
    }

    /// The idea ledger directory.
    #[must_use]
    pub fn ideas_dir(&self, config: &social_bot_domain::config::Config) -> PathBuf {
        self.resolve(&config.ideas.dir)
    }
}

/// Create a parent directory when it does not exist.
pub fn ensure_parent(path: &Path) -> Result<(), StoreError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(parent).map_err(|source| StoreError::io(parent, source))
}

/// Write a file atomically (temp file + rename).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    ensure_parent(path)?;
    let temporary = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file")
    ));
    std::fs::write(&temporary, bytes).map_err(|source| StoreError::io(&temporary, source))?;
    std::fs::rename(&temporary, path).map_err(|source| StoreError::io(path, source))
}
