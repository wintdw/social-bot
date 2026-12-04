//! Typed configuration, its built-in defaults, validation and token resolution.
//!
//! File loading (YAML, `credentials.yaml`, the project root) lives in
//! `social-bot-store`; this module stays pure.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::DomainError;

/// Global token env var.
pub const TOKEN_ENV: &str = "SOCIAL_BOT_TOKEN";
/// Credentials file merged last, next to the config file.
pub const CREDENTIALS_NAME: &str = "credentials.yaml";
/// Cached feed JSON name.
pub const FEED_JSON_NAME: &str = "latest.json";
/// Cached feed HTML name.
pub const FEED_HTML_NAME: &str = "latest.html";

/// A source-feed type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SourceType {
    /// A sitemap's `<loc>` entries.
    #[default]
    Sitemap,
    /// RSS 2.0 or Atom.
    Rss,
    /// A listing page's JSON-LD `ItemList`.
    Index,
}

impl SourceType {
    /// The wire form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sitemap => "sitemap",
            Self::Rss => "rss",
            Self::Index => "index",
        }
    }
}

impl std::fmt::Display for SourceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One source feed to watch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceConfig {
    /// Stable source name, written on every draft.
    pub name: String,
    /// How to read the document.
    #[serde(rename = "type")]
    pub kind: SourceType,
    /// The feed URL.
    pub url: String,
    /// Only URLs containing this prefix are posts (`sitemap`/`index`).
    #[serde(default)]
    pub path_prefix: String,
    /// The source language.
    #[serde(default)]
    pub lang: String,
}

impl Default for SourceConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: SourceType::Sitemap,
            url: String::new(),
            path_prefix: String::new(),
            lang: String::new(),
        }
    }
}

/// Facebook Graph connection settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FacebookConfig {
    /// Graph API base URL.
    pub base_url: String,
    /// Pinned Graph API version.
    pub api_version: String,
    /// Per-request timeout.
    pub timeout_seconds: f64,
    /// The Page id.
    pub account_id: String,
    /// Resolved from credentials; never committed to `config.yaml`.
    pub token: String,
}

impl Default for FacebookConfig {
    fn default() -> Self {
        Self {
            base_url: "https://graph.facebook.com".into(),
            api_version: "v26.0".into(),
            timeout_seconds: 30.0,
            account_id: String::new(),
            token: String::new(),
        }
    }
}

/// The linkin-bot gateway settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkedInConfig {
    /// The sibling gateway URL.
    pub base_url: String,
    /// Per-request timeout (the gateway can take minutes for an image post).
    pub timeout_seconds: f64,
    /// `PUBLIC` or `CONNECTIONS`.
    pub visibility: String,
}

impl Default for LinkedInConfig {
    fn default() -> Self {
        Self {
            base_url: "http://host.docker.internal:8082".into(),
            timeout_seconds: 30.0,
            visibility: "PUBLIC".into(),
        }
    }
}

/// Connection settings, one block per destination.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Destinations {
    /// Facebook Graph settings.
    pub facebook: FacebookConfig,
    /// linkin-bot gateway settings.
    pub linkedin: LinkedInConfig,
}

impl Destinations {
    /// The default connection settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Feed cache settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedConfig {
    /// Default number of posts shown by `feed`.
    pub limit: usize,
    /// Cache directory, relative to the project root.
    pub dir: String,
}

impl Default for FeedConfig {
    fn default() -> Self {
        Self {
            limit: 10,
            dir: "data/feed".into(),
        }
    }
}

/// Review-queue storage settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewConfig {
    /// The review data directory.
    pub dir: String,
    /// The draft queue file name.
    pub queue_name: String,
    /// The scan dedupe ledger file name.
    pub seen_name: String,
}

impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            dir: "data/review".into(),
            queue_name: "queue.json".into(),
            seen_name: "seen.json".into(),
        }
    }
}

/// Series mastheads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Mastheads {
    /// Labels the operator may choose from.
    pub choices: Vec<String>,
    /// The label `blog masthead` backfills when a caption has none.
    pub default: String,
}

