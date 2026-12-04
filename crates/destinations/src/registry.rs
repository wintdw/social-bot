//! The destination registry — the one seam the platform-agnostic core touches.

use std::sync::Arc;

use social_bot_domain::config::Config;

use crate::DestinationError;
use crate::base::{AccountReader, Publisher};

/// Every known destination name, registry order (facebook first).
#[must_use]
pub fn names() -> Vec<&'static str> {
    vec!["facebook", "linkedin"]
}

/// The human-facing label for a name (falls back to the name).
#[must_use]
pub fn label_for(name: &str) -> String {
    match name {
        "facebook" => "Facebook".to_string(),
        "linkedin" => "LinkedIn".to_string(),
        other => other.to_string(),
    }
}

/// Labels for several names, in order.
#[must_use]
pub fn labels_for(names: &[String]) -> Vec<String> {
    names.iter().map(|name| label_for(name)).collect()
}

/// Destinations a new draft is routed to (`publish.destinations`).
#[must_use]
pub fn enabled_names(config: &Config) -> Vec<String> {
    config.publish.destinations.clone()
}

/// Destinations that can publish a video (Reel or feed video).
#[must_use]
pub fn video_names() -> Vec<&'static str> {
    vec!["facebook"]
}

/// A destination's post-body cap, 0 when it has none.
#[must_use]
pub fn text_limit(name: &str) -> usize {
    match name {
        "linkedin" => 3000,
        _ => 0,
    }
}

/// Build the publisher for a name.
///
/// # Errors
/// Returns [`DestinationError`] for an unknown destination.
pub fn publisher_for(
    name: &str,
    paths: &social_bot_store::Paths,
    config: &Config,
    token: Option<&str>,
) -> Result<Arc<dyn Publisher>, DestinationError> {
    match name {
        "facebook" => Ok(Arc::new(crate::facebook::FacebookPublisher::new(
            paths.clone(),
            config.clone(),
            token,
        ))),
        "linkedin" => Ok(Arc::new(crate::linkedin::LinkedInPublisher::new(
            config.clone(),
        ))),
        other => Err(DestinationError::refused(
            "registry",
            format!("unknown destination {other:?}"),
        )),
    }
}

/// The account reader for a destination, or `None` if it has none.
#[must_use]
pub fn reader_for(
    name: &str,
    paths: &social_bot_store::Paths,
    config: &Config,
    token: Option<&str>,
) -> Option<Arc<dyn AccountReader>> {
    match name {
        "facebook" => Some(Arc::new(crate::facebook::FacebookReader::new(
            paths.clone(),
            config.clone(),
            token,
        ))),
        _ => None,
    }
}

/// The reader for the first enabled destination that has one.
#[must_use]
pub fn default_reader(
    paths: &social_bot_store::Paths,
    config: &Config,
    token: Option<&str>,
) -> Option<Arc<dyn AccountReader>> {
    enabled_names(config)
        .iter()
        .find_map(|name| reader_for(name, paths, config, token))
}

/// The first registered reader, ignoring publish routing.
#[must_use]
pub fn first_reader(
    paths: &social_bot_store::Paths,
    config: &Config,
    token: Option<&str>,
) -> Option<Arc<dyn AccountReader>> {
    reader_for("facebook", paths, config, token)
}

/// The first publisher that can post raw content.
#[must_use]
pub fn direct_publisher(
    paths: &social_bot_store::Paths,
    config: &Config,
    token: Option<&str>,
) -> Option<Arc<dyn Publisher>> {
    let publisher = publisher_for("facebook", paths, config, token).ok()?;
    publisher.supports_direct().then_some(publisher)
}

/// Per-destination status for the operator UI.
#[must_use]
pub fn describe_all(paths: &social_bot_store::Paths, config: &Config) -> Vec<serde_json::Value> {
    let enabled = enabled_names(config);
    names()
        .into_iter()
        .filter_map(|name| publisher_for(name, paths, config, None).ok())
        .map(|publisher| {
            serde_json::json!({
                "name": publisher.name(),
                "label": publisher.label(),
                "enabled": enabled.iter().any(|candidate| candidate == publisher.name()),
                "configured": publisher.configured(),
            })
        })
        .collect()
}

/// The linkin-bot gateway status for the operator UI (never fails).
pub async fn linkedin_status(
    paths: &social_bot_store::Paths,
    config: &Config,
    timeout: Option<std::time::Duration>,
) -> serde_json::Value {
    crate::linkedin::status::get_status(paths, config, timeout).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> social_bot_store::Paths {
        social_bot_store::Paths::new("/tmp/social-bot-registry-test")
    }

    #[test]
    fn names_labels_and_registry_order() {
        assert_eq!(names(), vec!["facebook", "linkedin"]);
        assert_eq!(label_for("facebook"), "Facebook");
        assert_eq!(label_for("linkedin"), "LinkedIn");
        // An unknown name falls back to the name itself.
        assert_eq!(label_for("mastodon"), "mastodon");
        assert_eq!(
            labels_for(&["facebook".to_string(), "linkedin".to_string()]),
            vec!["Facebook".to_string(), "LinkedIn".to_string()]
        );
    }

    #[test]
    fn enabled_names_follows_publish_routing() {
        let mut config = Config::default();
        assert_eq!(
            enabled_names(&config),
            vec!["facebook".to_string(), "linkedin".to_string()]
        );
        config.publish.destinations = vec!["facebook".to_string()];
        assert_eq!(enabled_names(&config), vec!["facebook".to_string()]);
    }

    #[test]
    fn only_facebook_has_a_reader() {
        let config = Config::default();
        let reader = reader_for("facebook", &paths(), &config, None);
        assert_eq!(reader.map(|reader| reader.label()), Some("Facebook"));
        assert!(reader_for("linkedin", &paths(), &config, None).is_none());
        assert!(reader_for("mastodon", &paths(), &config, None).is_none());
    }

    #[test]
    fn default_reader_is_first_enabled_with_a_reader() {
        let mut config = Config::default();
        assert_eq!(
            default_reader(&paths(), &config, None).map(|reader| reader.name()),
            Some("facebook")
        );
        config.publish.destinations = vec!["linkedin".to_string()];
        assert!(default_reader(&paths(), &config, None).is_none());
    }

    #[test]
    fn first_reader_ignores_publish_routing() {
        // whoami/feed/refresh are account utilities, not routing decisions.
        let mut config = Config::default();
        config.publish.destinations = vec!["linkedin".to_string()];
        assert!(default_reader(&paths(), &config, None).is_none());
        assert_eq!(
            first_reader(&paths(), &config, None).map(|reader| reader.name()),
            Some("facebook")
        );
    }

    #[test]
    fn direct_publisher_is_the_first_direct_capable() {
        let mut config = Config::default();
        config.publish.destinations = vec!["linkedin".to_string()];
        assert_eq!(
            direct_publisher(&paths(), &config, None).map(|publisher| publisher.name()),
            Some("facebook")
        );
    }

    #[test]
    fn describe_all_reports_every_destination() {
        let config = Config::default();
        let described = describe_all(&paths(), &config);
        let names: Vec<&str> = described
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .collect();
        assert_eq!(names, vec!["facebook", "linkedin"]);
    }

    #[test]
    fn an_unknown_publisher_is_refused() {
        let config = Config::default();
        assert!(publisher_for("mastodon", &paths(), &config, None).is_err());
    }

    #[test]
    fn text_limits_are_per_destination() {
        assert_eq!(text_limit("linkedin"), 3000);
        assert_eq!(text_limit("facebook"), 0);
        assert_eq!(video_names(), vec!["facebook"]);
    }
}
