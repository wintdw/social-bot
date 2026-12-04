//! Draft model, state machine and the posted-text rule. Persistence lives in
//! `social-bot-store`; nothing here talks to the network or the clock.

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use crate::DomainError;
use crate::caption::{LINK_LABEL, link_in_post};

/// A draft has been scanned but no caption has been written yet.
pub const EXTRACTED: &str = "extracted";
/// A human/operator caption has been saved.
pub const AI_DRAFT: &str = "ai_draft";
/// A human approved the draft; the scheduled poster may send it.
pub const APPROVED: &str = "approved";
/// Every target has a public post.
pub const POSTED: &str = "posted";
/// The draft was thrown away.
pub const REJECTED: &str = "rejected";

/// The draft lifecycle.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum State {
    /// Scanned, not written.
    #[default]
    Extracted,
    /// Caption written, awaiting a human.
    AiDraft,
    /// Human-approved, queued for posting.
    Approved,
    /// Sent publicly to every target.
    Posted,
    /// Thrown away.
    Rejected,
}

impl State {
    /// The lowercase wire form (`extracted`, `ai_draft`, ...).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Extracted => EXTRACTED,
            Self::AiDraft => AI_DRAFT,
            Self::Approved => APPROVED,
            Self::Posted => POSTED,
            Self::Rejected => REJECTED,
        }
    }

    /// States a draft can be published from (an explicit human click implies approval).
    #[must_use]
    pub const fn can_publish(self) -> bool {
        matches!(self, Self::AiDraft | Self::Approved)
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for State {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            EXTRACTED => Ok(Self::Extracted),
            AI_DRAFT => Ok(Self::AiDraft),
            APPROVED => Ok(Self::Approved),
            POSTED => Ok(Self::Posted),
            REJECTED => Ok(Self::Rejected),
            other => Err(DomainError::InvalidInput(format!(
                "unknown draft state {other:?}"
            ))),
        }
    }
}

/// How an attached clip publishes: a feed video or a Reel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum VideoMode {
    /// An ordinary video post in the page feed (the default).
    #[default]
    Post,
    /// The Reels tab; held to Meta's Reels limits.
    Reel,
}

impl VideoMode {
    /// The operator-facing noun for a placement (`Reel` / `video post`).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Post => "video post",
            Self::Reel => "Reel",
        }
    }

    /// The wire form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Post => "post",
            Self::Reel => "reel",
        }
    }
}

impl FromStr for VideoMode {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "post" => Ok(Self::Post),
            "reel" => Ok(Self::Reel),
            other => Err(DomainError::InvalidInput(format!(
                "unknown video mode {other:?}"
            ))),
        }
    }
}

/// An unknown or missing placement falls back to the default (a feed video),
/// so a hand-edited file can never publish somewhere unexpected.
fn de_video_mode<'de, D: Deserializer<'de>>(deserializer: D) -> Result<VideoMode, D::Error> {
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(match raw.as_deref() {
        Some("reel") => VideoMode::Reel,
        _ => VideoMode::Post,
    })
}

/// One destination's send record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PostRecord {
    /// The platform's post id.
    pub post_id: String,
    /// The public permalink, when the platform gives one.
    pub permalink: String,
    /// When the send was recorded.
    pub posted_at: String,
    /// An unpublished (admin-only) send.
    pub private: bool,
    /// Names this send in the publish audit log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_id: Option<String>,
}

/// An advisory AI-tell warning stored on a draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintWarning {
    /// Stable machine-readable code (`repeated-hook`, `hype`, ...).
    pub code: String,
    /// Human-readable advice.
    pub message: String,
}