/// A `destination_skip_days` entry: a weekday name or a number (0 = Monday).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SkipDayInput {
    /// `Mon`, `monday`, ...
    Name(String),
    /// `0`..`6`.
    Number(i64),
}

/// Publishing settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PublishConfig {
    /// Global kill switch for approval.
    pub enabled: bool,
    /// Where a new draft is routed.
    pub destinations: Vec<String>,
    /// Container-local `HH:MM` slots or `HH:MM-HH:MM` windows.
    pub post_at: Vec<String>,
    /// Per-destination slot overrides.
    pub destination_post_at: BTreeMap<String, Vec<String>>,
    /// Per-destination weekdays the unattended poster skips.
    pub destination_skip_days: BTreeMap<String, Vec<SkipDayInput>>,
    /// Approved drafts sent per slot.
    pub post_per_slot: usize,
    /// Minimum days between scheduled public posts (0 = no minimum).
    pub interval_days: i64,
    /// Real but unpublished sends (admin-only).
    pub private: bool,
    /// Series masthead choices and the backfill default.
    pub mastheads: Mastheads,
    /// Recent captions the lint compares against (0 = off).
    pub recent_captions: usize,
    /// Soft writing budget for the posted text (0 = off).
    pub caption_max_chars: usize,
    /// Audit log directory.
    pub dir: String,
    /// Audit log file name.
    pub log_name: String,
}

impl Default for PublishConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            destinations: vec!["facebook".into(), "linkedin".into()],
            post_at: Vec::new(),
            destination_post_at: BTreeMap::new(),
            destination_skip_days: BTreeMap::new(),
            post_per_slot: 1,
            interval_days: 0,
            private: false,
            mastheads: Mastheads::default(),
            recent_captions: 12,
            caption_max_chars: 1800,
            dir: "data/publish".into(),
            log_name: "published.jsonl".into(),
        }
    }
}

/// Scanning settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlogConfig {
    /// Container-local `HH:MM` scan slots.
    pub scan_at: Vec<String>,
    /// Per-request timeout.
    pub timeout_seconds: f64,
    /// Retries with backoff.
    pub retries: u32,
    /// New drafts queued per source per scan.
    pub max_scan: usize,
    /// Drop items older than this many days (0 = off).
    pub max_age_days: i64,
    /// Excerpt truncation for feed items.
    pub excerpt_chars: usize,
    /// Fetch each new post page for title/excerpt/image.
    pub enrich: bool,
    /// User agent for source fetches.
    pub user_agent: String,
}

impl Default for BlogConfig {
    fn default() -> Self {
        Self {
            scan_at: vec!["06:00".into()],
            timeout_seconds: 30.0,
            retries: 2,
            max_scan: 12,
            max_age_days: 0,
            excerpt_chars: 240,
            enrich: true,
            user_agent: "social-bot/0.1 (+content pipeline)".into(),
        }
    }
}

/// Idea-seed settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IdeasConfig {
    /// A plain list of systems/themes, one per line.
    pub topics_file: String,
    /// The `source` written on an idea draft.
    pub source_name: String,
    /// Dedupe ledger directory.
    pub dir: String,
    /// Dedupe ledger file name.
    pub seen_name: String,
}

impl Default for IdeasConfig {
    fn default() -> Self {
        Self {
            topics_file: "data/ideas/topics.md".into(),
            source_name: "atento-original".into(),
            dir: "data/ideas".into(),
            seen_name: "seen.json".into(),
        }
    }
}

/// The whole configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Connection settings per destination.
    pub destinations: Destinations,
    /// Feed cache settings.
    pub feed: FeedConfig,
    /// Source feeds to scan.
    pub sources: Vec<SourceConfig>,
    /// Review-queue storage.
    pub review: ReviewConfig,
    /// Publishing settings.
    pub publish: PublishConfig,
    /// Scanning settings.
    pub blog: BlogConfig,
    /// Idea seeds.
    pub ideas: IdeasConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            destinations: Destinations::default(),
            feed: FeedConfig::default(),
            sources: vec![SourceConfig {
                name: "atento-blog".into(),
                kind: SourceType::Index,
                url: "https://atento.vn/blog".into(),
                path_prefix: "/blog/".into(),
                lang: "vi".into(),
            }],
            review: ReviewConfig::default(),
            publish: PublishConfig::default(),
            blog: BlogConfig::default(),
            ideas: IdeasConfig::default(),
        }
    }
}

