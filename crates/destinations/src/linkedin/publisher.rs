//! The linkin-bot gateway publisher.
//!
//! linkin-bot (a separate sibling service) owns the `LinkedIn` session and is
//! the only thing that talks to `LinkedIn`. This adapter holds no token: it
//! makes one HTTP call to the gateway's `POST /post`, which posts as the
//! connected member.
//!
//! A draft with an image uploads the bytes here (the same media store the
//! Facebook publisher uses) and hands them to the gateway as base64; the gateway
//! runs `LinkedIn`'s image flow and attaches the result as media.
//!
//! A draft with a source URL carries it **in the post body**: `Draft::post_text`
//! closes the caption with the link itself, so nothing is commented.

use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{Map, Value};
use social_bot_domain::config::Config;
use social_bot_domain::drafts::Draft;
use social_bot_store::Paths;
use social_bot_store::media;

use crate::DestinationError;
use crate::base::{DirectPost, PublishResult, Publisher};

/// `LinkedIn`'s post-body cap, in characters.
const MAX_TEXT_CHARS: usize = 3000;

/// The visibility used when the config leaves it empty.
const DEFAULT_VISIBILITY: &str = "PUBLIC";

/// A JSON scalar as Python's `str()` would render it.
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => (if *flag { "True" } else { "False" }).to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

/// Python-style truthiness.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Publishes drafts to `LinkedIn` through the sibling linkin-bot gateway.
#[derive(Debug, Clone)]
pub struct LinkedInPublisher {
    /// The resolved configuration.
    pub config: Config,
    /// Where stored media lives; the configured dirs resolve relative to this
    /// root. Empty means "relative to the process working directory", which is
    /// how the Python adapter resolved them.
    pub paths: Paths,
}

impl LinkedInPublisher {
    /// Build a publisher from config.
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            paths: Paths::new(""),
        }
    }

    /// Resolve stored media against an explicit project root.
    #[must_use]
    pub fn with_paths(mut self, paths: Paths) -> Self {
        self.paths = paths;
        self
    }

    /// The gateway base URL.
    #[must_use]
    pub fn base_url(&self) -> String {
        self.config
            .destinations
            .linkedin
            .base_url
            .trim_end_matches('/')
            .to_string()
    }

    /// The configured visibility (`PUBLIC` when unset).
    #[must_use]
    pub fn visibility(&self) -> String {
        // Python: `str(cfg.get("visibility") or "PUBLIC").upper()`.
        let visibility = &self.config.destinations.linkedin.visibility;
        if visibility.is_empty() {
            DEFAULT_VISIBILITY.to_string()
        } else {
            visibility.to_uppercase()
        }
    }

    /// The gateway timeout.
    #[must_use]
    pub fn timeout(&self) -> f64 {
        self.config.destinations.linkedin.timeout_seconds
    }

    /// The posted text, after the local refusals.
    ///
    /// Video is Facebook-only, an empty draft has nothing to send, and an
    /// over-long body is a caption fix on `/review`, not a gateway 502 that
    /// reads like a retryable outage.
    fn checked_text(draft: &Draft) -> Result<String, DestinationError> {
        if !draft.video.is_empty() {
            return Err(DestinationError::refused(
                "linkedin",
                "video posts are Facebook-only",
            ));
        }
        let text = draft.post_text();
        if text.trim().is_empty() && draft.image.is_empty() {
            return Err(DestinationError::refused(
                "linkedin",
                "draft has no caption or image to post",
            ));
        }
        let length = text.chars().count();
        if length > MAX_TEXT_CHARS {
            return Err(DestinationError::refused(
                "linkedin",
                format!(
                    "post text is {length} chars (LinkedIn max {MAX_TEXT_CHARS}); \
                     trim at least {} from the caption",
                    length - MAX_TEXT_CHARS
                ),
            ));
        }
        Ok(text)
    }

    /// The gateway's `POST /post` JSON body.
    fn payload(text: &str, visibility: &str, image: Option<&media::Media>) -> Value {
        let mut payload = Map::new();
        payload.insert("text".to_string(), Value::String(text.to_string()));
        payload.insert(
            "visibility".to_string(),
            Value::String(visibility.to_string()),
        );
        if let Some(image) = image {
            payload.insert(
                "image_base64".to_string(),
                Value::String(base64::engine::general_purpose::STANDARD.encode(&image.bytes)),
            );
            payload.insert(
                "image_content_type".to_string(),
                Value::String(image.content_type.clone()),
            );
        }
        Value::Object(payload)
    }

    /// The send outcome a gateway body describes.
    ///
    /// A gateway that still reports a comment outcome adds nothing: the link
    /// rides the post text, so a send is exactly what the gateway says it is.
    fn result_from_body(body: &Value) -> Result<PublishResult, DestinationError> {
        let ok = body.get("ok").is_some_and(truthy);
        if !ok {
            let detail = body.get("error").cloned().unwrap_or(Value::Null);
            return Err(DestinationError::api(
                "linkedin",
                format!("gateway rejected the post: {}", python_str(&detail)),
                None,
            ));
        }
        let text_at = |key: &str| {
            body.get(key)
                .filter(|value| truthy(value))
                .map(python_str)
                .unwrap_or_default()
        };
        Ok(PublishResult {
            destination: "linkedin".to_string(),
            post_id: text_at("post_urn"),
            permalink: text_at("permalink"),
            private: false,
        })
    }

    /// Read the image bytes the gateway will attach.
    async fn load_image(&self, draft: &Draft) -> Result<Option<media::Media>, DestinationError> {
        if draft.image.is_empty() {
            return Ok(None);
        }
        let timeout = Duration::from_secs_f64(media::DOWNLOAD_TIMEOUT_SECONDS);
        let loaded = media::load(&self.paths, &self.config, &draft.image, timeout)
            .await
            .map_err(|error| DestinationError::Media {
                destination: "linkedin",
                message: error.to_string(),
            })?;
        Ok(Some(loaded))
    }
}

