//! Pure domain rules for the social bot: captions, drafts, sources, ideas,
//! configuration and scheduling. No I/O, no ambient time, no network.

pub mod caption;
pub mod caption_lint;
pub mod config;
pub mod drafts;
pub mod feed;
pub mod ideas;
pub mod schedule;
pub mod source;
pub mod video_spec;

/// A domain rule was applied to a value that cannot support it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[expect(
    clippy::enum_variant_names,
    reason = "each variant names the layer that rejected the value"
)]
pub enum DomainError {
    /// A draft is in a state the requested transition does not allow.
    #[error("draft {id:?} in state {state:?} cannot {action}")]
    InvalidTransition {
        /// Draft id the rule was applied to.
        id: String,
        /// The state it was in.
        state: String,
        /// The transition that was refused.
        action: String,
    },
    /// A configuration value is unusable.
    #[error("config: {0}")]
    InvalidConfig(String),
    /// Input could not be parsed.
    #[error("{0}")]
    InvalidInput(String),
}
