//! The Facebook account reader: identity, page feed, token status, cache refresh.
//!
//! Read-only: nothing is ever posted here.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Local, Utc};
use social_bot_domain::config::{Config, FEED_JSON_NAME};
use social_bot_domain::feed::FeedItem;
use social_bot_store::{Paths, feed_cache};

use crate::DestinationError;
use crate::base::{Account, AccountReader, RefreshResult};
use crate::facebook::api::{ApiError, FEED_FIELDS, GraphApi, token_status_from_debug};
use crate::facebook::feed::{format_feed_md, parse_feed_response};

/// The Graph reads the account utilities need, so tests can stand in.
#[async_trait]
trait ReaderGraph: std::fmt::Debug + Send + Sync {
    /// A page's basic identity.
    async fn page_info(&self, page_id: &str) -> Result<serde_json::Value, ApiError>;
    /// The token's owner.
    async fn me(&self) -> Result<serde_json::Value, ApiError>;
    /// Pages the credential can manage.
    async fn managed_pages(&self) -> Result<Vec<serde_json::Value>, ApiError>;
    /// The page's own feed, newest first.
    async fn page_feed(
        &self,
        page_id: &str,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, ApiError>;
    /// The token's `/debug_token` metadata.
    async fn debug_token(&self) -> Result<serde_json::Value, ApiError>;
}

#[async_trait]
impl ReaderGraph for GraphApi {
    async fn page_info(&self, page_id: &str) -> Result<serde_json::Value, ApiError> {
        self.get(page_id, &[("fields", "id,name".to_string())])
            .await
    }

    async fn me(&self) -> Result<serde_json::Value, ApiError> {
        self.get("me", &[("fields", "id,name".to_string())]).await
    }

    async fn managed_pages(&self) -> Result<Vec<serde_json::Value>, ApiError> {
        // A *user* token lists its pages via `/me/accounts`. A *page* token has
        // no such endpoint (code 100), so fall back to the owner itself.
        match self
            .get("me/accounts", &[("fields", "id,name,category".to_string())])
            .await
        {
            Ok(payload) => Ok(data_array(&payload)),
            Err(error) if error.code == Some(100) => {
                let me = self.me().await?;
                Ok(vec![serde_json::json!({
                    "id": string_field(&me, "id"),
                    "name": string_field(&me, "name"),
                    "category": "",
                })])
            }
            Err(error) => Err(error),
        }
    }

    async fn page_feed(
        &self,
        page_id: &str,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, ApiError> {
        let payload = self
            .get(
                &format!("{page_id}/feed"),
                &[
                    ("fields", FEED_FIELDS.to_string()),
                    ("limit", limit.to_string()),
                ],
            )
            .await?;
        Ok(data_array(&payload))
    }

    async fn debug_token(&self) -> Result<serde_json::Value, ApiError> {
        GraphApi::debug_token(self).await
    }
}

/// Reads a Facebook Page's own feed and identity.
#[derive(Debug, Clone)]
pub struct FacebookReader {
    /// Data paths (feed cache, media store).
    pub paths: Paths,
    /// The resolved configuration.
    pub config: Config,
    /// The Page token.
    pub token: String,
    /// The Graph client.
    pub api: GraphApi,
    /// The Graph reads, replaceable in tests.
    graph: Arc<dyn ReaderGraph>,
}

impl FacebookReader {
    /// Build a reader from config and an optional explicit token.
    #[must_use]
    pub fn new(paths: Paths, config: Config, token: Option<&str>) -> Self {
        let api = GraphApi::from_config(&config, token);
        let token = api.token.clone();
        let graph: Arc<dyn ReaderGraph> = Arc::new(api.clone());
        Self {
            paths,
            config,
            token,
            api,
            graph,
        }
    }

    #[cfg(test)]
    fn with_graph(paths: Paths, config: Config, graph: Arc<dyn ReaderGraph>) -> Self {
        let api = GraphApi::from_config(&config, None);
        let token = api.token.clone();
        Self {
            paths,
            config,
            token,
            api,
            graph,
        }
    }