#[async_trait]
impl Publisher for LinkedInPublisher {
    fn name(&self) -> &'static str {
        "linkedin"
    }

    fn label(&self) -> &'static str {
        "LinkedIn"
    }

    fn supports_private(&self) -> bool {
        false
    }

    fn max_text_chars(&self) -> usize {
        MAX_TEXT_CHARS
    }

    fn configured(&self) -> bool {
        !self.base_url().is_empty()
    }

    fn describe(&self, _draft: &Draft) -> String {
        format!("POST {}/post", self.base_url())
    }

    async fn publish(&self, draft: &Draft) -> Result<PublishResult, DestinationError> {
        let text = Self::checked_text(draft)?;
        let image = self.load_image(draft).await?;
        let payload = Self::payload(&text, &self.visibility(), image.as_ref());
        let timeout = self.timeout();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs_f64(timeout))
            .build()
            .map_err(|error| {
                DestinationError::transport("linkedin", format!("cannot build the client: {error}"))
            })?;
        let response = client
            .post(format!("{}/post", self.base_url()))
            .json(&payload)
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    // The gateway may have posted before the read timed out; the
                    // draft is not marked posted, so check LinkedIn before retrying.
                    DestinationError::transport(
                        "linkedin",
                        format!(
                            "gateway did not respond within {timeout:?}s; the post may \
                             still have gone out, so check LinkedIn before retrying"
                        ),
                    )
                } else {
                    DestinationError::transport(
                        "linkedin",
                        format!("cannot reach the gateway: {error}"),
                    )
                }
            })?;
        let status = response.status();
        let raw = response.bytes().await.map_err(|error| {
            DestinationError::transport("linkedin", format!("cannot reach the gateway: {error}"))
        })?;
        if !status.is_success() {
            let detail = String::from_utf8_lossy(&raw);
            return Err(DestinationError::transport(
                "linkedin",
                format!("gateway returned HTTP {}: {detail}", status.as_u16()),
            ));
        }
        let body: Value =
            serde_json::from_str(&String::from_utf8_lossy(&raw)).map_err(|error| {
                DestinationError::transport(
                    "linkedin",
                    format!("cannot reach the gateway: {error}"),
                )
            })?;
        Self::result_from_body(&body)
    }

    async fn delete_post(&self, _post_id: &str) -> Result<(), DestinationError> {
        Err(DestinationError::Unsupported {
            destination: "linkedin",
            feature: "delete",
        })
    }

    async fn describe_direct(
        &self,
        _request: &DirectPost,
    ) -> Result<serde_json::Value, DestinationError> {
        Err(DestinationError::Unsupported {
            destination: "linkedin",
            feature: "direct post",
        })
    }

    async fn direct_post(
        &self,
        _request: &DirectPost,
    ) -> Result<serde_json::Value, DestinationError> {
        Err(DestinationError::Unsupported {
            destination: "linkedin",
            feature: "direct post",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config::default()
    }

    #[test]
    fn an_empty_visibility_defaults_to_public() {
        let mut config = config();
        config.destinations.linkedin.visibility = String::new();
        assert_eq!(LinkedInPublisher::new(config).visibility(), "PUBLIC");
    }

    fn publisher() -> LinkedInPublisher {
        let mut config = config();
        config.destinations.linkedin.base_url = "http://host.docker.internal:8082".into();
        LinkedInPublisher::new(config)
    }

    fn draft() -> Draft {
        Draft {
            id: "p".into(),
            title: "Title".into(),
            url: "https://atento.vn/blog/p".into(),
            ..Draft::default()
        }
    }

    /// The error message of a refusal, or a panic naming the unexpected success.
    fn refusal(draft: &Draft) -> String {
        match LinkedInPublisher::checked_text(draft) {
            Err(error) => error.to_string(),
            Ok(text) => panic!("expected a refusal, got {text:?}"),
        }
    }

    fn image() -> media::Media {
        media::Media {
            bytes: b"IMGDATA".to_vec(),
            filename: "x.jpg".into(),
            content_type: "image/jpeg".into(),
        }
    }

    // Ported from tests/test_publishers.py::TestLinkedInPublisher.
    #[test]
    fn describe_and_configured() {
        let publisher = publisher();
        assert_eq!(
            publisher.describe(&draft()),
            "POST http://host.docker.internal:8082/post"
        );
        assert!(publisher.configured());
    }

    #[test]
    fn refuses_a_video_draft() {
        let mut draft = draft();
        draft.video = "/videos/p.mp4".into();
        draft.caption = "Caption".into();
        let message = refusal(&draft);
        assert!(message.contains("Facebook-only"), "{message}");
    }

    #[test]
    fn refuses_a_body_over_the_linkedin_limit_before_the_gateway() {
        let mut draft = draft();
        draft.caption = "x".repeat(MAX_TEXT_CHARS - 10);
        assert!(draft.post_text().chars().count() > MAX_TEXT_CHARS);
        let message = refusal(&draft);
        assert!(message.contains("LinkedIn max 3000"), "{message}");
    }

    #[test]
    fn a_body_exactly_at_the_limit_still_posts() {
        let mut draft = draft();
        let overhead = "\n\nBài gốc: ".chars().count() + draft.url.chars().count();
        draft.caption = "x".repeat(MAX_TEXT_CHARS - overhead);
        assert_eq!(draft.post_text().chars().count(), MAX_TEXT_CHARS);
        assert!(LinkedInPublisher::checked_text(&draft).is_ok());
    }

    #[test]
    fn publish_posts_caption_to_gateway() {
        let mut draft = draft();
        draft.caption = "Hello".into();
        draft.hashtags = vec!["#a".into()];
        let payload = LinkedInPublisher::payload(&draft.post_text(), "PUBLIC", None);
        assert_eq!(
            payload,
            serde_json::json!({
                "text": "Hello\n\nBài gốc: https://atento.vn/blog/p\n\n#a",
                "visibility": "PUBLIC",
            })
        );
    }

    #[test]
    fn publish_without_image_omits_image_fields() {
        let mut draft = draft();
        draft.caption = "Hello".into();
        let payload = LinkedInPublisher::payload(&draft.post_text(), "PUBLIC", None);
        assert_eq!(payload.as_object().map_or(0, Map::len), 2);
        assert!(payload.get("image_base64").is_none());
        assert!(payload.get("image_content_type").is_none());
    }

    #[test]
    fn publish_sends_image_bytes_as_base64() {
        let mut draft = draft();
        draft.caption = "Hello".into();
        draft.image = "https://img/x.jpg".into();
        let media = image();
        let payload = LinkedInPublisher::payload(&draft.post_text(), "PUBLIC", Some(&media));
        assert_eq!(
            payload["text"],
            serde_json::json!("Hello\n\nBài gốc: https://atento.vn/blog/p")
        );
        assert_eq!(
            payload["image_content_type"],
            serde_json::json!("image/jpeg")
        );
        assert_eq!(payload["image_base64"], serde_json::json!("SU1HREFUQQ=="));
    }

    #[test]
    fn the_source_link_rides_in_the_post_text() {
        let mut draft = draft();
        draft.caption = "Hello\n\nĐọc bài gốc đầy đủ tại comment.".into();
        let payload = LinkedInPublisher::payload(&draft.post_text(), "PUBLIC", None);
        assert_eq!(
            payload["text"],
            serde_json::json!("Hello\n\nBài gốc: https://atento.vn/blog/p")
        );

        let idea = Draft {
            caption: "Original idea".into(),
            ..Draft::default()
        };
        let payload = LinkedInPublisher::payload(&idea.post_text(), "PUBLIC", None);
        assert_eq!(payload["text"], serde_json::json!("Original idea"));
    }

    #[test]
    fn a_gateway_comment_report_is_ignored() {
        let body = serde_json::json!({
            "ok": true,
            "post_urn": "urn:li:share:1",
            "permalink": "https://x/1",
            "commented": false,
            "comment_error": "no comment box in the new post's card",
        });
        let expected = PublishResult {
            destination: "linkedin".into(),
            post_id: "urn:li:share:1".into(),
            permalink: "https://x/1".into(),
            private: false,
        };
        match LinkedInPublisher::result_from_body(&body) {
            Ok(result) => assert_eq!(result, expected),
            Err(error) => panic!("expected the send, got {error}"),
        }
    }

    #[test]
    fn an_ok_false_body_is_a_publisher_error() {
        let body = serde_json::json!({"ok": false, "error": "session dead"});
        let error = LinkedInPublisher::result_from_body(&body).err();
        let message = error.map(|error| error.to_string()).unwrap_or_default();
        assert!(message.contains("session dead"), "{message}");
    }

    #[test]
    fn image_only_draft_can_publish() {
        let draft = Draft {
            title: String::new(),
            caption: String::new(),
            image: "https://img/x.jpg".into(),
            ..Draft::default()
        };
        assert!(LinkedInPublisher::checked_text(&draft).is_ok());
    }

    #[test]
    fn a_draft_with_neither_text_nor_image_is_refused() {
        let draft = Draft::default();
        let message = refusal(&draft);
        assert!(message.contains("no caption or image"), "{message}");
    }

    #[test]
    fn delete_is_unsupported() {
        assert!(!publisher().supports_delete());
    }
}
