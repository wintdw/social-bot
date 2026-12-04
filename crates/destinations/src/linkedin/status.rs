//! The linkin-bot gateway status view (never fails).
//!
//! linkin-bot owns the `LinkedIn` session and the posting schedules; its
//! `GET /status` is the operator's view into that side: session connectivity,
//! daily/weekly caps, schedules and recent flow runs. `summarize` is pure so it
//! is testable without the gateway, and `get_status` turns every failure into an
//! `ok: false` view — a down gateway never breaks the `/status` page.

use std::time::Duration;

use serde_json::{Map, Value};
use social_bot_domain::config::Config;
use social_bot_store::Paths;

/// The gateway's status path.
const STATUS_PATH: &str = "/status";
/// The status read timeout when the config does not set one (a short read).
const DEFAULT_TIMEOUT_SECONDS: f64 = 10.0;

/// The gateway status could not be read; the message is display-ready.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct StatusError(String);

impl StatusError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Python-style truthiness, used for the payload's optional fields.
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

/// A JSON scalar as Python's `str()` would render it.
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => (if *flag { "True" } else { "False" }).to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

/// `str(value or "")`: the scalar text, or `""` when the value is falsy.
fn text_or_empty(value: Option<&Value>) -> String {
    value
        .filter(|value| truthy(value))
        .map(python_str)
        .unwrap_or_default()
}

/// An object member, when it is an object itself.
fn object_at<'a>(value: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    value.get(key).and_then(Value::as_object)
}

/// `[str(item) for item in value]`, or `[str(value)]` for a truthy scalar.
fn str_list(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| Value::String(python_str(item)))
                .collect(),
        ),
        other if truthy(other) => Value::Array(vec![Value::String(python_str(other))]),
        _ => Value::Array(Vec::new()),
    }
}

/// The configured gateway status URL.
#[must_use]
pub fn status_url(config: &Config) -> String {
    format!(
        "{}{STATUS_PATH}",
        config.destinations.linkedin.base_url.trim_end_matches('/')
    )
}

/// True when a gateway URL is configured.
#[must_use]
pub fn is_configured(config: &Config) -> bool {
    !config.destinations.linkedin.base_url.trim().is_empty()
}

/// The read timeout: the config's own, or a short default.
fn configured_timeout(config: &Config) -> f64 {
    let timeout = config.destinations.linkedin.timeout_seconds;
    if timeout > 0.0 {
        timeout
    } else {
        DEFAULT_TIMEOUT_SECONDS
    }
}

/// GET the gateway's `/status` and return the decoded JSON object.
async fn fetch_payload(config: &Config, timeout: Option<Duration>) -> Result<Value, StatusError> {
    let url = status_url(config);
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(StatusError::new(
            "linkedin: destinations.linkedin.base_url is not set",
        ));
    }
    let wait = timeout.unwrap_or_else(|| Duration::from_secs_f64(configured_timeout(config)));
    let reach = |error: &dyn std::fmt::Display| {
        StatusError::new(format!("linkedin: cannot reach the gateway: {error}"))
    };
    let client = reqwest::Client::builder()
        .timeout(wait)
        .build()
        .map_err(|error| reach(&error))?;
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|error| reach(&error))?;
    let status = response.status();
    let raw = response.bytes().await.map_err(|error| reach(&error))?;
    let body = String::from_utf8_lossy(&raw);
    if !status.is_success() {
        return Err(StatusError::new(format!(
            "linkedin: gateway returned HTTP {}: {body}",
            status.as_u16()
        )));
    }
    let payload: Value = serde_json::from_str(&body).map_err(|error| reach(&error))?;
    if !payload.is_object() {
        return Err(StatusError::new(
            "linkedin: gateway returned a non-object status",
        ));
    }
    Ok(payload)
}

/// The `/status` panel view, built from a fetch outcome (pure).
///
/// `fetched` is `None` when no gateway URL is configured.
fn view(config: &Config, fetched: Option<Result<Value, StatusError>>, checked_at: &str) -> Value {
    let base_url = config.destinations.linkedin.base_url.clone();
    let Some(fetched) = fetched else {
        return serde_json::json!({
            "configured": false,
            "ok": false,
            "base_url": base_url,
            "checked_at": checked_at,
            "error": "not configured — set destinations.linkedin.base_url",
        });
    };
    match fetched {
        Err(error) => serde_json::json!({
            "configured": true,
            "ok": false,
            "base_url": base_url,
            "checked_at": checked_at,
            "error": error.to_string(),
        }),
        Ok(payload) => {
            let mut panel = match summarize(&payload) {
                Value::Object(fields) => fields,
                _ => Map::new(),
            };
            panel.insert("configured".to_string(), Value::Bool(true));
            panel.insert("ok".to_string(), Value::Bool(true));
            panel.insert("base_url".to_string(), Value::String(base_url));
            panel.insert(
                "checked_at".to_string(),
                Value::String(checked_at.to_string()),
            );
            panel.insert("error".to_string(), Value::String(String::new()));
            Value::Object(panel)
        }
    }
}