/// One queued draft.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Draft {
    /// Stable id (a source slug or an idea slug).
    pub id: String,
    /// Source name, e.g. `atento-blog` or `atento-original`.
    pub source: String,
    /// The source article URL; empty for an original idea.
    pub url: String,
    /// The source item's own title.
    pub title: String,
    /// For an original idea, the system/theme it was drawn from.
    pub topic: String,
    /// A short excerpt from the source.
    pub excerpt: String,
    /// The image to post (`/images/<name>` or a remote cover).
    pub image: String,
    /// The source's own cover, kept so a replaced image can be restored.
    pub source_image: String,
    /// A locally stored video (`/videos/<name>`); empty on ordinary posts.
    pub video: String,
    /// Where the attached clip publishes.
    #[serde(deserialize_with = "de_video_mode")]
    pub video_mode: VideoMode,
    /// The source's publication date, as it arrived.
    pub published: String,
    /// Source language (`vi`, `en`, ...).
    pub lang: String,
    /// Lifecycle state.
    pub state: State,
    /// The caption written by the operator.
    pub caption: String,
    /// Closing hashtag block, one entry per tag (with or without `#`).
    pub hashtags: Vec<String>,
    /// An optional call to action.
    pub cta: String,
    /// An optional commentary line.
    pub commentary: String,
    /// Advisory lint from the last caption save.
    pub lint: Vec<LintWarning>,
    /// Target destinations for this draft.
    pub destinations: Vec<String>,
    /// Per-destination send records.
    pub posts: BTreeMap<String, PostRecord>,
    /// Manual position in the post queue; 0 = unset.
    pub queue_order: i64,
    /// When the draft was queued.
    pub created_at: String,
    /// When the draft last changed.
    pub updated_at: String,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            id: String::new(),
            source: String::new(),
            url: String::new(),
            title: String::new(),
            topic: String::new(),
            excerpt: String::new(),
            image: String::new(),
            source_image: String::new(),
            video: String::new(),
            video_mode: VideoMode::Post,
            published: String::new(),
            lang: String::new(),
            state: State::Extracted,
            caption: String::new(),
            hashtags: Vec::new(),
            cta: String::new(),
            commentary: String::new(),
            lint: Vec::new(),
            destinations: Vec::new(),
            posts: BTreeMap::new(),
            queue_order: 0,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }
}

/// The ISO timestamp a write records, with seconds precision and an offset.
#[must_use]
pub fn now_iso(now: &DateTime<Local>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// Parse an item timestamp into an aware datetime.
///
/// Sources date their items ISO 8601 or RFC 822, and some omit the date. A naive
/// timestamp is assumed UTC so every result is comparable.
#[must_use]
pub fn parse_when(value: &str) -> Option<DateTime<Utc>> {
    let mut text = value.trim().to_string();
    if text.is_empty() {
        return None;
    }
    // Python's `fromisoformat` accepts a colon-less numeric offset (`+0700`).
    if text.len() > 5 {
        let (head, tail) = text.split_at(text.len() - 5);
        let bytes = tail.as_bytes();
        if matches!(bytes[0], b'+' | b'-')
            && bytes[1..].iter().all(u8::is_ascii_digit)
            && head.ends_with(|ch: char| ch.is_ascii_digit())
        {
            text = format!("{head}{}:{}", &tail[..3], &tail[3..]);
        }
    }
    let text = text.as_str();
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.with_timezone(&Utc));
    }
    if let Ok(parsed) = DateTime::parse_from_rfc2822(text) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return Some(Utc.from_utc_datetime(&naive));
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Some(Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0)?));
    }
    None
}

