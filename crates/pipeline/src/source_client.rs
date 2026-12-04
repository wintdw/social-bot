//! Fetching source documents with retries and backoff.

use std::time::Duration;

use social_bot_domain::config::Config;

/// The user agent used when the config leaves it empty.
pub const USER_AGENT: &str = "social-bot/0.1 (+content pipeline)";

/// A source fetch failed.
#[derive(Debug, Clone, thiserror::Error)]
pub enum SourceError {
    /// The request failed after every retry.
    #[error("{url}: {message}")]
    Request {
        /// The URL.
        url: String,
        /// What went wrong.
        message: String,
    },
    /// The response was not a success.
    #[error("{url}: HTTP {status}")]
    Status {
        /// The URL.
        url: String,
        /// The HTTP status.
        status: u16,
    },
    /// The response was not UTF-8 text.
    #[error("{url}: non-UTF-8 response")]
    Encoding {
        /// The URL.
        url: String,
    },
}

/// Fetch a source document, retrying with backoff.
///
/// # Errors
/// Returns [`SourceError`] when every attempt fails.
pub async fn fetch(config: &Config, url: &str) -> Result<String, SourceError> {
    let client = reqwest::Client::builder()
        .user_agent(resolved_user_agent(config))
        .timeout(Duration::from_secs_f64(
            config.blog.timeout_seconds.max(0.001),
        ))
        .build()
        .map_err(|error| SourceError::Request {
            url: url.to_string(),
            message: format!("client: {error}"),
        })?;
    let retries = config.blog.retries;
    let mut last: Option<SourceError> = None;
    for attempt in 0..=retries {
        match fetch_once(&client, url).await {
            Ok(text) => return Ok(text),
            Err(error) => {
                last = Some(error);
                if attempt < retries {
                    // The host is intermittently flaky; yield the runtime while
                    // waiting rather than blocking a worker thread.
                    tokio::time::sleep(backoff(attempt)).await;
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| SourceError::Request {
        url: url.to_string(),
        message: format!("failed to fetch {url}"),
    }))
}

/// Fetch a page for enrichment (title/excerpt/image).
///
/// # Errors
/// Returns [`SourceError`] when the request fails.
pub async fn fetch_page(config: &Config, url: &str) -> Result<String, SourceError> {
    fetch(config, url).await
}

/// The backoff before attempt `attempt` (Python waits `2 ** attempt` seconds).
#[must_use]
pub fn backoff(attempt: u32) -> Duration {
    // Cap the exponent so a pathological retry count cannot overflow.
    Duration::from_secs(1_u64 << attempt.min(6))
}

fn resolved_user_agent(config: &Config) -> String {
    let configured = config.blog.user_agent.trim();
    if configured.is_empty() {
        USER_AGENT.to_string()
    } else {
        configured.to_string()
    }
}

async fn fetch_once(client: &reqwest::Client, url: &str) -> Result<String, SourceError> {
    let response = client
        .get(url)
        .header("Accept", "application/xml,text/xml,application/rss+xml,*/*")
        .send()
        .await
        .map_err(|error| SourceError::Request {
            url: url.to_string(),
            message: format!("network error fetching {url}: {error}"),
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(SourceError::Status {
            url: url.to_string(),
            status: status.as_u16(),
        });
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| SourceError::Request {
            url: url.to_string(),
            message: format!("network error fetching {url}: {error}"),
        })?;
    String::from_utf8(bytes.to_vec()).map_err(|_| SourceError::Encoding {
        url: url.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_exponentially_and_is_capped() {
        assert_eq!(backoff(0), Duration::from_secs(1));
        assert_eq!(backoff(1), Duration::from_secs(2));
        assert_eq!(backoff(2), Duration::from_secs(4));
        assert_eq!(backoff(40), Duration::from_secs(64));
    }

    #[test]
    fn an_empty_user_agent_falls_back_to_the_default() {
        let mut config = Config::default();
        config.blog.user_agent = "   ".to_string();
        assert_eq!(resolved_user_agent(&config), USER_AGENT);
        config.blog.user_agent = "custom/1".to_string();
        assert_eq!(resolved_user_agent(&config), "custom/1");
    }
}