    /// The configured Page id (empty when unset).
    #[must_use]
    pub fn account_id(&self) -> String {
        self.api.account_id.trim().to_string()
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
        let page_id = self.account_id();
        if page_id.is_empty() {
            return Err(DestinationError::refused(
                "facebook",
                "no page id: set destinations.facebook.account_id in config.yaml, \
                 pass --page-id, or run `whoami` to list the pages the token can manage",
            ));
        }
        Ok(page_id)
    }

    /// The override page id when given, else the configured one.
    fn page(&self, override_id: &str) -> Result<String, DestinationError> {
        let override_id = override_id.trim();
        if override_id.is_empty() {
            self.page_id()
        } else {
            Ok(override_id.to_string())
        }
    }

    /// True when both the token and the page id are present.
    #[must_use]
    pub fn configured(&self) -> bool {
        !self.token.is_empty() && !self.account_id().is_empty()
    }
}

fn string_field(value: &serde_json::Value, key: &str) -> String {
    match value.get(key) {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Number(number)) => number.to_string(),
        Some(serde_json::Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

fn data_array(payload: &serde_json::Value) -> Vec<serde_json::Value> {
    match payload.get("data") {
        Some(serde_json::Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

fn account_from(value: &serde_json::Value) -> Account {
    Account {
        id: string_field(value, "id"),
        name: string_field(value, "name"),
    }
}

#[async_trait]
impl AccountReader for FacebookReader {
    fn name(&self) -> &'static str {
        "facebook"
    }

    fn label(&self) -> &'static str {
        "Facebook"
    }

    async fn account(&self) -> Result<Account, DestinationError> {
        self.require_token()?;
        let page_id = self.page_id()?;
        let info = self.graph.page_info(&page_id).await?;
        Ok(account_from(&info))
    }

    async fn fetch_feed(
        &self,
        limit: usize,
        account_id: &str,
    ) -> Result<Vec<FeedItem>, DestinationError> {
        self.require_token()?;
        let page_id = self.page(account_id)?;
        let items = self.graph.page_feed(&page_id, limit).await?;
        Ok(parse_feed_response(&serde_json::json!({ "data": items })))
    }

    async fn token_status(&self) -> Result<serde_json::Value, DestinationError> {
        // A rejected token is reported as invalid rather than raised — that is
        // the thing being displayed. A network failure leaves `valid` unknown.
        self.require_token()?;
        match self.graph.debug_token().await {
            Ok(data) => Ok(token_status_from_debug(&data, Utc::now())),
            Err(error) => {
                let oauth = error.code == Some(190) || error.kind == "OAuthException";
                Ok(serde_json::json!({
                    "valid": if oauth { serde_json::Value::Bool(false) } else { serde_json::Value::Null },
                    "type": "",
                    "expires_at": serde_json::Value::Null,
                    "never_expires": false,
                    "expires_in_days": serde_json::Value::Null,
                    "scopes": [],
                    "error": error.message,
                }))
            }
        }
    }

    async fn identity(&self) -> Result<serde_json::Value, DestinationError> {
        self.require_token()?;
        Ok(self.graph.me().await?)
    }

    async fn accounts(&self) -> Result<Vec<Account>, DestinationError> {
        self.require_token()?;
        let pages = self.graph.managed_pages().await?;
        Ok(pages.iter().map(account_from).collect())
    }

    async fn feed_markdown(
        &self,
        limit: usize,
        account_id: &str,
    ) -> Result<String, DestinationError> {
        let items = self.fetch_feed(limit, account_id).await?;
        Ok(format_feed_md(&items))
    }

    async fn refresh(&self) -> Result<RefreshResult, DestinationError> {
        self.require_token()?;
        let page_id = self.page_id()?;
        let raw_items = self
            .graph
            .page_feed(&page_id, self.config.feed.limit)
            .await?;
        let items = parse_feed_response(&serde_json::json!({ "data": raw_items }));

        let directory = self.paths.feed_dir(&self.config);
        let html = render_cache_page(&items, &page_id, Utc::now());
        // `feed_cache::write` returns the page it rendered; the JSON sits beside it.
        let html_path = feed_cache::write(&directory, &items, &html).map_err(|error| {
            DestinationError::transport("facebook", format!("cannot write the feed cache: {error}"))
        })?;
        Ok(RefreshResult {
            count: items.len(),
            json_path: directory.join(FEED_JSON_NAME).display().to_string(),
            html_path: html_path.display().to_string(),
        })
    }
}

/// Load the cached feed items, or `None` when nothing is cached.
#[must_use]
pub fn load_cached_items(paths: &Paths, config: &Config) -> Option<Vec<FeedItem>> {
    match feed_cache::read(&paths.feed_dir(config)) {
        Ok(items) => items,
        Err(error) => {
            tracing::warn!(%error, "cannot read the cached feed");
            None
        }
    }
}

/// The standalone page written to `latest.html`.
///
/// The operator UI's own renderer lives in `social-bot-web`, which this crate
/// must not depend on, so the cached copy is a plain document generated from the
/// same items; the dashboard renders live from the cached JSON.
fn render_cache_page(items: &[FeedItem], page_id: &str, now: DateTime<Utc>) -> String {
    use std::fmt::Write as _;

    let title = if page_id.is_empty() { "Page" } else { page_id };
    let mut rows = String::new();
    for item in items {
        let created = match item.created {
            Some(created) => created
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M %Z")
                .to_string(),
            None => "(no timestamp)".to_string(),
        };
        rows.push_str("<article>");
        let author = escape(if item.from_name.is_empty() {
            "(page)"
        } else {
            &item.from_name
        });
        let _ = write!(rows, "<h2>{author} — {}</h2>", escape(&created));
        if item.text().is_empty() {
            let kind = if item.status_type.is_empty() {
                "media"
            } else {
                &item.status_type
            };
            let _ = write!(rows, "<p><em>(no text — {kind} post)</em></p>");
        } else {
            let _ = write!(rows, "<p>{}</p>", escape(item.text()));
        }
        if !item.image.is_empty() {
            let _ = write!(
                rows,
                "<p><img src=\"{}\" alt=\"\"></p>",
                escape(&item.image)
            );
        }
        if !item.permalink_url.is_empty() {
            let url = escape(&item.permalink_url);
            let _ = write!(rows, "<p><a href=\"{url}\">{url}</a></p>");
        }
        rows.push_str("</article>\n");
    }
    let generated = now
        .with_timezone(&Local)
        .format("%Y-%m-%d %H:%M %Z")
        .to_string();
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>Social Content Factory — {}</title></head><body>\
         <header><h1>{}</h1><p>{} most recent post(s) · cached {}</p></header>\
         <main>{rows}</main></body></html>\n",
        escape(title),
        escape(title),
        items.len(),
        escape(&generated)
    )
}

/// Escape text for HTML (the destination crate carries no HTML dependency).
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, MutexGuard};

    use super::*;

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

    /// The Graph reads a test reader received.
    #[derive(Debug, Default)]
    struct Calls {
        page_info: Vec<String>,
        me: usize,
        feed: Option<(String, usize)>,
    }

    #[derive(Debug, Clone, Default)]
    struct FakeGraph {
        calls: Arc<Mutex<Calls>>,
        items: Vec<serde_json::Value>,
        token_error: Option<(u16, &'static str)>,
    }

    impl FakeGraph {
        fn with_items(items: Vec<serde_json::Value>) -> Self {
            Self {
                items,
                ..Self::default()
            }
        }

        fn calls(&self) -> MutexGuard<'_, Calls> {
            match self.calls.lock() {
                Ok(guard) => guard,
                Err(poison) => panic!("calls lock poisoned: {poison}"),
            }
        }
    }

    #[async_trait]
    impl ReaderGraph for FakeGraph {
        async fn page_info(&self, page_id: &str) -> Result<serde_json::Value, ApiError> {
            self.calls().page_info.push(page_id.to_string());
            Ok(serde_json::json!({"id": page_id, "name": "Atento Education"}))
        }

        async fn me(&self) -> Result<serde_json::Value, ApiError> {
            self.calls().me += 1;
            Ok(serde_json::json!({"id": "1", "name": "Me"}))
        }

        async fn managed_pages(&self) -> Result<Vec<serde_json::Value>, ApiError> {
            Ok(vec![serde_json::json!({"id": "123", "name": "Page"})])
        }

        async fn page_feed(
            &self,
            page_id: &str,
            limit: usize,
        ) -> Result<Vec<serde_json::Value>, ApiError> {
            self.calls().feed = Some((page_id.to_string(), limit));
            Ok(self.items.clone())
        }

        async fn debug_token(&self) -> Result<serde_json::Value, ApiError> {
            match self.token_error {
                Some((code, message)) => Err(ApiError {
                    message: message.to_string(),
                    code: Some(i64::from(code)),
                    kind: String::new(),
                }),
                None => Ok(serde_json::json!({"is_valid": true, "expires_at": 0})),
            }
        }
    }

    fn raw() -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"id": "123_1", "message": "hi", "status_type": "mobile_status_update"}),
        ]
    }

    fn config() -> Config {
        let mut config = Config::default();
        config.destinations.facebook.account_id = "123".to_string();
        config.destinations.facebook.token = "tok".to_string();
        config.feed.limit = 5;
        config
    }

    fn reader(root: &std::path::Path, config: Config, graph: &FakeGraph) -> FacebookReader {
        let mut config = config;
        config.feed.dir = root.join("feed").display().to_string();
        FacebookReader::with_graph(Paths::new(root), config, Arc::new(graph.clone()))
    }

    fn temp_root() -> tempfile::TempDir {
        match tempfile::tempdir() {
            Ok(directory) => directory,
            Err(error) => panic!("cannot create a temp dir: {error}"),
        }
    }

    #[test]
    fn refresh_writes_the_cache() {
        let root = temp_root();
        let graph = FakeGraph::with_items(raw());
        let reader = reader(root.path(), config(), &graph);

        let result = match block_on(reader.refresh()) {
            Ok(result) => result,
            Err(error) => panic!("refresh failed: {error}"),
        };
        assert_eq!(result.count, 1);
        assert!(
            result.json_path.ends_with("latest.json"),
            "{}",
            result.json_path
        );
        assert!(
            result.html_path.ends_with("latest.html"),
            "{}",
            result.html_path
        );
        let html_file = root.path().join("feed/latest.html");
        let json_file = root.path().join("feed/latest.json");
        assert!(html_file.exists(), "{} missing", html_file.display());
        assert!(json_file.exists(), "{} missing", json_file.display());
        let html = match std::fs::read_to_string(&html_file) {
            Ok(text) => text,
            Err(error) => panic!("cannot read {}: {error}", html_file.display()),
        };
        assert!(html.contains("hi"), "{html}");
        assert_eq!(graph.calls().feed, Some(("123".to_string(), 5)));
    }

    #[test]
    fn load_cached_items_is_none_when_absent() {
        let root = temp_root();
        assert!(load_cached_items(&Paths::new(root.path()), &config()).is_none());
    }

    #[test]
    fn load_cached_items_parses_the_cache() {
        let root = temp_root();
        let mut config = config();
        config.feed.dir = root.path().join("feed").display().to_string();
        let feed_dir = root.path().join("feed");
        assert!(std::fs::create_dir_all(&feed_dir).is_ok());
        let raw = r#"[{"id": "123_1", "message": "hi", "status_type": "mobile_status_update"}]"#;
        assert!(std::fs::write(feed_dir.join("latest.json"), raw).is_ok());

        let Some(items) = load_cached_items(&Paths::new(root.path()), &config) else {
            panic!("cache not read");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].message, "hi");
    }

    #[test]
    fn token_status_without_a_token_is_refused() {
        let root = temp_root();
        let mut config = config();
        config.destinations.facebook.token = String::new();
        let graph = FakeGraph::default();
        let reader = reader(root.path(), config, &graph);
        assert!(matches!(
            block_on(reader.token_status()),
            Err(DestinationError::Refused { .. })
        ));
    }

    #[test]
    fn a_missing_page_id_is_refused() {
        let root = temp_root();
        let mut config = config();
        config.destinations.facebook.account_id = String::new();
        let graph = FakeGraph::with_items(raw());
        let reader = reader(root.path(), config, &graph);
        assert!(matches!(
            block_on(reader.refresh()),
            Err(DestinationError::Refused { .. })
        ));
    }

    #[test]
    fn reader_identity_accounts_and_feed_utilities() {
        let root = temp_root();
        let graph = FakeGraph::with_items(raw());
        let reader = reader(root.path(), config(), &graph);

        let identity = match block_on(reader.identity()) {
            Ok(value) => value,
            Err(error) => panic!("identity failed: {error}"),
        };
        assert_eq!(identity["name"], "Me");

        let accounts = match block_on(reader.accounts()) {
            Ok(accounts) => accounts,
            Err(error) => panic!("accounts failed: {error}"),
        };
        assert_eq!(
            accounts,
            vec![Account {
                id: "123".to_string(),
                name: "Page".to_string()
            }]
        );

        let account = match block_on(reader.account()) {
            Ok(account) => account,
            Err(error) => panic!("account failed: {error}"),
        };
        assert_eq!(account.name, "Atento Education");

        let markdown = match block_on(reader.feed_markdown(5, "")) {
            Ok(text) => text,
            Err(error) => panic!("feed failed: {error}"),
        };
        assert!(markdown.contains("hi"), "{markdown}");
    }

    #[test]
    fn reader_refresh_passes_the_token() {
        let root = temp_root();
        // The token is resolved by the caller; the reader keeps what it was built with.
        let reader = FacebookReader::new(Paths::new(root.path()), config(), Some("tok"));
        assert_eq!(reader.token, "tok");
        assert!(reader.configured());
    }

    #[test]
    fn an_oauth_token_error_reports_invalid() {
        let root = temp_root();
        let graph = FakeGraph {
            token_error: Some((190, "Session has expired")),
            ..FakeGraph::default()
        };
        let reader = reader(root.path(), config(), &graph);

        let status = match block_on(reader.token_status()) {
            Ok(status) => status,
            Err(error) => panic!("token status failed: {error}"),
        };
        assert_eq!(status["valid"], serde_json::Value::Bool(false));
        match status["error"].as_str() {
            Some(message) => assert!(message.contains("expired"), "{message}"),
            None => panic!("no error message: {status}"),
        }
    }

    #[test]
    fn a_network_token_error_leaves_validity_unknown() {
        let root = temp_root();
        let graph = FakeGraph {
            token_error: Some((0, "network error: timed out")),
            ..FakeGraph::default()
        };
        let reader = reader(root.path(), config(), &graph);

        let status = match block_on(reader.token_status()) {
            Ok(status) => status,
            Err(error) => panic!("token status failed: {error}"),
        };
        assert!(status["valid"].is_null());
        match status["error"].as_str() {
            Some(message) => assert!(message.contains("timed out"), "{message}"),
            None => panic!("no error message: {status}"),
        }
    }

    #[test]
    fn a_valid_token_is_never_expiring() {
        let root = temp_root();
        let graph = FakeGraph::default();
        let reader = reader(root.path(), config(), &graph);

        let status = match block_on(reader.token_status()) {
            Ok(status) => status,
            Err(error) => panic!("token status failed: {error}"),
        };
        assert_eq!(status["valid"], serde_json::Value::Bool(true));
        assert_eq!(status["never_expires"], serde_json::Value::Bool(true));
    }

    #[test]
    fn configured_needs_token_and_account() {
        let root = temp_root();
        let graph = FakeGraph::default();
        assert!(reader(root.path(), config(), &graph).configured());

        let mut config = config();
        config.destinations.facebook.account_id = String::new();
        assert!(!reader(root.path(), config, &graph).configured());
    }

    #[test]
    fn the_cached_page_escapes_user_text() {
        let items = parse_feed_response(&serde_json::json!({"data": [{
            "id": "1", "message": "<script>alert(1)</script>"
        }]}));
        let html = render_cache_page(&items, "123", Utc::now());
        assert!(!html.contains("<script>alert(1)</script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
    }
}
