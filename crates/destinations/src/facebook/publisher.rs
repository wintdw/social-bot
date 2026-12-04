//! The Facebook page publisher.
//!
//! A draft with a video publishes to one of two placements, chosen per post
//! (`Draft.video_mode`): a Reel through `/{page}/video_reels` or an ordinary
//! video post through `/{page}/videos`. A draft with an image is a photo post,
//! and the image is uploaded as bytes — Graph is never handed a URL to fetch.
//!
//! The caption is [`Draft::post_text`]: the operator's text, closed with the
//! source link and then the hashtags. Nothing is commented afterwards.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use social_bot_domain::config::Config;
use social_bot_domain::drafts::{Draft, VideoMode};
use social_bot_store::{Paths, media};

use crate::DestinationError;
use crate::base::{DirectPost, PublishResult, Publisher};
use crate::facebook::api::{ApiError, GraphApi};

/// Reels uploads go to a separate host, not the Graph API base.
const RUPLOAD_BASE: &str = "https://rupload.facebook.com";

/// Form fields for a raw `post` command, in order.
type DirectFields = Vec<(&'static str, String)>;

/// The Graph calls the publisher needs, so tests can stand in for the network.
#[async_trait]
trait PublisherGraph: std::fmt::Debug + Send + Sync {
    /// Create a status (or link) post in the page feed.
    async fn create_post(
        &self,
        page_id: &str,
        message: &str,
        link: Option<&str>,
        published: bool,
    ) -> Result<serde_json::Value, ApiError>;
    /// Upload image bytes as a multipart `source` part.
    async fn create_photo_post(
        &self,
        page_id: &str,
        caption: &str,
        image: &media::Media,
        published: bool,
    ) -> Result<serde_json::Value, ApiError>;
    /// Upload clip bytes as an ordinary feed video.
    async fn create_video_post(
        &self,
        page_id: &str,
        description: &str,
        data: &[u8],
        filename: &str,
        content_type: &str,
        published: bool,
    ) -> Result<serde_json::Value, ApiError>;
    /// Open a Reels upload session.
    async fn start_reel_upload(&self, page_id: &str) -> Result<serde_json::Value, ApiError>;
    /// Send the clip bytes to `rupload.facebook.com`.
    async fn upload_reel(
        &self,
        video_id: &str,
        data: &[u8],
        upload_url: &str,
    ) -> Result<serde_json::Value, ApiError>;
    /// Close a Reels session, publishing it or leaving it a draft.
    async fn finish_reel(
        &self,
        page_id: &str,
        video_id: &str,
        description: &str,
        state: &str,
    ) -> Result<serde_json::Value, ApiError>;
    /// Delete an object.
    async fn delete(&self, post_id: &str) -> Result<serde_json::Value, ApiError>;
}

#[async_trait]
impl PublisherGraph for GraphApi {
    async fn create_post(
        &self,
        page_id: &str,
        message: &str,
        link: Option<&str>,
        published: bool,
    ) -> Result<serde_json::Value, ApiError> {
        let mut fields: Vec<(&str, String)> = vec![("message", message.to_string())];
        if let Some(link) = link.filter(|link| !link.is_empty()) {
            fields.push(("link", link.to_string()));
        }
        if !published {
            fields.push(("published", "false".to_string()));
        }
        self.post_form(&format!("{page_id}/feed"), &fields).await
    }

    async fn create_photo_post(
        &self,
        page_id: &str,
        caption: &str,
        image: &media::Media,
        published: bool,
    ) -> Result<serde_json::Value, ApiError> {
        let mut fields: Vec<(&str, String)> = Vec::new();
        if !caption.is_empty() {
            fields.push(("caption", caption.to_string()));
        }
        if !published {
            fields.push(("published", "false".to_string()));
        }
        self.post_multipart(
            &format!("{page_id}/photos"),
            &fields,
            "source",
            &image.filename,
            &image.content_type,
            image.bytes.clone(),
        )
        .await
    }

    async fn create_video_post(
        &self,
        page_id: &str,
        description: &str,
        data: &[u8],
        filename: &str,
        content_type: &str,
        published: bool,
    ) -> Result<serde_json::Value, ApiError> {
        let mut fields: Vec<(&str, String)> = Vec::new();
        if !description.is_empty() {
            fields.push(("description", description.to_string()));
        }
        if !published {
            fields.push(("published", "false".to_string()));
        }
        self.post_multipart(
            &format!("{page_id}/videos"),
            &fields,
            "source",
            filename,
            content_type,
            data.to_vec(),
        )
        .await
    }

    async fn start_reel_upload(&self, page_id: &str) -> Result<serde_json::Value, ApiError> {
        self.post_form(
            &format!("{page_id}/video_reels"),
            &[("upload_phase", "start".to_string())],
        )
        .await
    }

    async fn upload_reel(
        &self,
        video_id: &str,
        data: &[u8],
        upload_url: &str,
    ) -> Result<serde_json::Value, ApiError> {
        // `GraphApi` has no raw-bytes upload primitive yet (see PORTING notes in
        // the agent report); the session's own `upload_url` is honoured.
        let url = if upload_url.is_empty() {
            format!(
                "{RUPLOAD_BASE}/video-upload/{}/{video_id}",
                self.api_version
            )
        } else {
            upload_url.to_string()
        };
        let timeout = self.timeout_seconds.max(media::UPLOAD_TIMEOUT_SECONDS);
        let response = self
            .client
            .post(url)
            .header("Authorization", format!("OAuth {}", self.token))
            .header("offset", "0")
            .header("file_size", data.len().to_string())
            .header("Content-Type", "application/octet-stream")
            .header("Accept", "application/json")
            .timeout(Duration::from_secs_f64(timeout))
            .body(data.to_vec())
            .send()
            .await
            .map_err(|error| ApiError {
                message: format!("network error: {error}"),
                code: None,
                kind: String::new(),
            })?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(|error| ApiError {
            message: format!("network error: {error}"),
            code: None,
            kind: String::new(),
        })?;
        let payload: serde_json::Value = serde_json::from_str(&text).map_err(|_| ApiError {
            message: format!("non-JSON response (HTTP {status})"),
            code: None,
            kind: String::new(),
        })?;
        if payload.get("error").is_some() || status >= 400 {
            return Err(ApiError::from_payload(&payload, status));
        }
        Ok(payload)
    }

    async fn finish_reel(
        &self,
        page_id: &str,
        video_id: &str,
        description: &str,
        state: &str,
    ) -> Result<serde_json::Value, ApiError> {
        let mut fields: Vec<(&str, String)> = vec![
            ("upload_phase", "finish".to_string()),
            ("video_id", video_id.to_string()),
            ("video_state", state.to_string()),
        ];
        if !description.is_empty() {
            fields.push(("description", description.to_string()));
        }
        self.post_form(&format!("{page_id}/video_reels"), &fields)
            .await
    }

    async fn delete(&self, post_id: &str) -> Result<serde_json::Value, ApiError> {
        GraphApi::delete(self, post_id).await
    }
}

/// The image and clip bytes a draft points at.
#[async_trait]
trait MediaSource: std::fmt::Debug + Send + Sync {
    /// The bytes, filename and content type of a draft image.
    async fn image(&self, url: &str) -> Result<media::Media, media::MediaError>;
    /// The bytes and filename of an attached local clip.
    fn video(&self, url: &str) -> Result<(Vec<u8>, String), media::MediaError>;
}

/// The local media store, with the paths and config it needs.
#[derive(Debug, Clone)]
struct StoreMedia {
    paths: Paths,
    config: Config,
}

#[async_trait]
impl MediaSource for StoreMedia {
    async fn image(&self, url: &str) -> Result<media::Media, media::MediaError> {
        media::load(
            &self.paths,
            &self.config,
            url,
            Duration::from_secs_f64(media::DOWNLOAD_TIMEOUT_SECONDS),
        )
        .await
    }

    fn video(&self, url: &str) -> Result<(Vec<u8>, String), media::MediaError> {
        media::load_video(&self.paths, &self.config, url)
    }
}

/// Publishes drafts to a Facebook Page through the Graph API.
#[derive(Debug, Clone)]
pub struct FacebookPublisher {
    /// Data paths (media store).
    pub paths: Paths,
    /// The resolved configuration.
    pub config: Config,
    /// The Page token.
    pub token: String,
    /// The Graph client.
    pub api: GraphApi,
    /// The Graph operations, replaceable in tests.
    graph: Arc<dyn PublisherGraph>,
    /// The media store, replaceable in tests.
    media: Arc<dyn MediaSource>,
}

impl FacebookPublisher {
    /// Build a publisher from config and an optional explicit token.
    #[must_use]
    pub fn new(paths: Paths, config: Config, token: Option<&str>) -> Self {
        let api = GraphApi::from_config(&config, token);
        let token = api.token.clone();
        let graph: Arc<dyn PublisherGraph> = Arc::new(api.clone());
        let media = Arc::new(StoreMedia {
            paths: paths.clone(),
            config: config.clone(),
        });
        Self {
            paths,
            config,
            token,
            api,
            graph,
            media,
        }
    }

    #[cfg(test)]
    fn with_media(
        config: Config,
        graph: Arc<dyn PublisherGraph>,
        media: Arc<dyn MediaSource>,
    ) -> Self {
        let api = GraphApi::from_config(&config, None);
        let token = api.token.clone();
        Self {
            paths: Paths::new(config.review.dir.clone()),
            config,
            token,
            api,
            graph,
            media,
        }
    }

    /// True when `publish.private` is on: post unpublished (admins only).
    #[must_use]
    pub fn private(&self) -> bool {
        self.config.publish.private
    }

    /// Refuse to reach Graph without a token (as `api_from_config` does).
    fn require_token(&self) -> Result<(), DestinationError> {
        if self.token.is_empty() {
            return Err(DestinationError::refused(
                "facebook",
                "no access token: set SOCIAL_BOT_TOKEN, pass --token, or fill \
                 destinations.facebook.token in credentials.yaml",
            ));
        }
        Ok(())
    }

    /// The configured Page id, or a refusal when it is missing.
    fn page_id(&self) -> Result<String, DestinationError> {
        let page_id = self.api.account_id.trim().to_string();
        if page_id.is_empty() {
            return Err(DestinationError::refused(
                "facebook",
                "no page id: set destinations.facebook.account_id in config.yaml",
            ));
        }
        Ok(page_id)
    }

    /// The page id, endpoint and form fields for a raw `post` command.
    fn direct_request(
        &self,
        request: &DirectPost,
    ) -> Result<(String, String, DirectFields), DestinationError> {
        let page_id = if request.account_id.trim().is_empty() {
            self.page_id()?
        } else {
            request.account_id.trim().to_string()
        };
        let mut fields: DirectFields = Vec::new();
        let endpoint = if request.photo.is_empty() {
            fields.push(("message", request.caption.clone()));
            if !request.link.is_empty() {
                fields.push(("link", request.link.clone()));
            }
            format!("{page_id}/feed")
        } else {
            fields.push(("url", request.photo.clone()));
            if !request.caption.is_empty() {
                fields.push(("caption", request.caption.clone()));
            }
            format!("{page_id}/photos")
        };
        if !request.published {
            fields.push(("published", "false".to_string()));
        }
        Ok((page_id, endpoint, fields))
    }

    /// The draft's image bytes, filename and content type.
    async fn image_bytes(&self, url: &str) -> Result<media::Media, DestinationError> {
        self.media
            .image(url)
            .await
            .map_err(|error| DestinationError::Media {
                destination: "facebook",
                message: error.to_string(),
            })
    }

    /// The attached clip's bytes and filename (a local file, never fetched).
    fn video_bytes(&self, url: &str) -> Result<(Vec<u8>, String), DestinationError> {
        self.media
            .video(url)
            .map_err(|error| DestinationError::Media {
                destination: "facebook",
                message: error.to_string(),
            })
    }

    /// Upload the clip as an ordinary video post in the page feed.
    async fn publish_video_post(
        &self,
        draft: &Draft,
        page_id: &str,
        caption: &str,
        private: bool,
    ) -> Result<PublishResult, DestinationError> {
        let (data, filename) = self.video_bytes(&draft.video)?;
        let content_type = media::video_media_type(&filename);
        let response = self
            .graph
            .create_video_post(page_id, caption, &data, &filename, content_type, !private)
            .await
            .map_err(|error| {
                DestinationError::api(
                    "facebook",
                    format!("video upload failed: {}", error.message),
                    error.code,
                )
            })?;
        let video_id = first_field(&response, &["id", "video_id"]);
        if video_id.is_empty() {
            return Err(DestinationError::refused(
                "facebook",
                "video upload returned no video id",
            ));
        }
        Ok(PublishResult {
            destination: "facebook".to_string(),
            post_id: format!("{page_id}_{video_id}"),
            permalink: format!("https://www.facebook.com/{page_id}/videos/{video_id}/"),
            private,
        })
    }

    /// Upload the clip and publish it as a Reel (or leave it a `DRAFT`).
    async fn publish_reel(
        &self,
        draft: &Draft,
        page_id: &str,
        caption: &str,
        private: bool,
    ) -> Result<PublishResult, DestinationError> {
        let (data, _filename) = self.video_bytes(&draft.video)?;
        let session = self
            .graph
            .start_reel_upload(page_id)
            .await
            .map_err(|error| reel_error(&error))?;
        let video_id = string_field(&session, "video_id");
        if video_id.is_empty() {
            return Err(DestinationError::refused(
                "facebook",
                "reel upload session returned no video id",
            ));
        }
        let upload_url = string_field(&session, "upload_url");
        self.graph
            .upload_reel(&video_id, &data, &upload_url)
            .await
            .map_err(|error| reel_error(&error))?;
        let state = if private { "DRAFT" } else { "PUBLISHED" };
        let response = self
            .graph
            .finish_reel(page_id, &video_id, caption, state)
            .await
            .map_err(|error| reel_error(&error))?;

        // The finish call returns the feed post id; the canonical form is
        // `<page id>_<post id>`, which is the feed post's public id.
        let raw_post_id = string_field(&response, "post_id");
        let post_id = if !raw_post_id.is_empty() && !raw_post_id.contains('_') {
            format!("{page_id}_{raw_post_id}")
        } else if raw_post_id.is_empty() {
            video_id.clone()
        } else {
            raw_post_id
        };
        Ok(PublishResult {
            destination: "facebook".to_string(),
            post_id,
            permalink: format!("https://www.facebook.com/reel/{video_id}/"),
            private,
        })
    }
}

fn reel_error(error: &ApiError) -> DestinationError {
    DestinationError::api(
        "facebook",
        format!("reel upload failed: {}", error.message),
        error.code,
    )
}

/// A string field of a JSON object (numbers stringified, missing is empty).
fn string_field(value: &serde_json::Value, key: &str) -> String {
    match value.get(key) {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Number(number)) => number.to_string(),
        Some(serde_json::Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

/// The first non-empty field among `keys`.
fn first_field(value: &serde_json::Value, keys: &[&str]) -> String {
    keys.iter()
        .map(|key| string_field(value, key))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

#[async_trait]
impl Publisher for FacebookPublisher {
    fn name(&self) -> &'static str {
        "facebook"
    }

    fn label(&self) -> &'static str {
        "Facebook"
    }

    fn supports_video(&self) -> bool {
        true
    }

    fn supports_delete(&self) -> bool {
        true
    }

    fn supports_direct(&self) -> bool {
        true
    }

    fn configured(&self) -> bool {
        !self.token.is_empty() && !self.api.account_id.trim().is_empty()
    }

    fn describe(&self, draft: &Draft) -> String {
        // `describe` cannot fail, so a missing page id is reported as the text a
        // dry run would otherwise print (Python raises ValueError here).
        let Ok(page_id) = self.page_id() else {
            return "no page id: set destinations.facebook.account_id in config.yaml".to_string();
        };
        if !draft.video.is_empty() {
            if draft.video_mode == VideoMode::Post {
                let endpoint = format!("POST /{page_id}/videos");
                return if self.private() {
                    format!("{endpoint} (unpublished)")
                } else {
                    endpoint
                };
            }
            let endpoint = format!("POST /{page_id}/video_reels");
            return if self.private() {
                format!("{endpoint} (draft)")
            } else {
                endpoint
            };
        }
        let endpoint = if draft.image.is_empty() {
            format!("POST /{page_id}/feed")
        } else {
            format!("POST /{page_id}/photos")
        };
        if self.private() {
            format!("{endpoint} (unpublished)")
        } else {
            endpoint
        }
    }

    async fn publish(&self, draft: &Draft) -> Result<PublishResult, DestinationError> {
        let page_id = self.page_id()?;
        self.require_token()?;
        let caption = draft.post_text();
        let private = self.private();
        if !draft.video.is_empty() {
            if draft.video_mode == VideoMode::Post {
                return self
                    .publish_video_post(draft, &page_id, &caption, private)
                    .await;
            }
            return self.publish_reel(draft, &page_id, &caption, private).await;
        }
        let response = if draft.image.is_empty() {
            // The caption already carries the source URL (`Draft::post_text`),
            // so the post needs no separate `link` attachment: Facebook builds
            // its preview card from the URL in the message.
            self.graph
                .create_post(&page_id, &caption, None, !private)
                .await?
        } else {
            // Upload the bytes; never let Graph fetch the image URL itself.
            let image = self.image_bytes(&draft.image).await?;
            self.graph
                .create_photo_post(&page_id, &caption, &image, !private)
                .await?
        };
        let post_id = first_field(&response, &["post_id", "id"]);
        let permalink = if post_id.contains('_') {
            format!("https://www.facebook.com/{post_id}")
        } else {
            String::new()
        };
        Ok(PublishResult {
            destination: "facebook".to_string(),
            post_id,
            permalink,
            private,
        })
    }

    async fn delete_post(&self, post_id: &str) -> Result<(), DestinationError> {
        let post_id = post_id.trim();
        if post_id.is_empty() {
            return Err(DestinationError::refused(
                "facebook",
                "no post id to delete",
            ));
        }
        self.require_token()?;
        self.graph.delete(post_id).await.map_err(|error| {
            DestinationError::api(
                "facebook",
                format!("cannot delete post {post_id}: {}", error.message),
                error.code,
            )
        })?;
        Ok(())
    }

    async fn describe_direct(
        &self,
        request: &DirectPost,
    ) -> Result<serde_json::Value, DestinationError> {
        let (_page_id, endpoint, fields) = self.direct_request(request)?;
        let params: serde_json::Map<String, serde_json::Value> = fields
            .into_iter()
            .map(|(name, value)| (name.to_string(), serde_json::Value::String(value)))
            .collect();
        Ok(serde_json::json!({ "endpoint": endpoint, "params": params }))
    }

    async fn direct_post(
        &self,
        request: &DirectPost,
    ) -> Result<serde_json::Value, DestinationError> {
        let (page_id, _endpoint, _fields) = self.direct_request(request)?;
        self.require_token()?;
        if !request.photo.is_empty() {
            let image = self.image_bytes(&request.photo).await?;
            let response = self
                .graph
                .create_photo_post(&page_id, &request.caption, &image, request.published)
                .await?;
            return Ok(response);
        }
        let link = if request.link.is_empty() {
            None
        } else {
            Some(request.link.as_str())
        };
        let response = self
            .graph
            .create_post(&page_id, &request.caption, link, request.published)
            .await?;
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, MutexGuard};

    use social_bot_domain::drafts::State;

    use super::*;

    /// Drive a future that never yields to a real reactor (the fake graph and the
    /// fake media store always complete immediately).
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};

        let mut context = Context::from_waker(Waker::noop());
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(value) => return value,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    /// The calls a test publisher received.
    #[derive(Debug, Default)]
    struct Calls {
        status: Option<(String, String, Option<String>, bool)>,
        photo: Option<(String, String, Vec<u8>, String, String, bool)>,
        video: Option<(String, String, Vec<u8>, String, String, bool)>,
        reel_start: Option<String>,
        reel_upload: Option<(String, Vec<u8>, String)>,
        reel_finish: Option<(String, String, String, String)>,
        deleted: Vec<String>,
    }

    #[derive(Debug, Clone, Default)]
    struct FakeGraph {
        calls: Arc<Mutex<Calls>>,
        refuse: Option<&'static str>,
        image_response: Option<serde_json::Value>,
    }

    impl FakeGraph {
        fn new() -> Self {
            Self {
                calls: Arc::new(Mutex::new(Calls::default())),
                refuse: None,
                image_response: Some(serde_json::json!({"id": "9", "post_id": "123_9"})),
            }
        }

        fn refusing(message: &'static str) -> Self {
            Self {
                refuse: Some(message),
                ..Self::new()
            }
        }

        fn calls(&self) -> MutexGuard<'_, Calls> {
            match self.calls.lock() {
                Ok(guard) => guard,
                Err(poison) => panic!("calls lock poisoned: {poison}"),
            }
        }

        fn error(&self) -> Option<ApiError> {
            self.refuse.map(|message| ApiError {
                message: message.to_string(),
                code: None,
                kind: String::new(),
            })
        }
    }

    #[async_trait]
    impl PublisherGraph for FakeGraph {
        async fn create_post(
            &self,
            page_id: &str,
            message: &str,
            link: Option<&str>,
            published: bool,
        ) -> Result<serde_json::Value, ApiError> {
            if let Some(error) = self.error() {
                return Err(error);
            }
            self.calls().status = Some((
                page_id.to_string(),
                message.to_string(),
                link.map(str::to_string),
                published,
            ));
            Ok(serde_json::json!({"id": "123_8"}))
        }

        async fn create_photo_post(
            &self,
            page_id: &str,
            caption: &str,
            image: &media::Media,
            published: bool,
        ) -> Result<serde_json::Value, ApiError> {
            if let Some(error) = self.error() {
                return Err(error);
            }
            self.calls().photo = Some((
                page_id.to_string(),
                caption.to_string(),
                image.bytes.clone(),
                image.filename.clone(),
                image.content_type.clone(),
                published,
            ));
            Ok(self.image_response.clone().unwrap_or_default())
        }

        async fn create_video_post(
            &self,
            page_id: &str,
            description: &str,
            data: &[u8],
            filename: &str,
            content_type: &str,
            published: bool,
        ) -> Result<serde_json::Value, ApiError> {
            if let Some(error) = self.error() {
                return Err(error);
            }
            self.calls().video = Some((
                page_id.to_string(),
                description.to_string(),
                data.to_vec(),
                filename.to_string(),
                content_type.to_string(),
                published,
            ));
            Ok(serde_json::json!({"id": "888"}))
        }

        async fn start_reel_upload(&self, page_id: &str) -> Result<serde_json::Value, ApiError> {
            if let Some(error) = self.error() {
                return Err(error);
            }
            self.calls().reel_start = Some(page_id.to_string());
            Ok(serde_json::json!({"video_id": "777", "upload_url": "https://rupload/x/777"}))
        }

        async fn upload_reel(
            &self,
            video_id: &str,
            data: &[u8],
            upload_url: &str,
        ) -> Result<serde_json::Value, ApiError> {
            if let Some(error) = self.error() {
                return Err(error);
            }
            self.calls().reel_upload =
                Some((video_id.to_string(), data.to_vec(), upload_url.to_string()));
            Ok(serde_json::json!({"success": true}))
        }

        async fn finish_reel(
            &self,
            page_id: &str,
            video_id: &str,
            description: &str,
            state: &str,
        ) -> Result<serde_json::Value, ApiError> {
            if let Some(error) = self.error() {
                return Err(error);
            }
            self.calls().reel_finish = Some((
                page_id.to_string(),
                video_id.to_string(),
                description.to_string(),
                state.to_string(),
            ));
            Ok(serde_json::json!({"success": true, "post_id": "555"}))
        }

        async fn delete(&self, post_id: &str) -> Result<serde_json::Value, ApiError> {
            if let Some(error) = self.error() {
                return Err(error);
            }
            self.calls().deleted.push(post_id.to_string());
            Ok(serde_json::json!({"success": true}))
        }
    }

    /// Stand in for the image store: publish must upload whatever it returns.
    #[derive(Debug, Clone)]
    struct FakeMedia {
        fail: bool,
    }

    impl FakeMedia {
        fn ok() -> Self {
            Self { fail: false }
        }

        fn failing() -> Self {
            Self { fail: true }
        }
    }

    #[async_trait]
    impl MediaSource for FakeMedia {
        async fn image(&self, _url: &str) -> Result<media::Media, media::MediaError> {
            if self.fail {
                return Err(media::MediaError::Unavailable("gone".to_string()));
            }
            // The Python test's stub: whatever bytes it returns are what uploads.
            Ok(media::Media {
                bytes: b"IMGDATA".to_vec(),
                filename: "x.jpg".to_string(),
                content_type: "image/jpeg".to_string(),
            })
        }

        fn video(&self, _url: &str) -> Result<(Vec<u8>, String), media::MediaError> {
            if self.fail {
                return Err(media::MediaError::Unavailable("gone".to_string()));
            }
            Ok((b"MP4DATA".to_vec(), "clip.mp4".to_string()))
        }
    }

    fn test_config() -> Config {
        let mut config = Config::default();
        config.destinations.facebook.account_id = "123".to_string();
        config.destinations.facebook.token = "tok".to_string();
        config
    }

    fn draft() -> Draft {
        Draft {
            id: "p".to_string(),
            title: "Title".to_string(),
            url: "https://atento.vn/blog/p".to_string(),
            ..Draft::default()
        }
    }

    fn written(draft: &mut Draft, caption: &str) {
        draft.caption = caption.to_string();
        draft.state = State::AiDraft;
    }

    fn publisher_for_test(config: Config, graph: &FakeGraph) -> FacebookPublisher {
        FacebookPublisher::with_media(config, Arc::new(graph.clone()), Arc::new(FakeMedia::ok()))
    }

    fn without_media(config: Config, graph: &FakeGraph) -> FacebookPublisher {
        FacebookPublisher::with_media(
            config,
            Arc::new(graph.clone()),
            Arc::new(FakeMedia::failing()),
        )
    }

    fn video_draft(mode: VideoMode) -> Draft {
        let mut draft = Draft {
            video: "/videos/p.mp4".to_string(),
            video_mode: mode,
            ..draft()
        };
        written(&mut draft, "Caption");
        draft
    }

    #[test]
    fn photo_path_uploads_the_bytes() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        let mut draft = Draft {
            image: "/images/x.jpg".to_string(),
            ..draft()
        };
        written(&mut draft, "Caption");

        let result = match block_on(publisher.publish(&draft)) {
            Ok(result) => result,
            Err(error) => panic!("publish failed: {error}"),
        };
        assert_eq!(
            graph.calls().photo,
            Some((
                "123".to_string(),
                "Caption\n\nBài gốc: https://atento.vn/blog/p".to_string(),
                b"IMGDATA".to_vec(),
                "x.jpg".to_string(),
                "image/jpeg".to_string(),
                true
            ))
        );
        assert_eq!(result.destination, "facebook");
        assert_eq!(result.post_id, "123_9");
        assert_eq!(result.permalink, "https://www.facebook.com/123_9");
        assert!(!result.private);
    }

    #[test]
    fn a_private_photo_post_without_a_story_has_no_permalink() {
        // An unpublished photo upload creates no feed story, so it returns only
        // a photo id and the permalink is legitimately empty.
        let mut config = test_config();
        config.publish.private = true;
        let graph = FakeGraph {
            image_response: Some(serde_json::json!({"id": "9"})),
            ..FakeGraph::new()
        };
        let publisher = publisher_for_test(config, &graph);
        let mut draft = Draft {
            image: "/images/x.jpg".to_string(),
            ..draft()
        };
        written(&mut draft, "Caption");

        let result = match block_on(publisher.publish(&draft)) {
            Ok(result) => result,
            Err(error) => panic!("publish failed: {error}"),
        };
        assert_eq!(graph.calls().photo.as_ref().map(|call| call.5), Some(false));
        assert!(result.private);
        assert_eq!(result.post_id, "9");
        assert_eq!(result.permalink, "");
    }

    #[test]
    fn a_status_post_carries_the_source_link() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        let mut draft = draft();
        written(&mut draft, "Caption");

        assert!(block_on(publisher.publish(&draft)).is_ok());
        assert_eq!(
            graph.calls().status,
            Some((
                "123".to_string(),
                "Caption\n\nBài gốc: https://atento.vn/blog/p".to_string(),
                None,
                true
            ))
        );
    }

    #[test]
    fn hashtags_are_appended_to_the_caption() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        let mut draft = Draft {
            image: "/images/x.jpg".to_string(),
            ..draft()
        };
        written(&mut draft, "Caption");
        draft.hashtags = vec!["#a".to_string(), "#b".to_string()];

        assert!(block_on(publisher.publish(&draft)).is_ok());
        assert_eq!(
            graph.calls().photo.as_ref().map(|call| call.1.clone()),
            Some("Caption\n\nBài gốc: https://atento.vn/blog/p\n\n#a #b".to_string())
        );
    }

    #[test]
    fn private_mode_sends_unpublished() {
        let mut config = test_config();
        config.publish.private = true;
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(config, &graph);
        let mut draft = Draft {
            image: "/images/x.jpg".to_string(),
            ..draft()
        };
        written(&mut draft, "Caption");

        let result = match block_on(publisher.publish(&draft)) {
            Ok(result) => result,
            Err(error) => panic!("publish failed: {error}"),
        };
        assert_eq!(graph.calls().photo.as_ref().map(|call| call.5), Some(false));
        assert!(result.private);
    }

    #[test]
    fn a_private_mode_status_post_is_unpublished() {
        let mut config = test_config();
        config.publish.private = true;
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(config, &graph);
        let mut draft = draft();
        written(&mut draft, "Caption");

        assert!(block_on(publisher.publish(&draft)).is_ok());
        let status = graph.calls().status.clone();
        assert_eq!(
            status.as_ref().map(|call| call.2.clone()),
            Some(None),
            "no separate link attachment"
        );
        assert_eq!(status.as_ref().map(|call| call.3), Some(false));
    }

    #[test]
    fn publish_without_a_token_is_refused() {
        let mut config = test_config();
        config.destinations.facebook.token = String::new();
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(config, &graph);
        let mut draft = draft();
        written(&mut draft, "Caption");
        assert!(matches!(
            block_on(publisher.publish(&draft)),
            Err(DestinationError::Refused { .. })
        ));
    }

    #[test]
    fn a_photo_post_closes_its_caption_with_the_link() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        let mut draft = Draft {
            image: "/images/x.jpg".to_string(),
            ..draft()
        };
        written(&mut draft, "Mở bài.\n\nĐọc bài gốc đầy đủ tại comment.");

        assert!(block_on(publisher.publish(&draft)).is_ok());
        assert_eq!(
            graph.calls().photo.as_ref().map(|call| call.1.clone()),
            Some("Mở bài.\n\nBài gốc: https://atento.vn/blog/p".to_string())
        );
    }

    #[test]
    fn an_unreadable_image_fails_the_publish() {
        let graph = FakeGraph::new();
        let publisher = without_media(test_config(), &graph);
        let mut draft = Draft {
            image: "/images/gone.jpg".to_string(),
            ..draft()
        };
        written(&mut draft, "Caption");

        assert!(matches!(
            block_on(publisher.publish(&draft)),
            Err(DestinationError::Media { .. })
        ));
    }

    #[test]
    fn no_url_leaves_the_caption_alone() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        let mut draft = Draft {
            url: String::new(),
            ..draft()
        };
        written(&mut draft, "Caption");

        assert!(block_on(publisher.publish(&draft)).is_ok());
        assert_eq!(
            graph.calls().status.as_ref().map(|call| call.1.clone()),
            Some("Caption".to_string())
        );
    }

    #[test]
    fn describe_names_the_photos_and_feed_endpoints() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        assert_eq!(
            publisher.describe(&Draft {
                image: "x".to_string(),
                ..draft()
            }),
            "POST /123/photos"
        );
        assert_eq!(publisher.describe(&draft()), "POST /123/feed");
    }

    #[test]
    fn private_mode_describe_says_unpublished() {
        let mut config = test_config();
        config.publish.private = true;
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(config, &graph);
        assert_eq!(
            publisher.describe(&Draft {
                image: "x".to_string(),
                ..draft()
            }),
            "POST /123/photos (unpublished)"
        );
        assert_eq!(publisher.describe(&draft()), "POST /123/feed (unpublished)");
    }

    #[test]
    fn describe_names_the_reels_endpoint() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        let draft = Draft {
            video: "/videos/p.mp4".to_string(),
            video_mode: VideoMode::Reel,
            ..draft()
        };
        assert_eq!(publisher.describe(&draft), "POST /123/video_reels");

        let mut config = test_config();
        config.publish.private = true;
        let publisher = publisher_for_test(config, &graph);
        assert_eq!(publisher.describe(&draft), "POST /123/video_reels (draft)");
    }

    #[test]
    fn describe_names_the_feed_video_endpoint() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        let draft = Draft {
            video: "/videos/p.mp4".to_string(),
            video_mode: VideoMode::Post,
            ..draft()
        };
        assert_eq!(publisher.describe(&draft), "POST /123/videos");

        let mut config = test_config();
        config.publish.private = true;
        let publisher = publisher_for_test(config, &graph);
        assert_eq!(publisher.describe(&draft), "POST /123/videos (unpublished)");
    }

    #[test]
    fn a_missing_page_id_is_reported_by_describe() {
        let mut config = test_config();
        config.destinations.facebook.account_id = String::new();
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(config, &graph);
        assert!(publisher.describe(&draft()).starts_with("no page id"));
    }

    #[test]
    fn publish_without_a_page_id_is_refused() {
        let mut config = test_config();
        config.destinations.facebook.account_id = String::new();
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(config, &graph);
        let mut draft = draft();
        written(&mut draft, "Caption");
        assert!(matches!(
            block_on(publisher.publish(&draft)),
            Err(DestinationError::Refused { .. })
        ));
    }

    #[test]
    fn configured_needs_token_and_account() {
        let graph = FakeGraph::new();

        let mut config = test_config();
        config.destinations.facebook.token = String::new();
        assert!(!publisher_for_test(config, &graph).configured());

        let mut config = test_config();
        config.destinations.facebook.account_id = String::new();
        assert!(!publisher_for_test(config, &graph).configured());

        assert!(publisher_for_test(test_config(), &graph).configured());
    }

    #[test]
    fn a_video_publishes_as_a_reel() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);

        let result = match block_on(publisher.publish(&video_draft(VideoMode::Reel))) {
            Ok(result) => result,
            Err(error) => panic!("publish failed: {error}"),
        };
        assert_eq!(graph.calls().reel_start.as_deref(), Some("123"));
        assert_eq!(
            graph.calls().reel_upload,
            Some((
                "777".to_string(),
                b"MP4DATA".to_vec(),
                "https://rupload/x/777".to_string()
            ))
        );
        assert_eq!(
            graph.calls().reel_finish,
            Some((
                "123".to_string(),
                "777".to_string(),
                "Caption\n\nBài gốc: https://atento.vn/blog/p".to_string(),
                "PUBLISHED".to_string()
            ))
        );
        assert_eq!(result.post_id, "123_555");
        assert_eq!(result.permalink, "https://www.facebook.com/reel/777/");
        assert!(!result.private);
    }

    #[test]
    fn private_mode_leaves_the_reel_a_draft() {
        let mut config = test_config();
        config.publish.private = true;
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(config, &graph);

        let result = match block_on(publisher.publish(&video_draft(VideoMode::Reel))) {
            Ok(result) => result,
            Err(error) => panic!("publish failed: {error}"),
        };
        assert_eq!(
            graph
                .calls()
                .reel_finish
                .as_ref()
                .map(|call| call.3.clone()),
            Some("DRAFT".to_string())
        );
        assert!(result.private);
    }

    #[test]
    fn a_video_wins_over_an_image() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        let mut draft = video_draft(VideoMode::Reel);
        draft.image = "/images/x.jpg".to_string();

        assert!(block_on(publisher.publish(&draft)).is_ok());
        assert!(graph.calls().photo.is_none());
        assert!(graph.calls().reel_upload.is_some());
    }

    #[test]
    fn an_unreadable_video_fails_the_publish() {
        let graph = FakeGraph::new();
        let publisher = without_media(test_config(), &graph);
        assert!(matches!(
            block_on(publisher.publish(&video_draft(VideoMode::Reel))),
            Err(DestinationError::Media { .. })
        ));
    }

    #[test]
    fn a_post_mode_video_publishes_to_the_feed() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);

        let result = match block_on(publisher.publish(&video_draft(VideoMode::Post))) {
            Ok(result) => result,
            Err(error) => panic!("publish failed: {error}"),
        };
        assert_eq!(
            graph.calls().video,
            Some((
                "123".to_string(),
                "Caption\n\nBài gốc: https://atento.vn/blog/p".to_string(),
                b"MP4DATA".to_vec(),
                "clip.mp4".to_string(),
                "video/mp4".to_string(),
                true
            ))
        );
        // The Reels session is never opened for a feed video.
        assert!(graph.calls().reel_start.is_none());
        assert_eq!(result.post_id, "123_888");
        assert_eq!(result.permalink, "https://www.facebook.com/123/videos/888/");
    }

    #[test]
    fn private_mode_leaves_a_feed_video_unpublished() {
        let mut config = test_config();
        config.publish.private = true;
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(config, &graph);

        let result = match block_on(publisher.publish(&video_draft(VideoMode::Post))) {
            Ok(result) => result,
            Err(error) => panic!("publish failed: {error}"),
        };
        assert_eq!(graph.calls().video.as_ref().map(|call| call.5), Some(false));
        assert!(result.private);
    }

    #[test]
    fn facebook_supports_video_and_delete() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        assert!(publisher.supports_video());
        assert!(publisher.supports_delete());
        assert!(publisher.supports_direct());
    }

    #[test]
    fn facebook_can_delete_a_page_post() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);

        assert!(block_on(publisher.delete_post("123_9")).is_ok());
        assert_eq!(graph.calls().deleted, vec!["123_9".to_string()]);
    }

    #[test]
    fn an_api_error_on_delete_is_a_destination_error() {
        let graph = FakeGraph::refusing("permission denied");
        let publisher = publisher_for_test(test_config(), &graph);

        match block_on(publisher.delete_post("123_9")) {
            Err(DestinationError::Api { message, .. }) => {
                assert!(message.contains("cannot delete post 123_9"), "{message}");
            }
            other => panic!("want an API error, got {other:?}"),
        }
    }

    #[test]
    fn an_empty_post_id_is_refused() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        match block_on(publisher.delete_post("")) {
            Err(DestinationError::Refused { message, .. }) => {
                assert!(message.contains("no post id"), "{message}");
            }
            other => panic!("want a refusal, got {other:?}"),
        }
    }

    #[test]
    fn direct_status_post_describes_and_sends() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        let request = DirectPost {
            caption: "hi".to_string(),
            published: true,
            ..DirectPost::default()
        };

        let described = match block_on(publisher.describe_direct(&request)) {
            Ok(value) => value,
            Err(error) => panic!("describe failed: {error}"),
        };
        assert_eq!(
            described,
            serde_json::json!({"endpoint": "123/feed", "params": {"message": "hi"}})
        );

        let posted = match block_on(publisher.direct_post(&request)) {
            Ok(value) => value,
            Err(error) => panic!("post failed: {error}"),
        };
        assert_eq!(posted, serde_json::json!({"id": "123_8"}));
        assert_eq!(
            graph.calls().status,
            Some(("123".to_string(), "hi".to_string(), None, true))
        );
    }

    #[test]
    fn a_direct_link_can_be_private_and_override_the_page() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        let request = DirectPost {
            caption: "hi".to_string(),
            link: "https://x.test".to_string(),
            published: false,
            account_id: "999".to_string(),
            ..DirectPost::default()
        };

        assert!(block_on(publisher.direct_post(&request)).is_ok());
        assert_eq!(
            graph.calls().status,
            Some((
                "999".to_string(),
                "hi".to_string(),
                Some("https://x.test".to_string()),
                false
            ))
        );
    }

    #[test]
    fn a_direct_photo_uploads_the_bytes() {
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(test_config(), &graph);
        let request = DirectPost {
            caption: "cap".to_string(),
            photo: "/images/photo.jpg".to_string(),
            published: true,
            ..DirectPost::default()
        };

        let described = match block_on(publisher.describe_direct(&request)) {
            Ok(value) => value,
            Err(error) => panic!("describe failed: {error}"),
        };
        assert_eq!(
            described,
            serde_json::json!({"endpoint": "123/photos", "params": {
                "url": "/images/photo.jpg", "caption": "cap"
            }})
        );

        assert!(block_on(publisher.direct_post(&request)).is_ok());
        assert_eq!(
            graph.calls().photo,
            Some((
                "123".to_string(),
                "cap".to_string(),
                b"IMGDATA".to_vec(),
                "x.jpg".to_string(),
                "image/jpeg".to_string(),
                true
            ))
        );
    }

    #[test]
    fn a_direct_post_without_a_page_id_is_refused() {
        let mut config = test_config();
        config.destinations.facebook.account_id = String::new();
        let graph = FakeGraph::new();
        let publisher = publisher_for_test(config, &graph);
        let request = DirectPost {
            caption: "hi".to_string(),
            published: true,
            ..DirectPost::default()
        };
        assert!(block_on(publisher.direct_post(&request)).is_err());
    }

    #[test]
    fn a_graph_error_becomes_a_destination_error() {
        let graph = FakeGraph::refusing("nope");
        let publisher = publisher_for_test(test_config(), &graph);
        let request = DirectPost {
            caption: "hi".to_string(),
            published: true,
            ..DirectPost::default()
        };
        assert!(matches!(
            block_on(publisher.direct_post(&request)),
            Err(DestinationError::Api { .. })
        ));
    }

    #[test]
    fn an_unreadable_direct_photo_is_a_media_error() {
        let graph = FakeGraph::new();
        let publisher = without_media(test_config(), &graph);
        let request = DirectPost {
            caption: "cap".to_string(),
            photo: "/images/gone.jpg".to_string(),
            published: true,
            ..DirectPost::default()
        };
        assert!(matches!(
            block_on(publisher.direct_post(&request)),
            Err(DestinationError::Media { .. })
        ));
    }
}