impl Config {
    /// Email-safe defaults as a YAML value, for a deep merge with the file.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "Config is a plain serde struct, so serialization cannot fail"
    )]
    pub fn defaults_value() -> serde_yaml::Value {
        serde_yaml::to_value(Config::default()).expect("default config serializes")
    }

    /// Raise [`DomainError::InvalidConfig`] on unusable configuration.
    ///
    /// # Errors
    /// Returns the first invalid value found, named by its config path.
    pub fn validate(&self) -> Result<(), DomainError> {
        validate_destination_blocks(self)?;
        if self.feed.limit < 1 {
            return Err(invalid("feed.limit must be >= 1"));
        }
        if self.sources.is_empty() {
            return Err(invalid("sources must be a non-empty list"));
        }
        for source in &self.sources {
            if source.name.is_empty() {
                return Err(invalid("each source needs a name"));
            }
            if !source.url.starts_with("https://") {
                return Err(invalid(format!(
                    "source {:?} url must be an https URL",
                    source.name
                )));
            }
            if matches!(source.kind, SourceType::Sitemap | SourceType::Index)
                && source.path_prefix.is_empty()
            {
                return Err(invalid(format!(
                    "source {:?} needs path_prefix",
                    source.name
                )));
            }
        }
        let publish = &self.publish;
        if publish.destinations.is_empty() {
            return Err(invalid("publish.destinations must be a non-empty list"));
        }
        for destination in &publish.destinations {
            if !known_destination(destination) {
                return Err(invalid(format!(
                    "unknown publish destination {destination:?}"
                )));
            }
        }
        if publish.post_per_slot < 1 {
            return Err(invalid("publish.post_per_slot must be >= 1"));
        }
        if publish.interval_days < 0 {
            return Err(invalid("publish.interval_days must be >= 0"));
        }
        check_post_slots(&publish.post_at, "publish.post_at")?;
        for (name, slots) in &publish.destination_post_at {
            if !known_destination(name) {
                return Err(invalid(format!(
                    "unknown publish.destination_post_at destination {name:?}"
                )));
            }
            check_post_slots(slots, &format!("publish.destination_post_at.{name}"))?;
        }
        for (name, days) in &publish.destination_skip_days {
            if !known_destination(name) {
                return Err(invalid(format!(
                    "unknown publish.destination_skip_days destination {name:?}"
                )));
            }
            for day in days {
                parse_skip_day(day, &format!("publish.destination_skip_days.{name}"))?;
            }
        }
        if self.blog.timeout_seconds <= 0.0 {
            return Err(invalid("blog.timeout_seconds must be positive"));
        }
        if self.blog.max_scan < 1 {
            return Err(invalid("blog.max_scan must be >= 1"));
        }
        if self.blog.max_age_days < 0 {
            return Err(invalid("blog.max_age_days must be >= 0"));
        }
        if self.blog.scan_at.is_empty() {
            return Err(invalid("blog.scan_at must be a non-empty list of HH:MM"));
        }
        for slot in &self.blog.scan_at {
            parse_hhmm(slot, "blog.scan_at")?;
        }
        if self.ideas.topics_file.trim().is_empty() {
            return Err(invalid("ideas.topics_file must not be empty"));
        }
        if self.ideas.source_name.trim().is_empty() {
            return Err(invalid("ideas.source_name must not be empty"));
        }
        Ok(())
    }

    /// The Facebook connection block.
    #[must_use]
    pub fn facebook(&self) -> &FacebookConfig {
        &self.destinations.facebook
    }

    /// The linkin-bot gateway block.
    #[must_use]
    pub fn linkedin(&self) -> &LinkedInConfig {
        &self.destinations.linkedin
    }
}

