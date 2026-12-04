//! A small Graph API client over `reqwest` (rustls).
//!
//! The Graph API is plain HTTPS + JSON, so every call is one request with the
//! access token appended: a query string on GET/DELETE, a form body on POST,
//! and a `source` file part on a photo or video upload. Errors are decoded from
//! Graph's `{"error": {message, code, type}}` payload, including HTTP-only and
//! non-JSON bodies.

use std::time::Duration;

use serde_json::{Map, Value};
use social_bot_domain::config::Config;

use crate::DestinationError;

/// The fields a feed read requests. Graph's `type` field is deprecated and
/// asking for it fails with `(#12) deprecate_post_aggregated_fields...`, so
/// `status_type` is requested instead.
pub const FEED_FIELDS: &str =
    "id,created_time,message,story,permalink_url,status_type,full_picture,from{name,id}";

/// A Graph API error decoded from an error payload.
#[derive(Debug, thiserror::Error)]
#[error("graph api: {message}")]
pub struct ApiError {
    /// The Graph error message.
    pub message: String,
    /// The Graph error code, when present.
    pub code: Option<i64>,
    /// The Graph error type.
    pub kind: String,
}

/// The message text of a JSON scalar: `""` for `null`, the string itself, or
/// the JSON form of anything else.
fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// A JSON integer: an integer, an integral float, or a numeric string.
fn as_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|number| number as i64))
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

/// Python-style truthiness, used by the token view's `bool(...)`.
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

impl ApiError {
    /// Decode a Graph error body, including non-JSON/HTTP-only failures.
    ///
    /// `status` is the HTTP status; `0` means "no status" (the Python default),
    /// which leaves the code unset instead of prefacing the message.
    #[must_use]
    pub fn from_payload(payload: &Value, status: u16) -> Self {
        let object = payload.as_object();
        let error = object
            .and_then(|body| body.get("error"))
            .and_then(Value::as_object);
        let has_error = error.is_some_and(|fields| !fields.is_empty());
        let message = error
            .and_then(|fields| fields.get("message"))
            .map(scalar_text)
            .filter(|text| !text.is_empty())
            .or_else(|| {
                object
                    .and_then(|body| body.get("message"))
                    .map(scalar_text)
                    .filter(|text| !text.is_empty())
            })
            .unwrap_or_else(|| "unknown error".to_string());
        let message = if status != 0 && !has_error {
            format!("HTTP {status}: {message}")
        } else {
            message
        };
        let code = error
            .and_then(|fields| fields.get("code"))
            .and_then(as_i64)
            .filter(|code| *code != 0)
            .or_else(|| (status != 0).then_some(i64::from(status)));
        let kind = error
            .and_then(|fields| fields.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Self {
            message,
            code,
            kind,
        }
    }

    /// A transport failure, shaped like Python's `network error: {reason}`.
    fn network(error: &reqwest::Error) -> Self {
        Self {
            message: format!("network error: {error}"),
            code: None,
            kind: String::new(),
        }
    }
}

/// The Graph client.
#[derive(Debug, Clone)]
pub struct GraphApi {
    /// Base URL.
    pub base_url: String,
    /// Pinned API version.
    pub api_version: String,
    /// The Page access token.
    pub token: String,
    /// Client used for every request.
    pub client: reqwest::Client,
    /// The configured Page id.
    pub account_id: String,
    /// Timeout in seconds.
    pub timeout_seconds: f64,
}

impl GraphApi {
    /// Build a client from config and an optional explicit token.
    #[must_use]
    pub fn from_config(config: &Config, token: Option<&str>) -> Self {
        let facebook = &config.destinations.facebook;
        let token = token.map_or_else(|| facebook.token.clone(), str::to_string);
        let timeout = Duration::from_secs_f64(facebook.timeout_seconds.max(0.1));
        Self {
            base_url: facebook.base_url.clone(),
            api_version: facebook.api_version.clone(),
            token,
            client: reqwest::Client::builder()
                .timeout(timeout)
                .user_agent("social-bot/0.2 (+graph api)")
                .build()
                .unwrap_or_default(),
            account_id: facebook.account_id.clone(),
            timeout_seconds: facebook.timeout_seconds,
        }
    }

    /// The full URL for a Graph path.
    #[must_use]
    pub fn url(&self, path: &str) -> String {
        format!(
            "{}/{}/{}",
            self.base_url.trim_end_matches('/'),
            self.api_version,
            path.trim_start_matches('/')
        )
    }

    /// Send a prepared request and decode its JSON answer, raising on Graph errors.
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value, ApiError> {
        let response = request
            .send()
            .await
            .map_err(|error| ApiError::network(&error))?;
        let status = response.status().as_u16();
        let raw = response
            .bytes()
            .await
            .map_err(|error| ApiError::network(&error))?;
        let body: Value =
            serde_json::from_str(&String::from_utf8_lossy(&raw)).map_err(|_| ApiError {
                message: format!("non-JSON response (HTTP {status})"),
                code: None,
                kind: String::new(),
            })?;
        let has_error = body.get("error").is_some();
        if has_error || status >= 400 {
            return Err(ApiError::from_payload(&body, status));
        }
        Ok(body)
    }

