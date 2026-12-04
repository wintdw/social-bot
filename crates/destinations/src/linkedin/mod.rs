//! `LinkedIn`: publishes through linkin-bot's `POST /post` gateway.

pub mod publisher;
pub mod status;

pub use publisher::LinkedInPublisher;
