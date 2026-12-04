//! A platform-neutral feed item and the Graph date format it arrives in.

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[expect(
    clippy::expect_used,
    reason = "a literal regex is checked by the test suite"
)]
static OFFSET_NO_COLON_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.{19})([+-]\d{2})(\d{2})$").expect("static Graph offset regex")
});

/// One post from an account's own feed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedItem {
    /// The platform post id.
    pub id: String,
    /// Creation time, when parseable.
    pub created: Option<DateTime<Utc>>,
    /// The post message.
    pub message: String,
    /// The story fallback (`X added a photo`).
    pub story: String,
    /// `status_type` (the deprecated `type` field is never requested).
    pub status_type: String,
    /// The public permalink.
    pub permalink_url: String,
    /// The author's display name.
    pub from_name: String,
    /// The post's own picture.
    pub image: String,
}

impl FeedItem {
    /// The human-readable body: message, falling back to story text.
    #[must_use]
    pub fn text(&self) -> &str {
        if self.message.is_empty() {
            &self.story
        } else {
            &self.message
        }
    }
}

/// Parse a Graph API `created_time`, which uses a colon-less offset (`+0000`).
#[must_use]
pub fn parse_fb_datetime(text: Option<&str>) -> Option<DateTime<Utc>> {
    let mut value = text?.to_string();
    if OFFSET_NO_COLON_RE.is_match(&value) {
        value = OFFSET_NO_COLON_RE.replace(&value, "$1$2:$3").into_owned();
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(&value) {
        return Some(parsed.with_timezone(&Utc));
    }
    NaiveDateTime::parse_from_str(&value, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .map(|naive| Utc.from_utc_datetime(&naive))
}

/// Parse a Graph timestamp into a fixed-offset datetime, keeping the original offset.
#[must_use]
pub fn parse_fb_fixed(text: Option<&str>) -> Option<DateTime<FixedOffset>> {
    let mut value = text?.to_string();
    if OFFSET_NO_COLON_RE.is_match(&value) {
        value = OFFSET_NO_COLON_RE.replace(&value, "$1$2:$3").into_owned();
    }
    DateTime::parse_from_rfc3339(&value).ok()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn graph_dates_without_a_colon_parse() {
        let parsed = parse_fb_datetime(Some("2026-10-13T20:12:00+0000")).expect("Graph date");
        assert_eq!(
            parsed.format("%Y-%m-%d %H:%M").to_string(),
            "2026-10-13 20:12"
        );
    }

    #[test]
    fn a_z_suffix_is_accepted() {
        assert!(parse_fb_datetime(Some("2026-10-13T20:12:00Z")).is_some());
    }

    #[test]
    fn an_empty_or_bad_date_is_none() {
        assert!(parse_fb_datetime(None).is_none());
        assert!(parse_fb_datetime(Some("not a date")).is_none());
    }
}