impl Draft {
    /// Build a draft from a decoded JSON object, migrating pre-destinations
    /// records where the flat `post_id`/`permalink`/`posted_at` become the first
    /// destination's record.
    pub fn from_json_value(mut data: serde_json::Value) -> Result<Self, DomainError> {
        if let serde_json::Value::Object(map) = &mut data {
            if !map.contains_key("posts") {
                let post_id = map
                    .get("post_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let permalink = map
                    .get("permalink")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let posted_at = map
                    .get("posted_at")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if !(post_id.is_empty() && permalink.is_empty() && posted_at.is_empty()) {
                    let destination = map
                        .get("destinations")
                        .and_then(|v| v.as_array())
                        .and_then(|list| list.first())
                        .and_then(|v| v.as_str())
                        .unwrap_or("facebook")
                        .to_string();
                    let record = serde_json::json!({
                        "post_id": post_id,
                        "permalink": permalink,
                        "posted_at": posted_at,
                        "private": false,
                    });
                    map.insert("posts".into(), serde_json::json!({destination: record}));
                }
            }
        }
        serde_json::from_value(data)
            .map_err(|exc| DomainError::InvalidInput(format!("invalid draft: {exc}")))
    }

    /// The decoded JSON object for persistence.
    pub fn to_json_value(&self) -> Result<serde_json::Value, DomainError> {
        serde_json::to_value(self)
            .map_err(|exc| DomainError::InvalidInput(format!("cannot encode draft: {exc}")))
    }

    /// The body to publish: the caption, falling back to the source title.
    #[must_use]
    pub fn body(&self) -> &str {
        if self.caption.is_empty() {
            &self.title
        } else {
            &self.caption
        }
    }

    /// The exact posted text: body, source link, hashtag block.
    #[must_use]
    pub fn post_text(&self) -> String {
        compose_text(
            &link_in_post(self.body(), &self.url, LINK_LABEL),
            &self.hashtags,
        )
    }

    /// Approve a written draft for posting.
    ///
    /// # Errors
    /// Returns [`DomainError::InvalidTransition`] when the draft is not
    /// `ai_draft` or `approved`.
    pub fn approve(&mut self, now: &DateTime<Local>) -> Result<(), DomainError> {
        if !self.state.can_publish() {
            return Err(self.invalid("be approved"));
        }
        self.state = State::Approved;
        self.touch(now);
        Ok(())
    }

    /// Pull an approved draft back out of the queue, dropping its manual rank.
    ///
    /// # Errors
    /// Returns [`DomainError::InvalidTransition`] when the draft is not approved
    /// or has already been posted publicly.
    pub fn unapprove(&mut self, now: &DateTime<Local>) -> Result<(), DomainError> {
        if self.state != State::Approved {
            return Err(self.invalid("be un-approved"));
        }
        if !self.posted_destinations().is_empty() {
            return Err(self.invalid("be un-approved"));
        }
        self.state = State::AiDraft;
        self.queue_order = 0;
        self.touch(now);
        Ok(())
    }

    /// Throw the draft away.
    pub fn reject(&mut self, now: &DateTime<Local>) {
        self.state = State::Rejected;
        self.touch(now);
    }

    /// Record the result of a send to one destination.
    pub fn record_post(
        &mut self,
        destination: &str,
        post_id: &str,
        permalink: &str,
        private: bool,
        audit_id: Option<&str>,
        now: &DateTime<Local>,
    ) {
        let record = PostRecord {
            post_id: post_id.to_string(),
            permalink: permalink.to_string(),
            posted_at: now_iso(now),
            private,
            audit_id: audit_id.map(str::to_string),
        };
        self.posts.insert(destination.to_string(), record);
        self.touch(now);
    }

    /// Record a send; flip to `posted` once every target has a public post.
    pub fn mark_posted(
        &mut self,
        destination: &str,
        post_id: &str,
        permalink: &str,
        private: bool,
        audit_id: Option<&str>,
        now: &DateTime<Local>,
    ) {
        self.record_post(destination, post_id, permalink, private, audit_id, now);
        if !private && self.is_fully_posted() {
            self.state = State::Posted;
        }
    }

    /// Destinations with a public post record.
    #[must_use]
    pub fn posted_destinations(&self) -> Vec<String> {
        self.posts
            .iter()
            .filter(|(_, record)| !record.private)
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Target destinations that still have no public post.
    #[must_use]
    pub fn pending_destinations(&self) -> Vec<String> {
        let done = self.posted_destinations();
        self.destinations
            .iter()
            .filter(|name| !done.contains(name))
            .cloned()
            .collect()
    }

    /// True when every target destination has a public post.
    #[must_use]
    pub fn is_fully_posted(&self) -> bool {
        !self.destinations.is_empty() && self.pending_destinations().is_empty()
    }

    fn first_public_post(&self, field: fn(&PostRecord) -> &String) -> String {
        let mut public = self.posted_destinations();
        if public.is_empty() {
            return String::new();
        }
        if let Some(index) = public.iter().position(|name| name == "facebook") {
            public.swap(0, index);
        }
        self.posts
            .get(&public[0])
            .map(field)
            .cloned()
            .unwrap_or_default()
    }

    /// The primary (Facebook-preferred) public post id.
    #[must_use]
    pub fn post_id(&self) -> String {
        self.first_public_post(|record| &record.post_id)
    }

    /// The primary public permalink.
    #[must_use]
    pub fn permalink(&self) -> String {
        self.first_public_post(|record| &record.permalink)
    }

    /// The primary public post time.
    #[must_use]
    pub fn posted_at(&self) -> String {
        self.first_public_post(|record| &record.posted_at)
    }

    /// The manual queue position as a safe non-negative int (0 = unset).
    #[must_use]
    pub fn rank(&self) -> i64 {
        self.queue_order.max(0)
    }

    fn touch(&mut self, now: &DateTime<Local>) {
        self.updated_at = now_iso(now);
    }

    fn invalid(&self, action: &str) -> DomainError {
        DomainError::InvalidTransition {
            id: self.id.clone(),
            state: self.state.to_string(),
            action: action.to_string(),
        }
    }
}

/// The posted text: `body`, then the hashtag block (when there is one).
#[must_use]
pub fn compose_text(body: &str, hashtags: &[String]) -> String {
    let tags = hashtags
        .iter()
        .filter(|tag| !tag.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    if tags.is_empty() {
        body.to_string()
    } else if body.is_empty() {
        tags
    } else {
        format!("{body}\n\n{tags}")
    }
}

/// Find a draft by id.
#[must_use]
pub fn find<'a>(drafts: &'a [Draft], draft_id: &str) -> Option<&'a Draft> {
    drafts.iter().find(|draft| draft.id == draft_id)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::assert_is_empty)]

    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, 4, 10, 0, 0)
            .single()
            .expect("valid local time")
    }

    #[test]
    fn draft_moves_extracted_to_approved() {
        let mut draft = Draft {
            id: "x".into(),
            caption: "Hook".into(),
            ..Draft::default()
        };
        assert!(draft.approve(&now()).is_err());
        draft.state = State::AiDraft;
        draft.approve(&now()).expect("ai_draft approves");
        assert_eq!(draft.state, State::Approved);
    }

    #[test]
    fn unapprove_drops_the_rank_and_returns_to_ai_draft() {
        let mut draft = Draft {
            id: "x".into(),
            state: State::Approved,
            queue_order: 3,
            destinations: vec!["facebook".into()],
            ..Draft::default()
        };
        draft.unapprove(&now()).expect("approved un-approves");
        assert_eq!(draft.state, State::AiDraft);
        assert_eq!(draft.queue_order, 0);
    }

    #[test]
    fn public_post_cannot_be_un_approved() {
        let mut draft = Draft {
            id: "x".into(),
            state: State::Approved,
            destinations: vec!["facebook".into()],
            ..Draft::default()
        };
        draft.record_post("facebook", "1", "p", false, None, &now());
        assert!(draft.unapprove(&now()).is_err());
    }

    #[test]
    fn private_post_leaves_the_draft_unposted() {
        let mut draft = Draft {
            id: "x".into(),
            destinations: vec!["facebook".into()],
            ..Draft::default()
        };
        draft.mark_posted("facebook", "1", "", true, None, &now());
        assert_eq!(draft.state, State::Extracted);
        assert!(draft.posted_destinations().is_empty());
        assert_eq!(draft.pending_destinations(), vec!["facebook"]);
    }

    #[test]
    fn posted_once_every_target_has_a_public_post() {
        let mut draft = Draft {
            id: "x".into(),
            destinations: vec!["facebook".into(), "linkedin".into()],
            ..Draft::default()
        };
        draft.mark_posted("facebook", "1", "p1", false, None, &now());
        assert_eq!(draft.state, State::Extracted);
        draft.mark_posted("linkedin", "2", "", false, None, &now());
        assert_eq!(draft.state, State::Posted);
        assert!(draft.is_fully_posted());
    }

    #[test]
    fn flat_post_access_prefers_facebook() {
        let mut draft = Draft {
            id: "x".into(),
            destinations: vec!["linkedin".into(), "facebook".into()],
            ..Draft::default()
        };
        draft.record_post("linkedin", "li", "li-p", false, None, &now());
        draft.record_post("facebook", "fb", "fb-p", false, None, &now());
        assert_eq!(draft.post_id(), "fb");
        assert_eq!(draft.permalink(), "fb-p");
    }

    #[test]
    fn post_text_is_caption_link_then_hashtags() {
        let draft = Draft {
            caption: "Thân bài.\n\nĐọc bài gốc tại comment.".into(),
            url: "https://x.test/p".into(),
            hashtags: vec!["#a".into(), "#b".into()],
            ..Draft::default()
        };
        assert_eq!(
            draft.post_text(),
            "Thân bài.\n\nBài gốc: https://x.test/p\n\n#a #b"
        );
    }

    #[test]
    fn legacy_flat_post_fields_migrate_under_the_first_destination() {
        let value = serde_json::json!({
            "id": "x",
            "destinations": ["facebook"],
            "post_id": "1_2",
            "permalink": "https://fb.test/1_2",
            "posted_at": "2026-01-01T00:00:00+00:00"
        });
        let draft = Draft::from_json_value(value).expect("legacy value decodes");
        assert_eq!(draft.posts["facebook"].post_id, "1_2");
        assert_eq!(
            draft.posts["facebook"].posted_at,
            "2026-01-01T00:00:00+00:00"
        );
    }

    #[test]
    fn unknown_video_mode_falls_back_to_a_feed_video() {
        let value = serde_json::json!({"id": "x", "video_mode": "sideways"});
        let draft = Draft::from_json_value(value).expect("fallback decodes");
        assert_eq!(draft.video_mode, VideoMode::Post);
    }

    #[test]
    fn parse_when_reads_iso_and_rfc822() {
        assert!(parse_when("2026-01-02T03:04:05Z").is_some());
        assert!(parse_when("2026-01-02T03:04:05+0700").is_some());
        assert!(parse_when("Fri, 02 Jan 2026 03:04:05 +0000").is_some());
        assert!(parse_when("2026-01-02").is_some());
        assert!(parse_when("").is_none());
    }

    #[test]
    fn now_iso_has_seconds_and_an_offset() {
        let text = now_iso(&now());
        assert_eq!(text.len(), 25, "{text}");
        assert!(text.contains('T'));
    }

    #[test]
    fn compose_text_omits_the_block_without_tags() {
        assert_eq!(compose_text("body", &[]), "body");
        assert_eq!(compose_text("", &["#a".into()]), "#a");
    }
}
