//! Destination contracts: the seam every platform plugs into.
//!
//! A `Publisher` turns an approved draft into a real post; an `AccountReader`
//! reads the account's own feed, identity and token status. The core reaches a
//! platform only through [`registry`].

pub mod base;
pub mod facebook;
pub mod linkedin;
pub mod registry;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use social_bot_domain::drafts::Draft;
use social_bot_domain::feed::FeedItem;

/// A destination could not accept the post.
#[derive(Debug, thiserror::Error)]
pub enum DestinationError {
    /// The destination is not configured (missing token or URL).
    #[error("{destination}: not configured")]
    NotConfigured {
        /// Destination name.
        destination: &'static str,
    },
    /// The request failed before a response was read.
    #[error("{destination}: {message}")]
    Transport {
        /// Destination name.
        destination: &'static str,
        /// What went wrong.
        message: String,
    },
    /// The platform rejected the call.
    #[error("{destination}: {message}")]
    Api {
        /// Destination name.
        destination: &'static str,
        /// The platform's message.
        message: String,
        /// The platform's error code, when it gave one.
        code: Option<i64>,
    },
    /// The content cannot be sent to this destination.
    #[error("{destination}: {message}")]
    Refused {
        /// Destination name.
        destination: &'static str,
        /// Why it was refused.
        message: String,
    },
    /// A feature is not supported by this destination.
    #[error("{destination}: {feature} is not supported")]
    Unsupported {
        /// Destination name.
        destination: &'static str,
        /// The feature.
        feature: &'static str,
    },
    /// The draft's stored media could not be read.
    #[error("{destination}: {message}")]
    Media {
        /// Destination name.
        destination: &'static str,
        /// What went wrong.
        message: String,
    },
}

impl DestinationError {
    /// A refusal from `name`.
    #[must_use]
    pub fn refused(name: &'static str, message: impl Into<String>) -> Self {
        Self::Refused {
            destination: name,
            message: message.into(),
        }
    }

    /// A transport failure from `name`.
    #[must_use]
    pub fn transport(name: &'static str, message: impl Into<String>) -> Self {
        Self::Transport {
            destination: name,
            message: message.into(),
        }
    }

    /// An API failure from `name`.
    #[must_use]
    pub fn api(name: &'static str, message: impl Into<String>, code: Option<i64>) -> Self {
        Self::Api {
            destination: name,
            message: message.into(),
            code,
        }
    }
}

/// What a publisher returns after a real send.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishResult {
    /// Destination name.
    pub destination: String,
    /// The platform's post id.
    pub post_id: String,
    /// The public permalink, when the platform gives one.
    pub permalink: String,
    /// An unpublished (admin-only) send.
    pub private: bool,
}

/// The raw `post` utility request (status/link/photo), outside the draft pipeline.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirectPost {
    /// The status text.
    pub caption: String,
    /// An optional link.
    pub link: String,
    /// An optional photo path or URL.
    pub photo: String,
    /// Whether the post is public.
    pub published: bool,
    /// An account override.
    pub account_id: String,
}

/// An account identity.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// The account/page id.
    pub id: String,
    /// The account/page name.
    pub name: String,
}

/// The result of a feed refresh.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefreshResult {
    /// The feed items refreshed.
    pub count: usize,
    /// The cache paths written.
    pub json_path: String,
    /// The rendered cache path.
    pub html_path: String,
}

/// Turns an approved draft into a post on one platform.
#[async_trait]
pub trait Publisher: Send + Sync {
    /// The registry name.
    fn name(&self) -> &'static str;
    /// The human-facing label.
    fn label(&self) -> &'static str;
    /// Whether a photo can be attached.
    fn supports_images(&self) -> bool {
        true
    }
    /// Whether an unpublished send is possible.
    fn supports_private(&self) -> bool {
        true
    }
    /// Whether a video can be published.
    fn supports_video(&self) -> bool {
        false
    }
    /// Whether a published post can be deleted.
    fn supports_delete(&self) -> bool {
        false
    }
    /// The post-body character cap; 0 means none.
    fn max_text_chars(&self) -> usize {
        0
    }
    /// Whether the raw `post` utility is supported.
    fn supports_direct(&self) -> bool {
        false
    }
    /// Whether the destination has the credentials it needs.
    fn configured(&self) -> bool;
    /// The endpoint a real send would hit (dry-run text).
    fn describe(&self, draft: &Draft) -> String;
    /// Send the draft.
    ///
    /// # Errors
    /// Returns [`DestinationError`] when the destination refuses or fails.
    async fn publish(&self, draft: &Draft) -> Result<PublishResult, DestinationError>;
    /// Delete a post this adapter published.
    ///
    /// # Errors
    /// Returns [`DestinationError`] when deletion is unsupported or fails.
    async fn delete_post(&self, post_id: &str) -> Result<(), DestinationError>;
    /// Endpoint and fields for the direct-post dry run.
    ///
    /// # Errors
    /// Returns [`DestinationError`] when direct posting is unsupported.
    async fn describe_direct(
        &self,
        request: &DirectPost,
    ) -> Result<serde_json::Value, DestinationError>;
    /// Post raw content outside the draft pipeline.
    ///
    /// # Errors
    /// Returns [`DestinationError`] when direct posting is unsupported or fails.
    async fn direct_post(
        &self,
        request: &DirectPost,
    ) -> Result<serde_json::Value, DestinationError>;
}

/// Reads an account's own feed and identity for the operator UI.
#[async_trait]
pub trait AccountReader: Send + Sync {
    /// The registry name.
    fn name(&self) -> &'static str;
    /// The human-facing label.
    fn label(&self) -> &'static str;
    /// Account identity as `{id, name}`.
    ///
    /// # Errors
    /// Returns [`DestinationError`] when the identity cannot be read.
    async fn account(&self) -> Result<Account, DestinationError>;
    /// The account's own recent feed, newest first.
    ///
    /// # Errors
    /// Returns [`DestinationError`] when the feed cannot be fetched.
    async fn fetch_feed(
        &self,
        limit: usize,
        account_id: &str,
    ) -> Result<Vec<FeedItem>, DestinationError>;
    /// Token introspection for the dashboard's Token panel.
    ///
    /// # Errors
    /// Returns [`DestinationError`] when the token cannot be checked.
    async fn token_status(&self) -> Result<serde_json::Value, DestinationError>;
    /// The token owner (`whoami`).
    ///
    /// # Errors
    /// Returns [`DestinationError`] when the identity cannot be read.
    async fn identity(&self) -> Result<serde_json::Value, DestinationError>;
    /// Accounts this credential can manage (`whoami`).
    ///
    /// # Errors
    /// Returns [`DestinationError`] when the list cannot be read.
    async fn accounts(&self) -> Result<Vec<Account>, DestinationError>;
    /// The account feed rendered as markdown (`feed`).
    ///
    /// # Errors
    /// Returns [`DestinationError`] when the feed cannot be fetched.
    async fn feed_markdown(
        &self,
        limit: usize,
        account_id: &str,
    ) -> Result<String, DestinationError>;
    /// Fetch the feed and write the cached copy.
    ///
    /// # Errors
    /// Returns [`DestinationError`] when the fetch or the write fails.
    async fn refresh(&self) -> Result<RefreshResult, DestinationError>;
}