/// Every known destination name, registry order (facebook first).
#[must_use]
pub fn destination_names() -> &'static [&'static str] {
    &["facebook", "linkedin"]
}

/// True for a known destination name.
#[must_use]
pub fn known_destination(name: &str) -> bool {
    destination_names().contains(&name)
}

fn invalid(message: impl Into<String>) -> DomainError {
    DomainError::InvalidConfig(message.into())
}

/// Parse `HH:MM` into minutes since midnight.
///
/// # Errors
/// Returns [`DomainError::InvalidConfig`] on anything else.
pub fn parse_hhmm(value: &str, field: &str) -> Result<u32, DomainError> {
    let (hour, minute) = value
        .split_once(':')
        .ok_or_else(|| invalid(format!("{field} has invalid time {value:?}")))?;
    if hour.len() != 2 || minute.len() != 2 {
        return Err(invalid(format!("{field} has invalid time {value:?}")));
    }
    let hour: u32 = hour
        .parse()
        .map_err(|_| invalid(format!("{field} has invalid time {value:?}")))?;
    let minute: u32 = minute
        .parse()
        .map_err(|_| invalid(format!("{field} has invalid time {value:?}")))?;
    if hour > 23 || minute > 59 {
        return Err(invalid(format!("{field} has invalid time {value:?}")));
    }
    Ok(hour * 60 + minute)
}

fn check_post_slots(slots: &[String], field: &str) -> Result<(), DomainError> {
    for slot in slots {
        if let Some((start, end)) = slot.split_once('-') {
            if parse_hhmm(start, field)? >= parse_hhmm(end, field)? {
                return Err(invalid(format!(
                    "{field} window {slot:?} must start before it ends"
                )));
            }
        } else {
            parse_hhmm(slot, field)?;
        }
    }
    Ok(())
}

const WEEKDAY_NAMES: &[(&str, u8)] = &[
    ("mon", 0),
    ("monday", 0),
    ("tue", 1),
    ("tues", 1),
    ("tuesday", 1),
    ("wed", 2),
    ("wednesday", 2),
    ("thu", 3),
    ("thur", 3),
    ("thurs", 3),
    ("thursday", 3),
    ("fri", 4),
    ("friday", 4),
    ("sat", 5),
    ("saturday", 5),
    ("sun", 6),
    ("sunday", 6),
];

/// Parse one `destination_skip_days` entry into a weekday number (Mon=0..Sun=6).
///
/// # Errors
/// Returns [`DomainError::InvalidConfig`] for an unknown name or out-of-range number.
pub fn parse_skip_day(value: &SkipDayInput, field: &str) -> Result<u8, DomainError> {
    match value {
        SkipDayInput::Number(number) if (0..=6).contains(number) => Ok(*number as u8),
        SkipDayInput::Name(name) => {
            let key = name.trim().to_lowercase();
            WEEKDAY_NAMES
                .iter()
                .find(|(candidate, _)| *candidate == key)
                .map(|(_, number)| *number)
                .ok_or_else(|| invalid(format!("{field} has invalid weekday {name:?}")))
        }
        SkipDayInput::Number(_) => Err(invalid(format!(
            "{field} has invalid weekday (want 0=Mon..6=Sun)"
        ))),
    }
}