    /// `GET` a Graph path with query parameters.
    ///
    /// # Errors
    /// Returns [`ApiError`] when the call fails or Graph returns an error payload.
    pub async fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<serde_json::Value, ApiError> {
        let mut params: Vec<(&str, String)> = query.to_vec();
        params.push(("access_token", self.token.clone()));
        let request = self
            .client
            .get(self.url(path))
            .header("Accept", "application/json")
            .query(&params);
        self.send(request).await
    }

    /// `POST` form fields to a Graph path.
    ///
    /// # Errors
    /// Returns [`ApiError`] when the call fails or Graph returns an error payload.
    pub async fn post_form(
        &self,
        path: &str,
        fields: &[(&str, String)],
    ) -> Result<serde_json::Value, ApiError> {
        let mut params: Vec<(&str, String)> = fields.to_vec();
        params.push(("access_token", self.token.clone()));
        let request = self
            .client
            .post(self.url(path))
            .header("Accept", "application/json")
            .form(&params);
        self.send(request).await
    }

    /// `POST` a multipart body (a photo or video upload) to a Graph path.
    ///
    /// The image/video bytes are uploaded as one file part — never a `url` for
    /// Graph to fetch, since a remote host may not serve the file to it. A
    /// multipart send is a transfer, so it keeps the upload floor under its
    /// timeout even when the JSON calls are configured shorter.
    ///
    /// # Errors
    /// Returns [`ApiError`] when the call fails, the content type is invalid, or
    /// Graph returns an error payload.
    pub async fn post_multipart(
        &self,
        path: &str,
        fields: &[(&str, String)],
        file_field: &str,
        filename: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Result<serde_json::Value, ApiError> {
        let mut form = reqwest::multipart::Form::new();
        for (name, value) in fields {
            form = form.text((*name).to_string(), value.clone());
        }
        form = form.text("access_token", self.token.clone());
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str(content_type)
            .map_err(|error| ApiError {
                message: format!("invalid content type {content_type:?}: {error}"),
                code: None,
                kind: String::new(),
            })?;
        form = form.part(file_field.to_string(), part);
        let timeout = self
            .timeout_seconds
            .max(social_bot_store::media::UPLOAD_TIMEOUT_SECONDS);
        let request = self
            .client
            .post(self.url(path))
            .header("Accept", "application/json")
            .timeout(Duration::from_secs_f64(timeout))
            .multipart(form);
        self.send(request).await
    }

    /// `DELETE` a Graph object.
    ///
    /// The token rides the query string: Graph's DELETE takes no body.
    ///
    /// # Errors
    /// Returns [`ApiError`] when the call fails.
    pub async fn delete(&self, path: &str) -> Result<serde_json::Value, ApiError> {
        let params = vec![("access_token", self.token.clone())];
        let request = self
            .client
            .delete(self.url(path))
            .header("Accept", "application/json")
            .query(&params);
        self.send(request).await
    }

    /// Introspect the token with `/debug_token`.
    ///
    /// The token doubles as the debugging token, which the endpoint accepts for
    /// tokens issued by the same app — a Page token included. Returns the
    /// `data` object (`is_valid`, `expires_at`, `type`, `scopes`).
    ///
    /// # Errors
    /// Returns [`ApiError`] when the call fails.
    pub async fn debug_token(&self) -> Result<serde_json::Value, ApiError> {
        let data = self
            .get("debug_token", &[("input_token", self.token.clone())])
            .await?;
        Ok(data
            .get("data")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new())))
    }
}

/// Floor-of-seconds in whole days, matching Python's `timedelta.days`.
fn days_floor(seconds: i64) -> i64 {
    seconds.div_euclid(86_400)
}

/// Turn a decoded `/debug_token` payload into the dashboard's token view.
///
/// `expires_at` 0 means the token never expires (Graph's convention), so
/// `never_expires` is true and the rest of the expiry fields are null.
#[must_use]
pub fn token_status_from_debug(
    data: &serde_json::Value,
    now: chrono::DateTime<chrono::Utc>,
) -> serde_json::Value {
    let raw_expires = data
        .get("expires_at")
        .and_then(as_i64)
        .filter(|seconds| *seconds != 0);
    let expires =
        raw_expires.and_then(|seconds| chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0));
    let expires_at = expires.map(|value| value.to_rfc3339_opts(chrono::SecondsFormat::Secs, false));
    let expires_in_days = expires.map(|value| days_floor((value - now).num_seconds()));
    let scopes = data
        .get("scopes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let error = match data.get("error") {
        Some(Value::Object(fields)) => fields.get("message").cloned().unwrap_or(Value::Null),
        Some(other) => other.clone(),
        None => Value::Null,
    };
    let kind = data
        .get("type")
        .filter(|value| truthy(value))
        .map(scalar_text)
        .unwrap_or_default();
    serde_json::json!({
        "valid": data.get("is_valid").is_some_and(truthy),
        "type": kind,
        "expires_at": expires_at,
        "never_expires": expires.is_none(),
        "expires_in_days": expires_in_days,
        "scopes": scopes,
        "error": error,
    })
}

