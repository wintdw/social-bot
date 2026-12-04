//! Facebook: the Graph API client, the publisher, the account reader and the feed.

pub mod api;
pub mod feed;
pub mod publisher;
pub mod reader;

pub use publisher::FacebookPublisher;
pub use reader::FacebookReader;
