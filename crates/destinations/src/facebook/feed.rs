//! Facebook feed parsing and markdown rendering (pure, no network).

use social_bot_domain::feed::{FeedItem, parse_fb_datetime};

/// The human-readable text of a JSON scalar, or `""` for `null`/missing.
fn text(value: Option<&serde_json::Value>) -> String {
    match value {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// The text of an object member, or `""` when it is absent.
fn member(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> String {
    text(object.get(key))
}

/// Turn a decoded `/{page}/feed` response into feed items (newest first).
///
/// The order is the response's own: Graph returns the feed newest first and the
/// Python port never re-sorts, so neither does this one.
#[must_use]
pub fn parse_feed_response(payload: &serde_json::Value) -> Vec<FeedItem> {
    let Some(rows) = payload.get("data").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    rows.iter()
        .map(|raw| {
            let object = raw.as_object();
            let source = object
                .and_then(|item| item.get("from"))
                .and_then(serde_json::Value::as_object);
            let created_time = object
                .and_then(|item| item.get("created_time"))
                .and_then(serde_json::Value::as_str);
            FeedItem {
                id: object.map_or_else(String::new, |item| member(item, "id")),
                created: parse_fb_datetime(created_time),
                message: object.map_or_else(String::new, |item| member(item, "message")),
                story: object.map_or_else(String::new, |item| member(item, "story")),
                status_type: object.map_or_else(String::new, |item| member(item, "status_type")),
                permalink_url: object
                    .map_or_else(String::new, |item| member(item, "permalink_url")),
                from_name: source.map_or_else(String::new, |page| member(page, "name")),
                image: object.map_or_else(String::new, |item| member(item, "full_picture")),
            }
        })
        .collect()
}

/// The timestamp as the local wall clock, or `(no timestamp)`.
fn render_created(created: Option<chrono::DateTime<chrono::Utc>>) -> String {
    created.map_or_else(
        || "(no timestamp)".to_string(),
        |created| {
            created
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M %Z")
                .to_string()
        },
    )
}

/// Render feed items as a plain markdown digest.
#[must_use]
pub fn format_feed_md(items: &[FeedItem]) -> String {
    if items.is_empty() {
        return "No posts on the feed.".to_string();
    }
    let mut lines = vec![format!("{} most recent post(s):\n", items.len())];
    let total = items.len();
    for (index, item) in items.iter().enumerate() {
        let position = index + 1;
        let author = if item.from_name.is_empty() {
            "(page)"
        } else {
            &item.from_name
        };
        lines.push(format!(
            "### {position}. {author} — {}",
            render_created(item.created)
        ));
        lines.push(String::new());
        if item.text().is_empty() {
            let kind = if item.status_type.is_empty() {
                "media"
            } else {
                &item.status_type
            };
            lines.push(format!("*(no text — {kind} post)*"));
        } else {
            lines.push(item.text().to_string());
        }
        if !item.permalink_url.is_empty() {
            lines.push(String::new());
            lines.push(item.permalink_url.clone());
        }
        if position < total {
            lines.push(String::new());
        }
    }
    lines.join("\n")
}

/// Parse a Graph `created_time`, exposed for tests.
#[must_use]
pub fn created_time(text: Option<&str>) -> Option<chrono::DateTime<chrono::Utc>> {
    parse_fb_datetime(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> serde_json::Value {
        serde_json::json!({
            "data": [
                {
                    "id": "123_1",
                    "created_time": "2026-09-08T07:12:34+0000",
                    "message": "Hello page fans!",
                    "status_type": "mobile_status_update",
                    "permalink_url": "https://www.facebook.com/123/posts/1",
                    "full_picture": "https://scontent.example.com/hero.jpg",
                    "from": {"name": "Example Page", "id": "123"},
                },
                {
                    "id": "123_2",
                    "created_time": "2026-09-07T22:00:00Z",
                    "story": "Example Page shared a link.",
                    "status_type": "shared_story",
                    "permalink_url": "https://www.facebook.com/123/posts/2",
                },
                {"id": "123_3", "status_type": "added_photos"},
            ]
        })
    }

    // Ported from tests/test_feed.py::TestParseFbDatetime.
    #[test]
    fn offset_without_colon() {
        let parsed = parse_fb_datetime(Some("2026-09-08T07:12:34+0000"));
        assert!(parsed.is_some(), "a colon-less offset must parse");
        assert_eq!(
            parsed.map(|value| value.format("%z").to_string()),
            Some("+0000".into())
        );
    }

    #[test]
    fn zulu_suffix() {
        let parsed = parse_fb_datetime(Some("2026-09-07T22:00:00Z"));
        assert_eq!(
            parsed.map(|value| value.format("%H").to_string()),
            Some("22".into())
        );
    }

    #[test]
    fn none_and_garbage() {
        assert!(parse_fb_datetime(None).is_none());
        assert!(parse_fb_datetime(Some("")).is_none());
        assert!(parse_fb_datetime(Some("not-a-date")).is_none());
    }

    // Ported from tests/test_feed.py::TestParseFeedResponse.
    #[test]
    fn maps_fields() {
        let items = parse_feed_response(&sample());
        assert_eq!(items.len(), 3);
        let first = &items[0];
        assert_eq!(first.id, "123_1");
        assert_eq!(first.from_name, "Example Page");
        assert_eq!(first.message, "Hello page fans!");
        assert!(first.created.is_some());
        assert_eq!(first.status_type, "mobile_status_update");
        assert_eq!(first.image, "https://scontent.example.com/hero.jpg");
    }

    #[test]
    fn story_fallback_text() {
        let items = parse_feed_response(&sample());
        assert_eq!(items[1].text(), "Example Page shared a link.");
        assert_eq!(items[1].from_name, "");
    }

    #[test]
    fn media_post_without_text() {
        let items = parse_feed_response(&sample());
        assert_eq!(items[2].text(), "");
        assert!(items[2].created.is_none());
        assert_eq!(items[2].image, "");
    }

    #[test]
    fn empty_feed() {
        assert_eq!(
            parse_feed_response(&serde_json::json!({"data": []})),
            Vec::new()
        );
        assert_eq!(parse_feed_response(&serde_json::json!({})), Vec::new());
    }

    // Ported from tests/test_feed.py::TestFormatFeedMd.
    #[test]
    fn renders_posts() {
        let out = format_feed_md(&parse_feed_response(&sample()));
        assert!(out.contains("Hello page fans!"));
        assert!(out.contains("Example Page shared a link."));
        assert!(out.contains("https://www.facebook.com/123/posts/1"));
        assert!(out.contains("(no text — added_photos post)"));
        let first = out.find("Hello page fans!").unwrap_or(usize::MAX);
        let second = out.find("Example Page shared a link.").unwrap_or(0);
        assert!(first < second, "the response order is kept");
    }

    #[test]
    fn empty_feed_message() {
        assert!(format_feed_md(&[]).contains("No posts"));
    }
}