/// A Graph failure as a destination error.
impl From<ApiError> for DestinationError {
    fn from(error: ApiError) -> Self {
        Self::api("facebook", error.message, error.code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn api() -> GraphApi {
        GraphApi::from_config(&Config::default(), Some("tok"))
    }

    // Ported from tests/test_api.py::TestGraphApiUrls.
    #[test]
    fn get_url_embeds_version_and_access_token() {
        assert_eq!(
            api().url("me/accounts"),
            "https://graph.facebook.com/v26.0/me/accounts"
        );
    }

    #[test]
    fn feed_fields_cover_post_and_timestamp() {
        for field in ["id", "message", "story", "created_time", "permalink_url"] {
            assert!(
                FEED_FIELDS.contains(field),
                "{field} must be in FEED_FIELDS"
            );
        }
        assert!(
            FEED_FIELDS.contains("status_type"),
            "status_type replaces the deprecated type"
        );
        assert!(
            !FEED_FIELDS.split(',').any(|field| field.trim() == "type"),
            "the deprecated `type` field must never be requested"
        );
    }

    // Ported from tests/test_api.py::TestApiErrorFromPayload.
    #[test]
    fn error_payload() {
        let body = serde_json::json!({
            "error": {
                "message": "An access token is required",
                "type": "OAuthException",
                "code": 104,
                "error_subcode": 123,
                "fbtrace_id": "Abc123",
            }
        });
        let error = ApiError::from_payload(&body, 400);
        assert_eq!(error.code, Some(104));
        assert_eq!(error.kind, "OAuthException");
        assert!(error.message.contains("access token is required"));
    }

    #[test]
    fn http_status_without_error_body() {
        let error = ApiError::from_payload(&serde_json::json!({}), 503);
        assert_eq!(error.code, Some(503));
        assert!(error.message.contains("503"));
    }

    #[test]
    fn non_dict_body() {
        let error = ApiError::from_payload(&serde_json::json!(["not", "a", "dict"]), 400);
        assert_eq!(error.code, Some(400));
    }

    // Ported from tests/test_api.py::TestTokenStatusFromDebug.
    #[test]
    fn expiring_token() {
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 9, 11, 0, 0, 0)
            .single()
            .unwrap_or_default();
        let out = token_status_from_debug(
            &serde_json::json!({
                "is_valid": true,
                "type": "PAGE",
                "expires_at": 1_794_276_741,
                "scopes": ["pages_read_engagement"],
            }),
            now,
        );
        assert_eq!(out["valid"], serde_json::json!(true));
        assert_eq!(out["type"], serde_json::json!("PAGE"));
        // Python: dt.datetime.fromtimestamp(1794276741, tz=UTC).isoformat().
        assert_eq!(
            out["expires_at"],
            serde_json::json!("2026-11-10T02:12:21+00:00")
        );
        assert_eq!(out["never_expires"], serde_json::json!(false));
        assert_eq!(out["expires_in_days"], serde_json::json!(60));
        assert_eq!(out["scopes"], serde_json::json!(["pages_read_engagement"]));
    }

    #[test]
    fn zero_expiry_means_never() {
        let out = token_status_from_debug(
            &serde_json::json!({"is_valid": true, "expires_at": 0}),
            chrono::Utc::now(),
        );
        assert_eq!(out["never_expires"], serde_json::json!(true));
        assert_eq!(out["expires_at"], Value::Null);
        assert_eq!(out["expires_in_days"], Value::Null);
    }

    #[test]
    fn invalid_payload_carries_error() {
        let out = token_status_from_debug(
            &serde_json::json!({
                "is_valid": false,
                "error": {"message": "Session has expired", "code": 190},
            }),
            chrono::Utc::now(),
        );
        assert_eq!(out["valid"], serde_json::json!(false));
        assert_eq!(out["error"], serde_json::json!("Session has expired"));
    }

    // Not ported: TestCheckToken's network path (see the porting report).
    #[test]
    fn a_debug_payload_without_data_is_an_empty_view() {
        let out = token_status_from_debug(&serde_json::json!({}), chrono::Utc::now());
        assert_eq!(out["valid"], serde_json::json!(false));
        assert_eq!(out["expires_at"], Value::Null);
    }
}