fn validate_destination_blocks(config: &Config) -> Result<(), DomainError> {
    let facebook = &config.destinations.facebook;
    if !(facebook.base_url.starts_with("http://") || facebook.base_url.starts_with("https://")) {
        return Err(invalid(
            "destinations.facebook.base_url must be an http(s) URL",
        ));
    }
    if facebook.auth_config_missing() {
        return Err(invalid(
            "destinations.facebook.api_version must not be empty",
        ));
    }
    if facebook.timeout_seconds <= 0.0 {
        return Err(invalid(
            "destinations.facebook.timeout_seconds must be positive",
        ));
    }
    let linkedin = &config.destinations.linkedin;
    if !(linkedin.base_url.starts_with("http://") || linkedin.base_url.starts_with("https://")) {
        return Err(invalid(
            "destinations.linkedin.base_url must be an http(s) URL",
        ));
    }
    if linkedin.timeout_seconds <= 0.0 {
        return Err(invalid(
            "destinations.linkedin.timeout_seconds must be positive",
        ));
    }
    if !matches!(
        linkedin.visibility.to_uppercase().as_str(),
        "PUBLIC" | "CONNECTIONS"
    ) {
        return Err(invalid(
            "destinations.linkedin.visibility must be PUBLIC or CONNECTIONS",
        ));
    }
    Ok(())
}

impl FacebookConfig {
    fn auth_config_missing(&self) -> bool {
        self.api_version.is_empty()
    }
}

/// The token for a destination: explicit > `SOCIAL_BOT_<NAME>_TOKEN` >
/// `SOCIAL_BOT_TOKEN` > `destinations.<name>.token` from credentials.
#[must_use]
pub fn resolve_token<F>(name: &str, config: &Config, explicit: Option<&str>, env: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let specific = env(&format!("SOCIAL_BOT_{}_TOKEN", name.to_uppercase()));
    let global = env(TOKEN_ENV);
    let from_explicit = explicit.map(str::to_string);
    let from_config = if name == "facebook" {
        Some(config.destinations.facebook.token.clone())
    } else {
        None
    };
    from_explicit
        .filter(|value| !value.trim().is_empty())
        .or_else(|| specific.filter(|value| !value.trim().is_empty()))
        .or_else(|| global.filter(|value| !value.trim().is_empty()))
        .or(from_config)
        .unwrap_or_default()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn defaults_validate() {
        Config::default()
            .validate()
            .expect("built-in defaults are valid");
    }

    #[test]
    fn a_source_must_be_https() {
        let mut config = Config::default();
        config.sources[0].url = "http://atento.vn/blog".into();
        assert!(config.validate().is_err());
    }

    #[test]
    fn post_slots_accept_fixed_and_windows() {
        let mut config = Config::default();
        config.publish.post_at = vec!["20:00".into(), "14:00-14:30".into()];
        config.validate().expect("valid slots");
        config.publish.post_at = vec!["20:00-19:00".into()];
        assert!(config.validate().is_err());
        config.publish.post_at = vec!["25:00".into()];
        assert!(config.validate().is_err());
    }

    #[test]
    fn skip_days_accept_names_and_numbers() {
        assert_eq!(parse_skip_day(&SkipDayInput::Number(0), "x").unwrap(), 0);
        assert_eq!(
            parse_skip_day(&SkipDayInput::Name("Sat".into()), "x").unwrap(),
            5
        );
        assert!(parse_skip_day(&SkipDayInput::Number(9), "x").is_err());
        assert!(parse_skip_day(&SkipDayInput::Name("funday".into()), "x").is_err());
    }

    #[test]
    fn token_precedence_is_explicit_then_specific_then_global_then_config() {
        let mut config = Config::default();
        config.destinations.facebook.token = "config".into();
        let env = |key: &str| match key {
            "SOCIAL_BOT_TOKEN" => Some("global".into()),
            "SOCIAL_BOT_FACEBOOK_TOKEN" => Some("specific".into()),
            _ => None,
        };
        assert_eq!(
            resolve_token("facebook", &config, Some("explicit"), env),
            "explicit"
        );
        let env = |key: &str| match key {
            "SOCIAL_BOT_TOKEN" => Some("global".into()),
            "SOCIAL_BOT_FACEBOOK_TOKEN" => Some("specific".into()),
            _ => None,
        };
        assert_eq!(resolve_token("facebook", &config, None, env), "specific");
        let env = |key: &str| match key {
            "SOCIAL_BOT_TOKEN" => Some("global".into()),
            _ => None,
        };
        assert_eq!(resolve_token("facebook", &config, None, env), "global");
        assert_eq!(resolve_token("facebook", &config, None, |_| None), "config");
    }
}