/// Fetch and summarize the gateway status; unreachable is `{ok: false}`, never an error.
pub async fn get_status(
    paths: &Paths,
    config: &Config,
    timeout: Option<Duration>,
) -> serde_json::Value {
    let _ = paths;
    let checked_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let fetched = if is_configured(config) {
        Some(fetch_payload(config, timeout).await)
    } else {
        None
    };
    view(config, fetched, &checked_at)
}

/// The cap table rows, sorted by kind.
fn cap_rows(caps: Option<&Map<String, Value>>) -> Vec<Value> {
    let mut rows: Vec<Value> = caps
        .map(|fields| {
            fields
                .iter()
                .filter_map(|(kind, cap)| {
                    let cap = cap.as_object()?;
                    Some(serde_json::json!({
                        "kind": kind,
                        "sent_today": cap.get("sent_today").cloned().unwrap_or(Value::Null),
                        "day_remaining": cap.get("day_remaining").cloned().unwrap_or(Value::Null),
                        "week_remaining": cap.get("week_remaining").cloned().unwrap_or(Value::Null),
                        "remaining": cap.get("remaining").cloned().unwrap_or(Value::Null),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    rows.sort_by_key(|row| {
        row.get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    });
    rows
}

/// `(connected, session_summary, session_check)` from the session or oauth block.
fn session_view(
    oauth: Option<&Map<String, Value>>,
    session: Option<&Map<String, Value>>,
) -> (Option<bool>, String, String) {
    let oauth_connected = oauth
        .and_then(|fields| fields.get("connected"))
        .and_then(Value::as_bool);
    let Some(fields) = session.filter(|fields| !fields.is_empty()) else {
        return (oauth_connected, String::new(), String::new());
    };
    let present = fields.get("present").and_then(Value::as_bool);
    let has_li_at = fields.get("has_li_at").and_then(Value::as_bool);
    let connected = if present == Some(false) || has_li_at == Some(false) {
        Some(false)
    } else if present == Some(true) {
        Some(true)
    } else {
        oauth_connected
    };
    let mut summary = text_or_empty(fields.get("summary"));
    if summary.is_empty() {
        match present {
            Some(true) => summary = "session: present".to_string(),
            Some(false) => summary = "session: missing — re-login linkin-bot".to_string(),
            None => {}
        }
    }
    let check = fields
        .get("last_check")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let state = match check.get("ok").and_then(Value::as_bool) {
        Some(true) => "ok",
        Some(false) => "failed",
        None => "",
    };
    let joined = [
        text_or_empty(check.get("detail")),
        text_or_empty(check.get("at")),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(", ");
    let check_line = if !state.is_empty() && !joined.is_empty() {
        format!("{state} ({joined})")
    } else if state.is_empty() {
        joined
    } else {
        state.to_string()
    };
    (connected, summary, check_line)
}

/// Summarize a decoded gateway payload for the dashboard.
///
/// Tolerant by design: linkin-bot owns this schema and may add keys, so every
/// lookup has a default and an unexpected shape yields `null`/`""` rather than
/// a failure.
///
/// Connectivity comes from the `session` object (browser cookies, not OAuth):
/// `present` plus `has_li_at` (the auth cookie). An old gateway may still send
/// `oauth` instead — that is kept as a fallback so either shape renders.
#[must_use]
pub fn summarize(payload: &serde_json::Value) -> serde_json::Value {
    let oauth = object_at(payload, "oauth");
    let session = object_at(payload, "session");
    let posts = object_at(payload, "posts");
    let schedule = object_at(payload, "schedule");
    let next_run = object_at(payload, "next_run");
    let (connected, session_summary, session_check) = session_view(oauth, session);

    let schedule = schedule.map(|fields| {
        fields
            .iter()
            .map(|(key, value)| (key.clone(), str_list(value)))
            .collect::<Map<String, Value>>()
    });
    let next_run = next_run.map(|fields| {
        fields
            .iter()
            .filter(|(_, value)| truthy(value))
            .map(|(key, value)| (key.clone(), Value::String(python_str(value))))
            .collect::<Map<String, Value>>()
    });

    serde_json::json!({
        "status": text_or_empty(payload.get("status")),
        "connected": connected,
        "oauth_summary": oauth.map_or_else(String::new, |fields| text_or_empty(fields.get("summary"))),
        "session_summary": session_summary,
        "session_check": session_check,
        "page_url": posts.map_or_else(String::new, |fields| text_or_empty(fields.get("page_url"))),
        "kill_switch": payload.get("kill_switch").is_some_and(truthy),
        "caps": cap_rows(object_at(payload, "caps")),
        "schedule": schedule.unwrap_or_default(),
        "next_run": next_run.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        let mut config = Config::default();
        config.destinations.linkedin.base_url = "http://localhost:8082".into();
        config.destinations.linkedin.timeout_seconds = 5.0;
        config
    }

    fn gateway_down(message: &str) -> Result<Value, StatusError> {
        Err(StatusError::new(message))
    }

    // Ported from tests/test_linkedin_status.py::TestFetch.
    #[test]
    fn ok() {
        let payload = serde_json::json!({
            "status": "ok",
            "kill_switch": false,
            "oauth": {"connected": true, "summary": "oauth token: expires in 59 days"},
            "caps": {
                "connect": {"sent_today": 0, "day_remaining": 30, "week_remaining": 20},
                "follow": {"sent_today": 0, "day_remaining": 10, "week_remaining": 50},
            },
            "schedule": {"connect": ["09:30"]},
            "next_run": {"connect": "2026-10-14 09:30"},
        });
        let view = view(&config(), Some(Ok(payload)), "now");
        assert_eq!(view["ok"], serde_json::json!(true));
        assert_eq!(view["connected"], serde_json::json!(true));
        assert!(
            view["oauth_summary"]
                .as_str()
                .is_some_and(|text| text.starts_with("oauth token"))
        );
        let kinds: Vec<&str> = view["caps"]
            .as_array()
            .map(|rows| rows.iter().filter_map(|row| row["kind"].as_str()).collect())
            .unwrap_or_default();
        assert_eq!(kinds, vec!["connect", "follow"]);
        assert_eq!(
            view["next_run"],
            serde_json::json!({"connect": "2026-10-14 09:30"})
        );
    }

    #[test]
    fn gateway_down_is_a_view_not_an_error() {
        let view = view(
            &config(),
            Option::Some(gateway_down("linkedin: cannot reach the gateway: refused")),
            "now",
        );
        assert_eq!(view["ok"], serde_json::json!(false));
        assert!(
            view["error"]
                .as_str()
                .is_some_and(|text| text.contains("refused"))
        );
    }

    #[test]
    fn http_error_carries_the_status() {
        let view = view(
            &config(),
            Option::Some(gateway_down("linkedin: gateway returned HTTP 502: down")),
            "now",
        );
        assert_eq!(view["ok"], serde_json::json!(false));
        assert!(
            view["error"]
                .as_str()
                .is_some_and(|text| text.contains("502"))
        );
    }

    #[test]
    fn unconfigured() {
        let mut config = config();
        config.destinations.linkedin.base_url = String::new();
        let view = view(&config, None, "now");
        assert_eq!(view["configured"], serde_json::json!(false));
        assert_eq!(view["ok"], serde_json::json!(false));
    }

    // Ported from tests/test_linkedin_status.py::TestSummarize.
    #[test]
    fn tolerates_an_empty_payload() {
        let out = summarize(&serde_json::json!({}));
        assert_eq!(out["connected"], Value::Null);
        assert_eq!(out["caps"], serde_json::json!([]));
        assert_eq!(out["schedule"], serde_json::json!({}));
    }

    #[test]
    fn status_url() {
        assert_eq!(super::status_url(&config()), "http://localhost:8082/status");
    }

    #[test]
    fn session_payload_marks_connected() {
        let out = summarize(&serde_json::json!({
            "status": "ok",
            "session": {
                "present": true,
                "has_li_at": true,
                "summary": "session: saved 2026-10-13 13:42 (2.1 day(s) ago, 20 cookie(s))",
                "last_check": {
                    "at": "2026-10-15T10:00:23",
                    "ok": true,
                    "detail": "follow run reached LinkedIn",
                },
            },
            "posts": {"page_url": "https://www.linkedin.com/company/1/admin/page-posts/"},
        }));
        assert_eq!(out["connected"], serde_json::json!(true));
        assert!(
            out["session_summary"]
                .as_str()
                .is_some_and(|text| text.contains("20 cookie(s)"))
        );
        assert!(
            out["session_check"]
                .as_str()
                .is_some_and(|text| text.contains("follow run reached LinkedIn"))
        );
        assert!(
            out["page_url"]
                .as_str()
                .is_some_and(|text| text.starts_with("https://www.linkedin.com/"))
        );
        assert!(
            out["session_check"]
                .as_str()
                .is_some_and(|text| text.starts_with("ok (")),
            "the check keeps its state prefix"
        );
    }

    #[test]
    fn missing_session_marks_disconnected() {
        let out =
            summarize(&serde_json::json!({"session": {"present": false, "has_li_at": false}}));
        assert_eq!(out["connected"], serde_json::json!(false));
    }

    #[test]
    fn session_without_auth_cookie_marks_disconnected() {
        let out = summarize(&serde_json::json!({"session": {"present": true, "has_li_at": false}}));
        assert_eq!(out["connected"], serde_json::json!(false));
    }

    #[test]
    fn oauth_fallback_without_session() {
        let out = summarize(
            &serde_json::json!({"oauth": {"connected": true, "summary": "oauth token: x"}}),
        );
        assert_eq!(out["connected"], serde_json::json!(true));
        assert_eq!(out["oauth_summary"], serde_json::json!("oauth token: x"));
        assert_eq!(out["session_summary"], serde_json::json!(""));
    }
}
