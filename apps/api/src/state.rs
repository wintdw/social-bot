//! Runtime scheduler state, the health and metrics views, and the two seams the
//! routes depend on.
//!
//! [`Backend`] is everything the HTTP layer needs from the pipeline and the
//! account reader; [`Views`] is the pure HTML rendering the `social-bot-web`
//! crate provides. Both are traits so a route test can drive the router with a
//! fake without touching the network or the real data tree, and so the
//! composition root in [`crate`] is the only place the concrete types meet.
//!
//! Everything the scheduler state needs is also kept as pure functions taking
//! an injected `now`, so none of it requires a bound port to test.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Local, NaiveDateTime};
use serde_json::{Map, Value, json};
use social_bot_destinations::base::{Account, AccountReader, RefreshResult};
use social_bot_domain::config::Config;
use social_bot_domain::drafts::{Draft, State};
use social_bot_domain::feed::FeedItem;
use social_bot_domain::schedule::{
    current_slot, due_destinations, due_slot, next_post_at, next_run_at, seconds_until, slot_time,
};
use social_bot_pipeline::pipeline::EditRequest;
use social_bot_pipeline::{Pipeline, PipelineError, PublishOutcome, ScanResult, ScheduledOutcome};
use social_bot_store::Paths;
use social_bot_web::{DraftListOptions, DraftOptions};

/// The default refresh slots when the caller passes none.
pub const DEFAULT_REFRESH_TIMES: [&str; 2] = ["07:00", "19:00"];
/// The default scan slot when neither the caller nor the config sets one.
pub const DEFAULT_SCAN_TIMES: [&str; 1] = ["06:00"];

/// Paging defaults for the review list.
pub const REVIEW_PER_PAGE: usize = 20;
/// The largest page an operator may request.
pub const REVIEW_MAX_PER_PAGE: usize = 200;

/// How long shutdown waits for an in-flight publish before cancelling.
pub const DRAIN_TIMEOUT_SECONDS: f64 = social_bot_store::media::UPLOAD_TIMEOUT_SECONDS + 30.0;

/// The restart-durable scheduler state file (a sibling of the review dir).
pub const STATE_NAME: &str = "state.json";

/// The loops `/ready` treats as the heartbeat of the service.
pub const SCHEDULER_LOOPS: [&str; 2] = ["refresh", "scan"];

/// Stable issue kinds; Grafana alerts on `social_bot_issue{kind="..."}`.
pub const TOKEN_INVALID: &str = "token_invalid";
/// The token readout has not been refreshed in a long time.
pub const TOKEN_CHECK_STALE: &str = "token_check_stale";
/// The last feed refresh failed.
pub const REFRESH_FAILED: &str = "refresh_failed";
/// No feed refresh has finished recently.
pub const REFRESH_STALE: &str = "refresh_stale";
/// The last source scan failed.
pub const SCAN_FAILED: &str = "scan_failed";
/// No source scan has finished recently.
pub const SCAN_STALE: &str = "scan_stale";
/// The last posting run recorded a failure.
pub const POST_FAILED: &str = "post_failed";
/// The `LinkedIn` gateway cannot be reached.
pub const LINKEDIN_GATEWAY_DOWN: &str = "linkedin_gateway_down";
/// The `LinkedIn` gateway is reachable but its session is not connected.
pub const LINKEDIN_SESSION_DEAD: &str = "linkedin_session_dead";
/// Approved drafts are waiting while nothing public has posted.
pub const POSTING_SILENT: &str = "posting_silent";

/// Every issue kind [`health_view`] can emit, in one place.
pub const HEALTH_ISSUE_KINDS: [&str; 10] = [
    TOKEN_INVALID,
    TOKEN_CHECK_STALE,
    REFRESH_FAILED,
    REFRESH_STALE,
    SCAN_FAILED,
    SCAN_STALE,
    POST_FAILED,
    LINKEDIN_GATEWAY_DOWN,
    LINKEDIN_SESSION_DEAD,
    POSTING_SILENT,
];

/// A readout older than this means its loop stopped working.
pub const TOKEN_STALE_AFTER: chrono::Duration = chrono::Duration::hours(36);
/// A finished run older than this means its loop stopped working.
pub const RUN_STALE_AFTER: chrono::Duration = chrono::Duration::hours(36);

/// A boxed future, the shape an object-safe async trait method returns.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A service operation failed, classified by the HTTP answer it deserves.
#[derive(Debug)]
pub enum ServiceError {
    /// The thing asked for does not exist (404).
    NotFound(String),
    /// The request is not valid in the current state (400).
    Refused(String),
    /// A destination refused or failed the send (502).
    Destination(String),
    /// A local failure the operator can only retry (500).
    Failed(String),
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(message)
            | Self::Refused(message)
            | Self::Destination(message)
            | Self::Failed(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ServiceError {}

impl From<PipelineError> for ServiceError {
    fn from(error: PipelineError) -> Self {
        match error {
            PipelineError::NotFound(message) => Self::NotFound(message),
            PipelineError::Refused(message) => Self::Refused(message),
            PipelineError::Domain(error) => Self::Refused(error.to_string()),
            PipelineError::Destination(error) => Self::Destination(error.to_string()),
            other => Self::Failed(other.to_string()),
        }
    }
}

impl From<social_bot_destinations::DestinationError> for ServiceError {
    fn from(error: social_bot_destinations::DestinationError) -> Self {
        Self::Destination(error.to_string())
    }
}

/// Everything the HTTP layer needs from the pipeline and the account reader.
pub trait Backend: Send + Sync + 'static {
    /// The resolved configuration.
    fn config(&self) -> &Config;
    /// The data paths.
    fn paths(&self) -> &Paths;
    /// The dashboard and `/api/status` snapshot.
    fn status(&self) -> Result<Value, ServiceError>;
    /// Drafts, newest first, optionally filtered to `states`.
    fn list_drafts(&self, states: Option<&[State]>) -> Result<Vec<Draft>, ServiceError>;
    /// One draft by id.
    fn get_draft(&self, id: &str) -> Result<Option<Draft>, ServiceError>;
    /// The poster's own ordered queue.
    fn scheduled_queue(&self) -> Result<Vec<Draft>, ServiceError>;
    /// The publish audit records, oldest first.
    fn list_published(&self) -> Result<Vec<Value>, ServiceError>;
    /// True when the draft's image is not the source's own cover.
    fn image_is_generated(&self, draft: &Draft) -> bool;
    /// Save caption and other compose edits.
    fn edit_draft(&self, id: &str, request: &EditRequest) -> Result<Draft, ServiceError>;
    /// Approve a written draft.
    fn approve_draft(&self, id: &str) -> Result<Draft, ServiceError>;
    /// Return an approved draft to `ai_draft`.
    fn unapprove_draft(&self, id: &str) -> Result<Draft, ServiceError>;
    /// Throw a draft away.
    fn reject_draft(&self, id: &str) -> Result<Draft, ServiceError>;
    /// Persist a full or partial manual queue order.
    fn set_queue_order(&self, ids: &[String]) -> Result<Vec<Draft>, ServiceError>;
    /// Move one approved draft in the queue.
    fn move_in_queue(&self, id: &str, direction: &str) -> Result<Vec<Draft>, ServiceError>;
    /// Clear every manual queue position.
    fn reset_queue_order(&self) -> Result<usize, ServiceError>;
    /// The per-destination slot map.
    fn post_schedule(&self) -> BTreeMap<String, Vec<String>>;
    /// The per-destination skipped weekdays (Mon=0..Sun=6).
    fn destination_skip_days(&self) -> Result<BTreeMap<String, Vec<u8>>, ServiceError>;
    /// Days until the interval gate lifts for a destination.
    fn interval_remaining(&self, destination: Option<&str>) -> i64;
    /// Read the persisted runtime scheduler state.
    fn read_runtime_state(&self) -> Result<Value, ServiceError>;
    /// Persist the runtime scheduler state.
    fn write_runtime_state(&self, state: &Value) -> Result<(), ServiceError>;
    /// The cached page feed, when anything is cached.
    fn cached_feed(&self) -> Result<Option<Vec<FeedItem>>, ServiceError>;
    /// True when a feed-capable destination is configured.
    fn has_reader(&self) -> bool;
    /// The reader's registry name (for the token readout).
    fn reader_name(&self) -> Option<String>;
    /// The reader's human label (for the feed panel title).
    fn reader_label(&self) -> Option<String>;
    /// Fetch the feed and write the cache.
    fn refresh(&self) -> BoxFuture<'_, Result<RefreshResult, ServiceError>>;
    /// The account identity (the dashboard's page name).
    fn account(&self) -> BoxFuture<'_, Result<Account, ServiceError>>;
    /// Token introspection for the dashboard's Token panel.
    fn token_status(&self) -> BoxFuture<'_, Result<Value, ServiceError>>;
    /// Fetch every source and queue unseen items.
    fn scan_sources(&self) -> BoxFuture<'_, Result<ScanResult, ServiceError>>;
    /// Post one draft now.
    fn publish_draft<'a>(
        &'a self,
        id: &'a str,
        private: bool,
        manual: bool,
        destination: Option<&'a str>,
        dry_run: bool,
    ) -> BoxFuture<'a, Result<PublishOutcome, ServiceError>>;
    /// Drain approved drafts at a slot, optionally for one destination.
    fn publish_scheduled<'a>(
        &'a self,
        destination: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScheduledOutcome, ServiceError>>;
    /// Put a draft's source cover back after a plate replaced it.
    fn restore_source_image<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Draft, ServiceError>>;
    /// The linkin-bot gateway readout (never fails).
    fn linkedin_status(&self) -> BoxFuture<'_, Value>;
}

/// The concrete backend: the content pipeline plus the account reader.
#[derive(Clone)]
pub struct Services {
    /// The content pipeline.
    pub pipeline: Arc<Pipeline>,
    /// The feed-capable account reader, when one is configured.
    pub reader: Option<Arc<dyn AccountReader>>,
}

impl Services {
    /// Build the backend from a pipeline, resolving the reader's token the same
    /// way the CLI does.
    #[must_use]
    pub fn new(pipeline: Arc<Pipeline>) -> Self {
        let token =
            social_bot_domain::config::resolve_token("facebook", &pipeline.config, None, |key| {
                std::env::var(key).ok()
            });
        let token = if token.trim().is_empty() {
            None
        } else {
            Some(token)
        };
        let reader = social_bot_destinations::registry::default_reader(
            &pipeline.paths,
            &pipeline.config,
            token.as_deref(),
        );
        Self { pipeline, reader }
    }

    fn account_reader(&self) -> Result<&Arc<dyn AccountReader>, ServiceError> {
        self.reader
            .as_ref()
            .ok_or_else(|| ServiceError::Refused("no feed-capable destination is enabled".into()))
    }
}

impl Backend for Services {
    fn config(&self) -> &Config {
        &self.pipeline.config
    }

    fn paths(&self) -> &Paths {
        &self.pipeline.paths
    }

    fn status(&self) -> Result<Value, ServiceError> {
        self.pipeline.status().map_err(Into::into)
    }

    fn list_drafts(&self, states: Option<&[State]>) -> Result<Vec<Draft>, ServiceError> {
        self.pipeline.list_drafts(states).map_err(Into::into)
    }

    fn get_draft(&self, id: &str) -> Result<Option<Draft>, ServiceError> {
        self.pipeline.get_draft(id).map_err(Into::into)
    }

    fn scheduled_queue(&self) -> Result<Vec<Draft>, ServiceError> {
        self.pipeline.scheduled_queue().map_err(Into::into)
    }

    fn list_published(&self) -> Result<Vec<Value>, ServiceError> {
        self.pipeline.list_published().map_err(Into::into)
    }

    fn image_is_generated(&self, draft: &Draft) -> bool {
        self.pipeline.image_is_generated(draft)
    }

    fn edit_draft(&self, id: &str, request: &EditRequest) -> Result<Draft, ServiceError> {
        self.pipeline.edit_draft(id, request).map_err(Into::into)
    }

    fn approve_draft(&self, id: &str) -> Result<Draft, ServiceError> {
        self.pipeline.approve_draft(id).map_err(Into::into)
    }

    fn unapprove_draft(&self, id: &str) -> Result<Draft, ServiceError> {
        self.pipeline.unapprove_draft(id).map_err(Into::into)
    }

    fn reject_draft(&self, id: &str) -> Result<Draft, ServiceError> {
        self.pipeline.reject_draft(id).map_err(Into::into)
    }

    fn set_queue_order(&self, ids: &[String]) -> Result<Vec<Draft>, ServiceError> {
        self.pipeline.set_queue_order(ids).map_err(Into::into)
    }

    fn move_in_queue(&self, id: &str, direction: &str) -> Result<Vec<Draft>, ServiceError> {
        self.pipeline
            .move_in_queue(id, direction)
            .map_err(Into::into)
    }

    fn reset_queue_order(&self) -> Result<usize, ServiceError> {
        self.pipeline.reset_queue_order().map_err(Into::into)
    }

    fn post_schedule(&self) -> BTreeMap<String, Vec<String>> {
        self.pipeline.post_schedule()
    }

    fn destination_skip_days(&self) -> Result<BTreeMap<String, Vec<u8>>, ServiceError> {
        self.pipeline.destination_skip_days().map_err(Into::into)
    }

    fn interval_remaining(&self, destination: Option<&str>) -> i64 {
        self.pipeline.interval_remaining(destination)
    }

    fn read_runtime_state(&self) -> Result<Value, ServiceError> {
        self.pipeline.read_runtime_state().map_err(Into::into)
    }

    fn write_runtime_state(&self, state: &Value) -> Result<(), ServiceError> {
        self.pipeline.write_runtime_state(state).map_err(Into::into)
    }

    fn cached_feed(&self) -> Result<Option<Vec<FeedItem>>, ServiceError> {
        social_bot_store::feed_cache::read(&self.pipeline.paths.feed_dir(&self.pipeline.config))
            .map_err(|error| ServiceError::Failed(error.to_string()))
    }

    fn has_reader(&self) -> bool {
        self.reader.is_some()
    }

    fn reader_name(&self) -> Option<String> {
        self.reader.as_ref().map(|reader| reader.name().to_string())
    }

    fn reader_label(&self) -> Option<String> {
        self.reader
            .as_ref()
            .map(|reader| reader.label().to_string())
    }

    fn refresh(&self) -> BoxFuture<'_, Result<RefreshResult, ServiceError>> {
        Box::pin(async move {
            let reader = self.account_reader()?;
            reader
                .refresh()
                .await
                .map_err(|error| ServiceError::Destination(error.to_string()))
        })
    }

    fn account(&self) -> BoxFuture<'_, Result<Account, ServiceError>> {
        Box::pin(async move {
            let reader = self.account_reader()?;
            reader
                .account()
                .await
                .map_err(|error| ServiceError::Destination(error.to_string()))
        })
    }

    fn token_status(&self) -> BoxFuture<'_, Result<Value, ServiceError>> {
        Box::pin(async move {
            let reader = self.account_reader()?;
            reader
                .token_status()
                .await
                .map_err(|error| ServiceError::Destination(error.to_string()))
        })
    }

    fn scan_sources(&self) -> BoxFuture<'_, Result<ScanResult, ServiceError>> {
        Box::pin(async move { self.pipeline.scan_sources().await.map_err(Into::into) })
    }

    fn publish_draft<'a>(
        &'a self,
        id: &'a str,
        private: bool,
        manual: bool,
        destination: Option<&'a str>,
        dry_run: bool,
    ) -> BoxFuture<'a, Result<PublishOutcome, ServiceError>> {
        Box::pin(async move {
            if dry_run {
                return self.describe_draft(id, destination);
            }
            self.pipeline
                .publish_draft_to(id, private, manual, destination)
                .await
                .map_err(Into::into)
        })
    }

    fn publish_scheduled<'a>(
        &'a self,
        destination: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScheduledOutcome, ServiceError>> {
        Box::pin(async move {
            self.pipeline
                .publish_scheduled_for(destination, None)
                .await
                .map_err(Into::into)
        })
    }

    fn restore_source_image<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Draft, ServiceError>> {
        Box::pin(async move {
            self.pipeline
                .restore_source_image(id)
                .await
                .map_err(Into::into)
        })
    }

    fn linkedin_status(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            social_bot_destinations::registry::linkedin_status(
                &self.pipeline.paths,
                &self.pipeline.config,
                Some(std::time::Duration::from_secs(5)),
            )
            .await
        })
    }
}

impl Services {
    /// What a dry run would send, without sending anything.
    fn describe_draft(
        &self,
        id: &str,
        destination: Option<&str>,
    ) -> Result<PublishOutcome, ServiceError> {
        let draft = self
            .pipeline
            .get_draft(id)?
            .ok_or_else(|| ServiceError::NotFound(format!("no draft {id:?}")))?;
        let names: Vec<String> = match destination {
            Some(name) => vec![name.to_string()],
            None => draft.destinations.clone(),
        };
        let token = social_bot_domain::config::resolve_token(
            "facebook",
            &self.pipeline.config,
            None,
            |key| std::env::var(key).ok(),
        );
        let token = if token.trim().is_empty() {
            None
        } else {
            Some(token)
        };
        let mut results = Vec::new();
        let mut errors = Vec::new();
        for name in names {
            match social_bot_destinations::registry::publisher_for(
                &name,
                &self.pipeline.paths,
                &self.pipeline.config,
                token.as_deref(),
            ) {
                Ok(publisher) => results.push(social_bot_destinations::base::PublishResult {
                    destination: name,
                    post_id: String::new(),
                    permalink: publisher.describe(&draft),
                    private: self.pipeline.config.publish.private,
                }),
                Err(error) => errors.push((name, error.to_string())),
            }
        }
        Ok(PublishOutcome {
            results,
            errors,
            private: self.pipeline.config.publish.private,
        })
    }
}

/// One dashboard render request.
pub struct DashboardView<'a> {
    /// The `/api/status` snapshot.
    pub stats: &'a Value,
    /// The refresh runtime.
    pub refresh: &'a Value,
    /// The scan runtime.
    pub scan: &'a Value,
    /// The posting runtime.
    pub post: &'a Value,
    /// The token runtime.
    pub token: &'a Value,
    /// The health report.
    pub health: &'a Value,
    /// The cached feed rendered as a fragment.
    pub feed_section: &'a str,
    /// The feed panel title.
    pub feed_label: &'a str,
    /// How many feed items are shown.
    pub feed_count: usize,
    /// The account the dashboard is for.
    pub account_label: &'a str,
    /// A flash message.
    pub message: &'a str,
}

/// One status-page render request.
pub struct StatusView<'a> {
    /// The `/api/status` snapshot.
    pub stats: &'a Value,
    /// The refresh runtime.
    pub refresh: &'a Value,
    /// The scan runtime.
    pub scan: &'a Value,
    /// The posting runtime.
    pub post: &'a Value,
    /// The token runtime.
    pub token: &'a Value,
    /// The `LinkedIn` gateway readout.
    pub linkedin: &'a Value,
    /// The health report.
    pub health: &'a Value,
}

/// The pure HTML renderers the routes call.
pub trait Views: Send + Sync + 'static {
    /// The site icon.
    fn favicon(&self) -> String;
    /// The dashboard.
    fn dashboard(&self, config: &Config, view: &DashboardView<'_>) -> String;
    /// The post queue.
    fn queue(&self, queue: &[Draft], post: Option<&Value>, message: &str, private: bool) -> String;
    /// The publish audit log.
    fn publish(&self, records: &[Value], private: bool) -> String;
    /// The status page.
    fn status(&self, config: &Config, view: &StatusView<'_>) -> String;
    /// The review queue list.
    fn drafts(&self, drafts: &[Draft], config: &Config, options: &DraftListOptions) -> String;
    /// One draft's detail page.
    fn draft(&self, draft: &Draft, config: &Config, options: &DraftOptions) -> String;
    /// A standalone notice page.
    fn message(&self, title: &str, message: &str, back: &str, back_label: &str) -> String;
    /// The cached feed as a fragment.
    fn feed_section(&self, items: &[FeedItem], config: &Config) -> String;
}

/// The real views: forwards to the `social-bot-web` renderers.
#[derive(Debug, Clone, Copy, Default)]
pub struct HtmlViews;

impl Views for HtmlViews {
    fn favicon(&self) -> String {
        social_bot_web::ui::favicon_svg()
    }

    fn dashboard(&self, config: &Config, view: &DashboardView<'_>) -> String {
        social_bot_web::render_dashboard(
            config,
            view.stats,
            view.refresh,
            view.scan,
            Some(view.post),
            Some(view.token),
            Some(view.health),
            view.feed_section,
            view.feed_label,
            view.feed_count,
            view.account_label,
            view.message,
            config.publish.private,
        )
    }

    fn queue(&self, queue: &[Draft], post: Option<&Value>, message: &str, private: bool) -> String {
        social_bot_web::render_queue(queue, post, message, private)
    }

    fn publish(&self, records: &[Value], private: bool) -> String {
        social_bot_web::render_publish(records, private)
    }

    fn status(&self, config: &Config, view: &StatusView<'_>) -> String {
        social_bot_web::render_status(
            view.stats,
            view.refresh,
            view.scan,
            Some(view.post),
            Some(view.token),
            Some(view.linkedin),
            Some(view.health),
            config.publish.private,
        )
    }

    fn drafts(&self, drafts: &[Draft], config: &Config, options: &DraftListOptions) -> String {
        social_bot_web::render_drafts_html(drafts, config, options)
    }

    fn draft(&self, draft: &Draft, config: &Config, options: &DraftOptions) -> String {
        social_bot_web::render_draft_html(draft, config, options)
    }

    fn message(&self, title: &str, message: &str, back: &str, back_label: &str) -> String {
        social_bot_web::render_message(title, message, back, back_label)
    }

    fn feed_section(&self, items: &[FeedItem], config: &Config) -> String {
        social_bot_web::render_feed_section(items, config)
    }
}

/// The in-memory scheduler state, shared by the routes and the loops.
#[derive(Debug, Clone, Default)]
pub struct RuntimeState {
    inner: Arc<Mutex<RuntimeData>>,
    drain: Arc<tokio::sync::Notify>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
    scan_lock: Arc<tokio::sync::Mutex<()>>,
    post_lock: Arc<tokio::sync::Mutex<()>>,
}

/// The mutable half of [`RuntimeState`].
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag mirrors one independent scheduler field of the Python state"
)]
#[derive(Debug, Clone, Default)]
pub struct RuntimeData {
    /// A refresh is running.
    pub busy: bool,
    /// When the running refresh started.
    pub last_started: Option<NaiveDateTime>,
    /// When the last refresh finished.
    pub last_finished: Option<NaiveDateTime>,
    /// Whether the last refresh succeeded.
    pub last_ok: Option<bool>,
    /// The last refresh's error.
    pub last_error: Option<String>,
    /// The refresh slot that last ran.
    pub last_slot: Option<String>,
    /// A scan is running.
    pub scan_busy: bool,
    /// When the running scan started.
    pub scan_started: Option<NaiveDateTime>,
    /// When the last scan finished.
    pub scan_finished: Option<NaiveDateTime>,
    /// Whether the last scan succeeded.
    pub scan_ok: Option<bool>,
    /// The last scan's error.
    pub scan_error: Option<String>,
    /// The scan slot that last ran.
    pub scan_slot: Option<String>,
    /// Drafts queued by the last scan.
    pub last_added: Option<usize>,
    /// A posting run is in flight.
    pub post_busy: bool,
    /// When the running drain started.
    pub post_started: Option<NaiveDateTime>,
    /// When the last drain finished.
    pub post_finished: Option<NaiveDateTime>,
    /// Whether the last drain had no failures.
    pub post_ok: Option<bool>,
    /// The last drain's failure summary.
    pub post_error: Option<String>,
    /// How many drafts failed in the last drain.
    pub post_errors: Option<usize>,
    /// Per-destination slot markers (`name -> "YYYY-MM-DD HH:MM"`, or None).
    pub post_slot: BTreeMap<String, Option<String>>,
    /// Drafts sent by the last drain.
    pub last_posted: Option<usize>,
    /// The timed poster is paused.
    pub post_paused: bool,
    /// The account's display name.
    pub page_name: Option<String>,
    /// The token readout.
    pub token_status: Option<Value>,
    /// The token readout's error.
    pub token_error: Option<String>,
    /// When the token was last introspected.
    pub token_checked: Option<NaiveDateTime>,
    /// Which destination the token belongs to.
    pub token_destination: Option<String>,
    /// A token check is running.
    pub token_busy: bool,
    /// Shutdown is in progress.
    pub shutting_down: bool,
    /// Publishes currently in flight.
    pub inflight_publishes: usize,
    /// Liveness of each scheduler loop, by name.
    pub loops: BTreeMap<String, bool>,
}

impl RuntimeState {
    /// A fresh state with nothing in flight.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Lock the state. A poisoned lock still yields the data: every field is a
    /// plain value and no invariant spans two of them, so there is nothing to
    /// be inconsistent.
    pub fn read(&self) -> MutexGuard<'_, RuntimeData> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// The restart-durable slice, as JSON.
    #[must_use]
    pub fn snapshot(&self) -> Value {
        runtime_state_snapshot(&self.read())
    }

    /// Restore a snapshot into this state.
    pub fn restore(&self, data: &Value) {
        apply_runtime_state(&mut self.read(), data);
    }

    /// Persist the snapshot through the backend.
    pub fn persist(&self, backend: &dyn Backend) {
        if let Err(error) = backend.write_runtime_state(&self.snapshot()) {
            tracing::error!(%error, "cannot persist scheduler state");
        }
    }

    /// Mark one loop alive or dead.
    pub fn mark_loop(&self, name: &str, alive: bool) {
        self.read().loops.insert(name.to_string(), alive);
    }

    /// Serialize refresh runs (the job itself sets the visible `busy` flag).
    pub async fn lock_refresh(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.refresh_lock).lock_owned().await
    }

    /// Serialize scan runs.
    pub async fn lock_scan(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.scan_lock).lock_owned().await
    }

    /// Serialize posting runs.
    pub async fn lock_post(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.post_lock).lock_owned().await
    }

    /// True when every named loop is registered and alive.
    #[must_use]
    pub fn loops_alive(&self, names: &[&str]) -> bool {
        let data = self.read();
        names
            .iter()
            .all(|name| data.loops.get(*name).copied().unwrap_or(false))
    }

    /// Start tracking a publish; refuses while shutting down.
    ///
    /// # Errors
    /// Returns [`Draining`] when shutdown has begun.
    pub fn begin_publish(&self) -> Result<PublishGuard<'_>, Draining> {
        let mut data = self.read();
        if data.shutting_down {
            return Err(Draining);
        }
        data.inflight_publishes += 1;
        Ok(PublishGuard { state: self })
    }

    fn end_publish(&self) {
        let mut data = self.read();
        data.inflight_publishes = data.inflight_publishes.saturating_sub(1);
        let empty = data.inflight_publishes == 0;
        drop(data);
        if empty {
            self.drain.notify_waiters();
        }
    }

    /// How many publishes are in flight.
    #[must_use]
    pub fn inflight_publishes(&self) -> usize {
        self.read().inflight_publishes
    }

    /// Wait (bounded) for in-flight publishes to finish.
    pub async fn wait_for_drain(&self, timeout: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.drain.notified();
            if self.inflight_publishes() == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.inflight_publishes() == 0;
            }
        }
    }
}

/// The app is shutting down and is not accepting new publish work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Draining;

impl std::fmt::Display for Draining {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the service is shutting down")
    }
}

impl std::error::Error for Draining {}

/// Released when a publish finishes, decrementing the in-flight count.
pub struct PublishGuard<'a> {
    state: &'a RuntimeState,
}

impl Drop for PublishGuard<'_> {
    fn drop(&mut self) {
        self.state.end_publish();
    }
}

// --- health and metrics ----------------------------------------------------

/// Liveness payload: the process is up and serving.
#[must_use]
pub fn live_view() -> Value {
    json!({"status": "alive"})
}

/// Turn a name -> ok map into `(payload, HTTP status)`.
///
/// Ready means every check passed (200); any failure is 503.
#[must_use]
pub fn readiness_view(checks: &[(&str, bool)]) -> (Value, u16) {
    let failed: Vec<&str> = checks
        .iter()
        .filter(|(_, ok)| !ok)
        .map(|(name, _)| *name)
        .collect();
    let map: Map<String, Value> = checks
        .iter()
        .map(|(name, ok)| ((*name).to_string(), Value::Bool(*ok)))
        .collect();
    let payload = json!({
        "status": if failed.is_empty() { "ready" } else { "not ready" },
        "checks": map,
        "failed": failed,
    });
    (payload, if failed.is_empty() { 200 } else { 503 })
}

/// A one-line summary of a post run's per-draft failures.
#[must_use]
pub fn summarize_post_errors(errors: &[(String, String)]) -> String {
    let parts: Vec<String> = errors
        .iter()
        .take(3)
        .map(|(id, error)| {
            let id = if id.is_empty() { "?" } else { id.as_str() };
            let error = if error.is_empty() {
                "unknown error"
            } else {
                error.as_str()
            };
            format!("{id}: {error}")
        })
        .collect();
    let mut text = parts.join("; ");
    let remaining = errors.len().saturating_sub(parts.len());
    if remaining > 0 {
        use std::fmt::Write as _;
        let _ = write!(text, " (+{remaining} more)");
    }
    if text.is_empty() {
        "unknown error".to_string()
    } else {
        text
    }
}

fn health_issue(kind: &str, title: &str, message: &str, severity: &str) -> Value {
    json!({"kind": kind, "title": title, "message": message, "severity": severity})
}

fn text_at<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a str> {
    value
        .and_then(|value| value.get(key))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn flag_at(value: Option<&Value>, key: &str) -> Option<bool> {
    value
        .and_then(|value| value.get(key))
        .and_then(Value::as_bool)
}

fn local_naive(value: Option<&Value>) -> Option<NaiveDateTime> {
    let text = value?.as_str()?;
    parse_iso_local(text)
}

/// A timestamp as a naive local datetime, from either a runtime or an audit
/// string. Audit records carry an offset; normalizing both to local wall time
/// keeps every age comparison consistent.
#[must_use]
pub fn parse_iso_local(text: &str) -> Option<NaiveDateTime> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.with_timezone(&Local).naive_local());
    }
    for format in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(text, format) {
            return Some(parsed);
        }
    }
    social_bot_domain::drafts::parse_when(text)
        .map(|parsed| parsed.with_timezone(&Local).naive_local())
}

/// Format a runtime timestamp the way the JSON views do.
#[must_use]
pub fn iso(value: Option<NaiveDateTime>) -> Option<String> {
    value.map(|value| value.format("%Y-%m-%d %H:%M:%S").to_string())
}

fn age_text(now: NaiveDateTime, when: NaiveDateTime) -> String {
    let hours = (now - when).num_seconds().max(0) as f64 / 3600.0;
    if hours < 1.0 {
        format!("{} min", (hours * 60.0) as i64)
    } else if hours < 48.0 {
        format!("{hours:.1} h")
    } else {
        format!("{:.1} d", hours / 24.0)
    }
}

/// The pipeline's health from an `/api/status`-shaped snapshot, plus the HTTP
/// status `/health` should answer.
#[must_use]
pub fn health_view(snapshot: &Value, now: NaiveDateTime) -> (Value, u16) {
    let mut issues: Vec<Value> = Vec::new();

    let token = snapshot.get("token");
    if flag_at(token, "valid") == Some(false) {
        issues.push(health_issue(
            TOKEN_INVALID,
            "Facebook token invalid",
            &format!(
                "Graph rejected the token: {}",
                text_at(token, "error").unwrap_or("see /status")
            ),
            "critical",
        ));
    }
    if let Some(checked) = local_naive(token.and_then(|token| token.get("checked_at"))) {
        if now - checked > TOKEN_STALE_AFTER {
            issues.push(health_issue(
                TOKEN_CHECK_STALE,
                "Token check is stale",
                &format!(
                    "the token has not been introspected for {}",
                    age_text(now, checked)
                ),
                "warning",
            ));
        }
    }

    let refresh = snapshot.get("refresh");
    if flag_at(refresh, "ok") == Some(false) {
        issues.push(health_issue(
            REFRESH_FAILED,
            "Feed refresh failed",
            text_at(refresh, "error").unwrap_or("unknown error"),
            "warning",
        ));
    }
    if let Some(finished) = local_naive(refresh.and_then(|refresh| refresh.get("last_finished"))) {
        if now - finished > RUN_STALE_AFTER {
            issues.push(health_issue(
                REFRESH_STALE,
                "Feed refresh is stale",
                &format!("no successful refresh for {}", age_text(now, finished)),
                "warning",
            ));
        }
    }

    let scan = snapshot.get("scan");
    if flag_at(scan, "ok") == Some(false) {
        issues.push(health_issue(
            SCAN_FAILED,
            "Source scan failed",
            text_at(scan, "error").unwrap_or("unknown error"),
            "warning",
        ));
    }
    if let Some(finished) = local_naive(scan.and_then(|scan| scan.get("last_finished"))) {
        if now - finished > RUN_STALE_AFTER {
            issues.push(health_issue(
                SCAN_STALE,
                "Source scan is stale",
                &format!("no scan finished for {}", age_text(now, finished)),
                "warning",
            ));
        }
    }

    let post = snapshot.get("post");
    if flag_at(post, "ok") == Some(false) {
        issues.push(health_issue(
            POST_FAILED,
            "Posting failed",
            text_at(post, "error").unwrap_or("one or more drafts failed to send"),
            "critical",
        ));
    }

    let linkedin = snapshot.get("linkedin");
    if flag_at(linkedin, "configured") == Some(true) {
        if flag_at(linkedin, "ok") != Some(true) {
            issues.push(health_issue(
                LINKEDIN_GATEWAY_DOWN,
                "LinkedIn gateway unreachable",
                text_at(linkedin, "error").unwrap_or("the gateway did not answer"),
                "critical",
            ));
        } else if flag_at(linkedin, "connected") == Some(false) {
            issues.push(health_issue(
                LINKEDIN_SESSION_DEAD,
                "LinkedIn session is not connected",
                text_at(linkedin, "session_check").unwrap_or("sign in again on linkin-bot"),
                "critical",
            ));
        }
    }

    let publish = snapshot.get("publish");
    let published = snapshot.get("published");
    let last_public =
        local_naive(published.and_then(|published| published.get("last_public_post_at")));
    let approved = publish
        .and_then(|publish| publish.get("approved"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let enabled = flag_at(publish, "enabled").unwrap_or(true);
    let scheduled = post
        .and_then(|post| post.get("schedule"))
        .and_then(Value::as_array)
        .is_some_and(|slots| !slots.is_empty());
    let paused = flag_at(post, "paused").unwrap_or(false);
    if enabled && approved > 0 && scheduled && !paused {
        if let Some(last_public) = last_public {
            let interval = publish
                .and_then(|publish| publish.get("interval_days"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let grace = chrono::Duration::hours(24 * interval.max(1) + 24);
            if now - last_public > grace {
                issues.push(health_issue(
                    POSTING_SILENT,
                    "Nothing published recently",
                    &format!(
                        "no public post for {} while {approved} approved draft(s) wait",
                        age_text(now, last_public)
                    ),
                    "warning",
                ));
            }
        }
    }

    let status = if issues.is_empty() { 200 } else { 503 };
    let payload = json!({
        "status": if issues.is_empty() { "ok" } else { "degraded" },
        "issues": issues,
        "checked_at": iso(Some(now)),
    });
    (payload, status)
}

/// A gauge sample without scientific notation (epoch seconds keep their digits).
fn gauge_text(value: f64) -> String {
    let text = format!("{value:.3}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

fn gauge_bool(value: Option<bool>) -> Option<f64> {
    value.map(|value| if value { 1.0 } else { 0.0 })
}

fn prom_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn local_timestamp(value: NaiveDateTime) -> Option<f64> {
    value
        .and_local_timezone(Local)
        .earliest()
        .or_else(|| value.and_local_timezone(Local).single())
        .map(|moment| moment.timestamp() as f64)
}

/// Prometheus text exposition of the token and pipeline health.
#[must_use]
pub fn metrics_view(
    state: &RuntimeData,
    health: Option<&Value>,
    linkedin: Option<&Value>,
    published: Option<&Value>,
) -> String {
    let destination = state
        .token_destination
        .clone()
        .unwrap_or_else(|| "facebook".to_string());
    let status = state.token_status.clone().unwrap_or(Value::Null);
    let label = format!("{{destination=\"{}\"}}", prom_label(&destination));

    let families: [(&str, &str, Option<f64>); 3] = [
        (
            "social_bot_token_valid",
            "1 when the destination token is accepted, 0 when rejected; absent when unknown.",
            gauge_bool(flag_at(Some(&status), "valid")),
        ),
        (
            "social_bot_token_expires_in_days",
            "Days until the destination token expires; absent when it never expires.",
            status.get("expires_in_days").and_then(Value::as_f64),
        ),
        (
            "social_bot_token_checked_timestamp_seconds",
            "Unix time of the last token introspection.",
            state.token_checked.and_then(local_timestamp),
        ),
    ];
    let mut lines: Vec<String> = Vec::new();
    for (name, help, value) in families {
        lines.push(format!("# HELP {name} {help}"));
        lines.push(format!("# TYPE {name} gauge"));
        if let Some(value) = value {
            lines.push(format!("{name}{label} {}", gauge_text(value)));
        }
    }

    if let Some(health) = health {
        let active: Vec<&str> = health
            .get("issues")
            .and_then(Value::as_array)
            .map(|issues| {
                issues
                    .iter()
                    .filter_map(|issue| issue.get("kind").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();
        let healthy = health.get("status").and_then(Value::as_str) == Some("ok");
        lines.push(
            "# HELP social_bot_health_ok 1 when no pipeline issue is active, 0 when degraded."
                .into(),
        );
        lines.push("# TYPE social_bot_health_ok gauge".into());
        lines.push(format!(
            "social_bot_health_ok {}",
            if healthy { "1.0" } else { "0.0" }
        ));
        lines.push(
            "# HELP social_bot_issue 1 for each active pipeline issue, 0 when clear, labelled by kind."
                .into(),
        );
        lines.push("# TYPE social_bot_issue gauge".into());
        for kind in HEALTH_ISSUE_KINDS {
            let value = if active.contains(&kind) { "1.0" } else { "0.0" };
            lines.push(format!(
                "social_bot_issue{{kind=\"{}\"}} {value}",
                prom_label(kind)
            ));
        }
        let mut extra: Vec<&str> = active
            .iter()
            .copied()
            .filter(|kind| !HEALTH_ISSUE_KINDS.contains(kind))
            .collect();
        extra.sort_unstable();
        extra.dedup();
        for kind in extra {
            lines.push(format!(
                "social_bot_issue{{kind=\"{}\"}} 1.0",
                prom_label(kind)
            ));
        }
    }

    let runs = [
        ("refresh", state.last_ok, state.last_finished),
        ("scan", state.scan_ok, state.scan_finished),
        ("post", state.post_ok, state.post_finished),
    ];
    lines.push(
        "# HELP social_bot_run_ok 1 when the job's last run succeeded, 0 when it failed.".into(),
    );
    lines.push("# TYPE social_bot_run_ok gauge".into());
    for (job, ok, _) in runs {
        if let Some(value) = gauge_bool(ok) {
            lines.push(format!(
                "social_bot_run_ok{{job=\"{job}\"}} {}",
                gauge_text(value)
            ));
        }
    }
    lines.push(
        "# HELP social_bot_run_finished_timestamp_seconds Unix time the job last finished.".into(),
    );
    lines.push("# TYPE social_bot_run_finished_timestamp_seconds gauge".into());
    for (job, _, finished) in runs {
        if let Some(when) = finished.and_then(local_timestamp) {
            lines.push(format!(
                "social_bot_run_finished_timestamp_seconds{{job=\"{job}\"}} {}",
                gauge_text(when)
            ));
        }
    }

    if let Some(errors) = state.post_errors {
        lines.push(
            "# HELP social_bot_post_errors Drafts that failed in the last posting run.".into(),
        );
        lines.push("# TYPE social_bot_post_errors gauge".into());
        lines.push(format!(
            "social_bot_post_errors {}",
            gauge_text(errors as f64)
        ));
    }

    if let Some(published) = published {
        lines.push(
            "# HELP social_bot_last_public_post_timestamp_seconds Unix time of the newest public post; absent when none exists."
                .into(),
        );
        lines.push("# TYPE social_bot_last_public_post_timestamp_seconds gauge".into());
        if let Some(when) =
            local_naive(published.get("last_public_post_at")).and_then(local_timestamp)
        {
            lines.push(format!(
                "social_bot_last_public_post_timestamp_seconds {}",
                gauge_text(when)
            ));
        }
    }

    lines.push(
        "# HELP social_bot_destination_ok 1 when a destination can publish, 0 when it cannot."
            .into(),
    );
    lines.push("# TYPE social_bot_destination_ok gauge".into());
    if let Some(valid) = flag_at(Some(&status), "valid") {
        lines.push(format!(
            "social_bot_destination_ok{{destination=\"{}\"}} {}",
            prom_label(&destination),
            gauge_text(if valid { 1.0 } else { 0.0 })
        ));
    }
    if let Some(linkedin) = linkedin {
        if flag_at(Some(linkedin), "configured") == Some(true) {
            let ok = flag_at(Some(linkedin), "ok") == Some(true)
                && flag_at(Some(linkedin), "connected") != Some(false);
            lines.push(format!(
                "social_bot_destination_ok{{destination=\"linkedin\"}} {}",
                gauge_text(if ok { 1.0 } else { 0.0 })
            ));
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

// --- runtime state persistence ---------------------------------------------

fn slots_json(slots: &BTreeMap<String, Option<String>>) -> Value {
    let map: Map<String, Value> = slots
        .iter()
        .map(|(name, marker)| {
            (
                name.clone(),
                marker
                    .as_ref()
                    .map_or(Value::Null, |slot| Value::String(slot.clone())),
            )
        })
        .collect();
    Value::Object(map)
}

/// The restart-durable slice of the scheduler state.
#[must_use]
pub fn runtime_state_snapshot(state: &RuntimeData) -> Value {
    json!({
        "refresh": {
            "last_started": iso(state.last_started),
            "last_finished": iso(state.last_finished),
            "ok": state.last_ok,
            "error": state.last_error,
            "slot": state.last_slot,
        },
        "scan": {
            "last_started": iso(state.scan_started),
            "last_finished": iso(state.scan_finished),
            "ok": state.scan_ok,
            "error": state.scan_error,
            "slot": state.scan_slot,
            "added": state.last_added,
        },
        "post": {
            "paused": state.post_paused,
            "slot": slots_json(&state.post_slot),
            "last_started": iso(state.post_started),
            "last_finished": iso(state.post_finished),
            "ok": state.post_ok,
            "error": state.post_error,
            "errors": state.post_errors,
            "last_posted": state.last_posted,
        },
    })
}

/// Restore a snapshot from [`runtime_state_snapshot`] into live state.
pub fn apply_runtime_state(state: &mut RuntimeData, data: &Value) {
    if !data.is_object() {
        return;
    }
    let refresh = data.get("refresh");
    state.last_started = local_naive(refresh.and_then(|value| value.get("last_started")));
    state.last_finished = local_naive(refresh.and_then(|value| value.get("last_finished")));
    state.last_ok = flag_at(refresh, "ok");
    state.last_error = text_at(refresh, "error").map(str::to_string);
    state.last_slot = text_at(refresh, "slot").map(str::to_string);

    let scan = data.get("scan");
    state.scan_started = local_naive(scan.and_then(|value| value.get("last_started")));
    state.scan_finished = local_naive(scan.and_then(|value| value.get("last_finished")));
    state.scan_ok = flag_at(scan, "ok");
    state.scan_error = text_at(scan, "error").map(str::to_string);
    state.scan_slot = text_at(scan, "slot").map(str::to_string);
    state.last_added = scan
        .and_then(|value| value.get("added"))
        .and_then(Value::as_u64)
        .map(|n| n as usize);

    let post = data.get("post");
    state.post_paused = flag_at(post, "paused").unwrap_or(false);
    if let Some(slots) = post
        .and_then(|value| value.get("slot"))
        .and_then(Value::as_object)
    {
        state.post_slot = slots
            .iter()
            .map(|(name, marker)| (name.clone(), marker.as_str().map(str::to_string)))
            .collect();
    }
    state.post_started = local_naive(post.and_then(|value| value.get("last_started")));
    state.post_finished = local_naive(post.and_then(|value| value.get("last_finished")));
    state.post_ok = flag_at(post, "ok");
    state.post_error = text_at(post, "error").map(str::to_string);
    state.post_errors = post
        .and_then(|value| value.get("errors"))
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    state.last_posted = post
        .and_then(|value| value.get("last_posted"))
        .and_then(Value::as_u64)
        .map(|n| n as usize);
}

/// Where the restart-durable scheduler state lives (a sibling of `review/`).
#[must_use]
pub fn state_path(paths: &Paths, config: &Config) -> PathBuf {
    paths.review_dir(config).parent().map_or_else(
        || PathBuf::from(STATE_NAME),
        |parent| parent.join(STATE_NAME),
    )
}

/// Last-run times from the artifacts a refresh/scan writes.
///
/// A fallback for a first boot against an existing data dir: the feed cache's
/// mtime is when refresh last succeeded and the seen ledger is rewritten at the
/// end of every scan.
#[must_use]
pub fn infer_last_runs(
    paths: &Paths,
    config: &Config,
) -> (Option<NaiveDateTime>, Option<NaiveDateTime>) {
    let feed = paths
        .feed_dir(config)
        .join(social_bot_domain::config::FEED_JSON_NAME);
    (mtime(&feed), mtime(&paths.seen_path(config)))
}

fn mtime(path: &Path) -> Option<NaiveDateTime> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(DateTime::<Local>::from(modified).naive_local())
}

/// True when the nearest existing ancestor of `path` is writable.
///
/// The state dirs may not exist yet on a first boot, so walk up to the first
/// path that does and test that — a read-only probe, never a mkdir.
#[must_use]
pub fn writable_dir(path: &Path) -> bool {
    let mut candidate = path.to_path_buf();
    while !candidate.exists() {
        let Some(parent) = candidate.parent().map(Path::to_path_buf) else {
            break;
        };
        if parent == candidate {
            break;
        }
        candidate = parent;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(&candidate).is_ok_and(|meta| meta.permissions().mode() & 0o222 != 0)
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(&candidate)
            .map(|meta| !meta.permissions().readonly())
            .unwrap_or(false)
    }
}

// --- small URL and form helpers -------------------------------------------

fn clamp_int(value: Option<&str>, low: i64, high: i64, default: i64) -> i64 {
    let number = value.and_then(|text| text.trim().parse::<i64>().ok());
    number.map_or(default, |number| number.max(low).min(high))
}

/// Coerce a query-string value into `[low, high]`, falling back to `default`.
#[must_use]
pub fn clamp_query(value: Option<&str>, low: i64, high: i64, default: i64) -> i64 {
    clamp_int(value, low, high, default)
}

fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/')
}

/// Percent-encode like `urllib.parse.quote`, keeping `/` (the default safe set).
#[must_use]
pub fn quote(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if is_unreserved(*byte) {
            out.push(char::from(*byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// A same-site path for a post-action redirect, or `default`.
///
/// The queue controls redirect back to wherever they were clicked, so the
/// target is caller-supplied; it must stay a local path so it can never become
/// an open redirect.
#[must_use]
pub fn safe_local_path(value: &str, default: &str) -> String {
    let text = value.trim();
    if text.starts_with('/') && !text.starts_with("//") && !text.contains('\\') {
        text.to_string()
    } else {
        default.to_string()
    }
}

/// `target` with a flash message appended, keeping any fragment last.
#[must_use]
pub fn message_url(target: &str, message: &str) -> String {
    let target = if target.is_empty() { "/" } else { target };
    let (path, fragment) = match target.split_once('#') {
        Some((path, fragment)) => (path, Some(fragment)),
        None => (target, None),
    };
    let separator = if path.contains('?') { '&' } else { '?' };
    let url = format!("{path}{separator}message={}", quote(message));
    match fragment {
        Some(fragment) if !fragment.is_empty() => format!("{url}#{fragment}"),
        _ => url,
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_component(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        out.push(high * 16 + low);
                        index += 2;
                    }
                    _ => out.push(b'%'),
                }
            }
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse an `application/x-www-form-urlencoded` body, keeping repeated keys.
#[must_use]
pub fn parse_form(body: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(body);
    text.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (decode_component(key), decode_component(value)),
            None => (decode_component(pair), String::new()),
        })
        .collect()
}

/// One form value, if present.
#[must_use]
pub fn form_get<'a>(form: &'a [(String, String)], key: &str) -> Option<&'a str> {
    form.iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

/// Every value for a repeated form key, in order.
#[must_use]
pub fn form_all(form: &[(String, String)], key: &str) -> Vec<String> {
    form.iter()
        .filter(|(name, _)| name == key)
        .map(|(_, value)| value.clone())
        .collect()
}

/// True when a form field is present at all (its marker).
#[must_use]
pub fn form_has(form: &[(String, String)], key: &str) -> bool {
    form.iter().any(|(name, _)| name == key)
}

/// The checkbox/boolean wire forms the templates send.
#[must_use]
pub fn form_truthy(value: Option<&str>) -> bool {
    matches!(value, Some("1" | "true" | "on" | "yes"))
}

/// The union of every destination's slots, first-seen order.
#[must_use]
pub fn post_times(schedule: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut times: Vec<String> = Vec::new();
    for slots in schedule.values() {
        for slot in slots {
            if !times.contains(slot) {
                times.push(slot.clone());
            }
        }
    }
    times
}

/// The configured per-destination slots, with `override_slots` replacing the
/// shared `publish.post_at` default the way `create_app(post_at=...)` does.
#[must_use]
pub fn build_post_schedule(
    config: &Config,
    override_slots: &[String],
) -> BTreeMap<String, Vec<String>> {
    let mut names = config.publish.destinations.clone();
    for name in config.publish.destination_post_at.keys() {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
        .into_iter()
        .map(|name| {
            let slots = config
                .publish
                .destination_post_at
                .get(&name)
                .cloned()
                .unwrap_or_else(|| override_slots.to_vec());
            (name, slots)
        })
        .collect()
}

/// The due destinations for a wake: today's slot, minus the recorded markers,
/// minus a destination whose weekday is skipped.
#[must_use]
pub fn due_now(
    schedule: &BTreeMap<String, Vec<String>>,
    markers: &BTreeMap<String, Option<String>>,
    skip_days: &BTreeMap<String, Vec<u8>>,
    now: NaiveDateTime,
) -> Vec<(String, String)> {
    let recorded: BTreeMap<String, String> = markers
        .iter()
        .filter_map(|(name, slot)| slot.clone().map(|slot| (name.clone(), slot)))
        .collect();
    let skip: BTreeMap<String, Vec<u8>> = skip_days
        .iter()
        .map(|(name, days)| (name.clone(), days.clone()))
        .collect();
    due_destinations(schedule, &recorded, now, Some(&skip)).unwrap_or_default()
}

/// The startup markers: each destination's slot already due today, if any.
#[must_use]
pub fn seed_slots(
    schedule: &BTreeMap<String, Vec<String>>,
    now: NaiveDateTime,
) -> BTreeMap<String, Option<String>> {
    schedule
        .iter()
        .filter(|(_, slots)| !slots.is_empty())
        .map(|(name, slots)| (name.clone(), due_slot(slots, now).ok().flatten()))
        .collect()
}

/// The next slot that can actually send, across destinations.
#[must_use]
pub fn next_post_moment(
    schedule: &BTreeMap<String, Vec<String>>,
    now: NaiveDateTime,
    interval_remaining: impl Fn(&str) -> i64,
    skip_days: &BTreeMap<String, Vec<u8>>,
) -> Option<NaiveDateTime> {
    schedule
        .iter()
        .filter(|(_, slots)| !slots.is_empty())
        .filter_map(|(name, slots)| {
            let skip = skip_days.get(name).map(Vec::as_slice);
            next_post_at(slots, interval_remaining(name), now, skip)
                .ok()
                .flatten()
        })
        .min()
}

/// Format an instant the way the runtimes render `next` / `next_post`.
#[must_use]
pub fn minute_label(value: NaiveDateTime) -> String {
    value.format("%Y-%m-%d %H:%M").to_string()
}

/// The next run of `times`, as a label, or the empty string when it cannot be
/// computed (the config is validated, so this is only defensive).
#[must_use]
pub fn next_run_label(times: &[String], now: NaiveDateTime) -> String {
    next_run_at(times, now)
        .map(minute_label)
        .unwrap_or_default()
}

/// Seconds until the nearest of `times` fires.
///
/// # Errors
/// Returns [`social_bot_domain::DomainError`] when `times` is empty or a slot is
/// malformed.
pub fn seconds_until_any(
    times: &[String],
    now: NaiveDateTime,
) -> Result<f64, social_bot_domain::DomainError> {
    times
        .iter()
        .map(|slot| seconds_until(slot, now))
        .collect::<Result<Vec<f64>, _>>()
        .map(|all| all.into_iter().fold(f64::INFINITY, f64::min))
}

/// The most recent occurrence at/before `now`, as the loops record it.
#[must_use]
pub fn current_slot_label(times: &[String], now: NaiveDateTime) -> Option<String> {
    current_slot(times, now).ok().flatten()
}

/// The clock time of one slot on a day (for tests and future callers).
///
/// # Errors
/// Returns [`social_bot_domain::DomainError`] for a malformed slot.
pub fn slot_moment(
    slot: &str,
    day: chrono::NaiveDate,
) -> Result<NaiveDateTime, social_bot_domain::DomainError> {
    slot_time(slot, day)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use chrono::NaiveDate;

    fn at(hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, 26)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
    }

    fn date_time(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
    }

    // --- readiness --------------------------------------------------------

    #[test]
    fn all_checks_pass_is_ready() {
        let (payload, status) = readiness_view(&[("a", true), ("b", true)]);
        assert_eq!(status, 200);
        assert_eq!(payload["status"], "ready");
        assert_eq!(payload["failed"], json!([]));
    }

    #[test]
    fn any_failure_is_503() {
        let (payload, status) = readiness_view(&[("a", true), ("b", false)]);
        assert_eq!(status, 503);
        assert_eq!(payload["status"], "not ready");
        assert_eq!(payload["failed"], json!(["b"]));
    }

    #[test]
    fn live_view_always_alive() {
        assert_eq!(live_view(), json!({"status": "alive"}));
    }

    // --- metrics ----------------------------------------------------------

    #[test]
    fn unknown_readout_emits_no_samples() {
        let text = metrics_view(&RuntimeData::default(), None, None, None);
        assert!(
            !text.contains(r#"social_bot_token_valid{destination="facebook"}"#),
            "{text}"
        );
        assert!(
            text.contains("# TYPE social_bot_token_valid gauge"),
            "{text}"
        );
        assert!(text.ends_with('\n'), "{text}");
    }

    #[test]
    fn valid_expiring_token() {
        let checked = date_time(2026, 11, 22, 15, 0);
        let state = RuntimeData {
            token_destination: Some("facebook".into()),
            token_status: Some(json!({"valid": true, "expires_in_days": 9})),
            token_checked: Some(checked),
            ..RuntimeData::default()
        };
        let text = metrics_view(&state, None, None, None);
        assert!(
            text.contains(r#"social_bot_token_valid{destination="facebook"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"social_bot_token_expires_in_days{destination="facebook"} 9"#),
            "{text}"
        );
        let stamp = local_timestamp(checked).expect("local timestamp");
        assert!(
            text.contains(&format!(
                r#"social_bot_token_checked_timestamp_seconds{{destination="facebook"}} {}"#,
                gauge_text(stamp)
            )),
            "{text}"
        );
    }

    #[test]
    fn rejected_token_is_zero() {
        let state = RuntimeData {
            token_status: Some(json!({"valid": false})),
            ..RuntimeData::default()
        };
        let text = metrics_view(&state, None, None, None);
        assert!(
            text.contains(r#"social_bot_token_valid{destination="facebook"} 0"#),
            "{text}"
        );
    }

    #[test]
    fn large_numbers_are_not_scientific() {
        let checked = NaiveDate::from_ymd_opt(2026, 11, 22)
            .unwrap()
            .and_hms_nano_opt(15, 0, 0, 296_000_000)
            .unwrap();
        let state = RuntimeData {
            token_checked: Some(checked),
            ..RuntimeData::default()
        };
        let text = metrics_view(&state, None, None, None);
        assert!(!text.contains("e+"), "{text}");
        let stamp = local_timestamp(checked).expect("local timestamp");
        assert!(text.contains(&gauge_text(stamp)), "{text}");
    }

    #[test]
    fn never_expiring_token_omits_the_days_sample() {
        let state = RuntimeData {
            token_status: Some(json!({"valid": true, "never_expires": true})),
            ..RuntimeData::default()
        };
        let text = metrics_view(&state, None, None, None);
        assert!(
            !text.contains("social_bot_token_expires_in_days{"),
            "{text}"
        );
        assert!(
            text.contains(r#"social_bot_token_valid{destination="facebook"} 1"#),
            "{text}"
        );
    }

    #[test]
    fn pipeline_health_families() {
        let health = json!({
            "status": "degraded",
            "issues": [
                {"kind": "post_failed", "severity": "critical"},
                {"kind": "linkedin_gateway_down", "severity": "critical"},
            ],
        });
        let state = RuntimeData {
            token_status: Some(json!({"valid": true})),
            last_ok: Some(true),
            scan_ok: None,
            post_ok: Some(false),
            post_errors: Some(2),
            post_finished: Some(date_time(2026, 11, 26, 14, 8)),
            ..RuntimeData::default()
        };
        let text = metrics_view(
            &state,
            Some(&health),
            Some(&json!({"configured": true, "ok": false})),
            Some(&json!({"last_public_post_at": "2026-11-24T20:26:11+07:00"})),
        );
        assert!(text.contains("social_bot_health_ok 0.0"), "{text}");
        assert!(
            text.contains(r#"social_bot_issue{kind="post_failed"} 1.0"#),
            "{text}"
        );
        assert!(
            text.contains(r#"social_bot_issue{kind="linkedin_gateway_down"} 1.0"#),
            "{text}"
        );
        assert!(
            text.contains(r#"social_bot_issue{kind="scan_failed"} 0.0"#),
            "{text}"
        );
        assert!(
            text.contains(r#"social_bot_run_ok{job="refresh"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"social_bot_run_ok{job="post"} 0"#),
            "{text}"
        );
        assert!(!text.contains(r#"social_bot_run_ok{job="scan"}"#), "{text}");
        assert!(text.contains("social_bot_post_errors 2"), "{text}");
        assert!(
            text.contains(r#"social_bot_destination_ok{destination="linkedin"} 0"#),
            "{text}"
        );
        assert!(
            text.contains("social_bot_last_public_post_timestamp_seconds"),
            "{text}"
        );
    }

    #[test]
    fn healthy_pipeline_has_no_active_issue() {
        let text = metrics_view(
            &RuntimeData {
                token_status: Some(json!({"valid": true})),
                ..RuntimeData::default()
            },
            Some(&json!({"status": "ok", "issues": []})),
            Some(&json!({"configured": true, "ok": true, "connected": true})),
            None,
        );
        assert!(text.contains("social_bot_health_ok 1.0"), "{text}");
        assert!(
            text.contains(r#"social_bot_issue{kind="post_failed"} 0.0"#),
            "{text}"
        );
        assert!(
            text.contains(r#"social_bot_destination_ok{destination="linkedin"} 1"#),
            "{text}"
        );
    }

    // --- health -----------------------------------------------------------

    fn snapshot(overrides: Value) -> Value {
        let mut base = json!({
            "token": {"valid": true, "error": null, "checked_at": "2026-11-26 07:00:00"},
            "refresh": {"ok": true, "error": null, "last_finished": "2026-11-26 07:00:00"},
            "scan": {"ok": true, "error": null, "last_finished": "2026-11-26 06:00:00"},
            "post": {"ok": true, "error": null, "paused": false, "schedule": ["20:00"]},
            "linkedin": {},
            "publish": {"enabled": true, "approved": 2, "interval_days": 1},
            "published": {"last_public_post_at": "2026-11-25T20:30:00+07:00"},
        });
        if let (Some(base), Value::Object(overrides)) = (base.as_object_mut(), overrides) {
            for (key, value) in overrides {
                base.insert(key, value);
            }
        }
        base
    }

    #[test]
    fn clean_pipeline_is_ok() {
        let (payload, status) = health_view(&snapshot(json!({})), at(16, 0));
        assert_eq!(status, 200);
        assert_eq!(payload["status"], "ok");
        assert_eq!(payload["issues"], json!([]));
    }

    #[test]
    fn invalid_token_is_critical() {
        let token =
            json!({"valid": false, "error": "OAuthException", "checked_at": "2026-11-26 07:00:00"});
        let (payload, status) = health_view(&snapshot(json!({"token": token})), at(16, 0));
        assert_eq!(status, 503);
        assert_eq!(payload["issues"][0]["kind"], "token_invalid");
        assert_eq!(payload["issues"][0]["severity"], "critical");
    }

    #[test]
    fn a_stale_token_check_is_reported() {
        let token = json!({"valid": true, "checked_at": "2026-11-24 07:00:00"});
        let (payload, _) = health_view(&snapshot(json!({"token": token})), at(16, 0));
        assert_eq!(payload["issues"][0]["kind"], "token_check_stale");
    }

    #[test]
    fn failed_post_run_is_reported() {
        let post = json!({
            "ok": false,
            "error": "draft-a: connection refused",
            "paused": false,
            "schedule": ["20:00"],
        });
        let (payload, status) = health_view(&snapshot(json!({"post": post})), at(16, 0));
        assert_eq!(status, 503);
        let issue = &payload["issues"][0];
        assert_eq!(issue["kind"], "post_failed");
        assert_eq!(issue["severity"], "critical");
        assert!(
            issue["message"]
                .as_str()
                .unwrap()
                .contains("connection refused")
        );
    }

    #[test]
    fn unreachable_linkedin_gateway_is_reported() {
        let linkedin =
            json!({"configured": true, "ok": false, "error": "cannot reach the gateway: refused"});
        let (payload, _) = health_view(&snapshot(json!({"linkedin": linkedin})), at(16, 0));
        assert_eq!(payload["issues"][0]["kind"], "linkedin_gateway_down");
    }

    #[test]
    fn disconnected_linkedin_session_is_reported() {
        let linkedin = json!({"configured": true, "ok": true, "connected": false});
        let (payload, _) = health_view(&snapshot(json!({"linkedin": linkedin})), at(16, 0));
        assert_eq!(payload["issues"][0]["kind"], "linkedin_session_dead");
    }

    #[test]
    fn stale_refresh_is_reported() {
        let refresh = json!({"ok": true, "error": null, "last_finished": "2026-11-24 07:00:00"});
        let (payload, _) = health_view(&snapshot(json!({"refresh": refresh})), at(16, 0));
        assert_eq!(payload["issues"][0]["kind"], "refresh_stale");
    }

    #[test]
    fn silence_while_approved_drafts_wait_is_reported() {
        let published = json!({"last_public_post_at": "2026-11-23T20:30:00+07:00"});
        let (payload, _) = health_view(&snapshot(json!({"published": published})), at(16, 0));
        assert_eq!(payload["issues"][0]["kind"], "posting_silent");
    }

    #[test]
    fn silence_without_approved_drafts_is_not_an_issue() {
        let publish = json!({"enabled": true, "approved": 0, "interval_days": 1});
        let published = json!({"last_public_post_at": "2026-11-20T20:30:00+07:00"});
        let (payload, _) = health_view(
            &snapshot(json!({"publish": publish, "published": published})),
            at(16, 0),
        );
        assert_eq!(payload["issues"], json!([]));
    }

    // --- error summary ----------------------------------------------------

    #[test]
    fn post_error_summary_lists_the_first_three_and_counts_the_rest() {
        let errors: Vec<(String, String)> = (0..5)
            .map(|n| (format!("draft-{n}"), "refused".to_string()))
            .collect();
        let text = summarize_post_errors(&errors);
        assert!(text.contains("draft-0: refused"), "{text}");
        assert!(text.contains("draft-2: refused"), "{text}");
        assert!(!text.contains("draft-3"), "{text}");
        assert!(text.contains("(+2 more)"), "{text}");
    }

    #[test]
    fn an_empty_post_error_list_is_unknown() {
        assert_eq!(summarize_post_errors(&[]), "unknown error");
    }

    // --- writable dirs ----------------------------------------------------

    #[test]
    fn an_existing_dir_is_writable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(writable_dir(dir.path()));
    }

    #[test]
    fn a_missing_dir_walks_up_to_a_writable_parent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(writable_dir(&dir.path().join("nested").join("deep")));
    }

    // --- runtime state ----------------------------------------------------

    #[test]
    fn runtime_state_round_trips() {
        let state = RuntimeData {
            last_started: Some(date_time(2026, 9, 11, 7, 0)),
            last_finished: Some(date_time(2026, 9, 11, 7, 0)),
            last_ok: Some(true),
            last_slot: Some("2026-09-11 07:00".into()),
            scan_finished: Some(date_time(2026, 9, 11, 6, 0)),
            scan_ok: Some(false),
            scan_error: Some("boom".into()),
            scan_slot: Some("2026-09-11 06:00".into()),
            last_added: Some(3),
            ..RuntimeData::default()
        };
        // Seconds are the snapshot's precision, so compare at that precision.
        let mut restored = RuntimeData::default();
        apply_runtime_state(&mut restored, &runtime_state_snapshot(&state));
        assert_eq!(restored.last_finished, state.last_finished);
        assert_eq!(restored.last_ok, Some(true));
        assert_eq!(restored.last_slot.as_deref(), Some("2026-09-11 07:00"));
        assert_eq!(restored.scan_finished, state.scan_finished);
        assert_eq!(restored.scan_ok, Some(false));
        assert_eq!(restored.scan_error.as_deref(), Some("boom"));
        assert_eq!(restored.scan_started, None);
        assert_eq!(restored.last_added, Some(3));
    }

    #[test]
    fn snapshot_of_fresh_state_is_all_none() {
        let snap = runtime_state_snapshot(&RuntimeData::default());
        assert_eq!(snap["refresh"]["last_finished"], Value::Null);
        assert_eq!(snap["refresh"]["ok"], Value::Null);
        assert_eq!(snap["scan"]["slot"], Value::Null);
    }

    #[test]
    fn posting_pause_round_trips() {
        let snap = runtime_state_snapshot(&RuntimeData {
            post_paused: true,
            ..RuntimeData::default()
        });
        assert_eq!(snap["post"]["paused"], json!(true));
        let mut restored = RuntimeData::default();
        apply_runtime_state(&mut restored, &snap);
        assert!(restored.post_paused);
    }

    #[test]
    fn posting_pause_defaults_off() {
        assert_eq!(
            runtime_state_snapshot(&RuntimeData::default())["post"]["paused"],
            json!(false)
        );
    }

    #[test]
    fn post_failure_round_trips() {
        let state = RuntimeData {
            post_started: Some(date_time(2026, 9, 11, 20, 0)),
            post_finished: Some(date_time(2026, 9, 11, 20, 0)),
            post_ok: Some(false),
            post_error: Some("draft-a: connection refused".into()),
            post_errors: Some(2),
            last_posted: Some(0),
            ..RuntimeData::default()
        };
        let mut restored = RuntimeData::default();
        apply_runtime_state(&mut restored, &runtime_state_snapshot(&state));
        assert_eq!(restored.post_finished, state.post_finished);
        assert_eq!(restored.post_ok, Some(false));
        assert_eq!(
            restored.post_error.as_deref(),
            Some("draft-a: connection refused")
        );
        assert_eq!(restored.post_errors, Some(2));
        assert_eq!(restored.last_posted, Some(0));

        let mut restored = RuntimeData {
            post_paused: true,
            ..RuntimeData::default()
        };
        apply_runtime_state(&mut restored, &json!({"refresh": {}, "scan": {}}));
        assert!(!restored.post_paused);
    }

    #[test]
    fn post_slot_markers_round_trip() {
        let mut markers = BTreeMap::new();
        markers.insert("facebook".to_string(), Some("2026-10-14 20:01".to_string()));
        markers.insert("linkedin".to_string(), None);
        let snap = runtime_state_snapshot(&RuntimeData {
            post_slot: markers,
            ..RuntimeData::default()
        });
        assert_eq!(snap["post"]["slot"]["facebook"], json!("2026-10-14 20:01"));
        assert_eq!(snap["post"]["slot"]["linkedin"], Value::Null);
        let mut restored = RuntimeData::default();
        apply_runtime_state(&mut restored, &snap);
        assert_eq!(
            restored.post_slot["facebook"].as_deref(),
            Some("2026-10-14 20:01")
        );
        assert_eq!(restored.post_slot["linkedin"], None);
    }

    #[test]
    fn post_slots_default_empty() {
        assert_eq!(
            runtime_state_snapshot(&RuntimeData::default())["post"]["slot"],
            json!({})
        );
    }

    #[test]
    fn an_absent_post_slot_leaves_state_untouched() {
        let mut restored = RuntimeData::default();
        apply_runtime_state(
            &mut restored,
            &json!({"refresh": {}, "scan": {}, "post": {"paused": false}}),
        );
        assert!(restored.post_slot.is_empty());
    }

    #[test]
    fn a_bad_post_slot_payload_is_ignored() {
        let mut markers = BTreeMap::new();
        markers.insert("facebook".to_string(), Some("2026-10-14 20:01".to_string()));
        let mut restored = RuntimeData {
            post_slot: markers,
            ..RuntimeData::default()
        };
        apply_runtime_state(&mut restored, &json!({"post": {"slot": "not a dict"}}));
        assert_eq!(
            restored.post_slot["facebook"].as_deref(),
            Some("2026-10-14 20:01")
        );
    }

    #[test]
    fn a_bad_payload_is_ignored() {
        let mut state = RuntimeData {
            last_ok: Some(true),
            ..RuntimeData::default()
        };
        apply_runtime_state(&mut state, &json!("not a dict"));
        assert_eq!(state.last_ok, Some(true));
    }

    // --- inferred last runs -----------------------------------------------

    fn config_at(root: &Path) -> Config {
        let mut config = Config::default();
        config.feed.dir = root.join("feed").to_string_lossy().into_owned();
        config.review.dir = root.join("review").to_string_lossy().into_owned();
        config
    }

    #[test]
    fn infer_last_runs_reads_artifact_mtimes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("feed")).unwrap();
        std::fs::create_dir_all(dir.path().join("review")).unwrap();
        std::fs::write(dir.path().join("feed").join("latest.json"), "[]").unwrap();
        std::fs::write(dir.path().join("review").join("seen.json"), "[]").unwrap();
        let config = config_at(dir.path());
        let paths = Paths::new(dir.path());
        let (refresh, scan) = infer_last_runs(&paths, &config);
        assert!(refresh.is_some());
        assert!(scan.is_some());
    }

    #[test]
    fn missing_artifacts_are_none() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let paths = Paths::new(dir.path());
        let (refresh, scan) = infer_last_runs(&paths, &config);
        assert!(refresh.is_none());
        assert!(scan.is_none());
    }

    #[tokio::test]
    async fn a_publish_is_refused_while_shutting_down() {
        let state = RuntimeState::new();
        state.read().shutting_down = true;
        assert!(state.begin_publish().is_err());
        assert_eq!(state.inflight_publishes(), 0);
    }

    #[tokio::test]
    async fn an_in_flight_publish_is_counted_and_drained() {
        let state = RuntimeState::new();
        {
            let _guard = state.begin_publish().expect("not shutting down");
            assert_eq!(state.inflight_publishes(), 1);
        }
        assert_eq!(state.inflight_publishes(), 0);
        assert!(
            state
                .wait_for_drain(std::time::Duration::from_millis(10))
                .await
        );
    }

    #[test]
    fn the_state_file_sits_beside_the_review_dir() {
        let config = Config::default();
        let paths = Paths::new("/project");
        assert_eq!(
            state_path(&paths, &config),
            PathBuf::from("/project/data/state.json")
        );
    }

    // --- paths and URLs ---------------------------------------------------

    #[test]
    fn safe_local_path_accepts_local_paths() {
        assert_eq!(safe_local_path("/", "/"), "/");
        assert_eq!(
            safe_local_path("/queue#post-queue", "/"),
            "/queue#post-queue"
        );
        assert_eq!(
            safe_local_path("/review?status=approved", "/"),
            "/review?status=approved"
        );
    }

    #[test]
    fn safe_local_path_rejects_anything_else() {
        for bad in [
            "",
            "https://evil.example/x",
            "//evil.example",
            "\\evil",
            "/review\\x",
            "review",
        ] {
            assert_eq!(safe_local_path(bad, "/"), "/", "input {bad:?}");
        }
    }

    #[test]
    fn safe_local_path_keeps_a_custom_default() {
        assert_eq!(safe_local_path("", "/review"), "/review");
    }

    #[test]
    fn message_url_appends_the_first_query() {
        assert_eq!(message_url("/", "Moved."), "/?message=Moved.");
    }

    #[test]
    fn message_url_extends_an_existing_query() {
        assert_eq!(
            message_url("/review?status=approved", "Moved."),
            "/review?status=approved&message=Moved."
        );
    }

    #[test]
    fn message_url_keeps_the_fragment_last() {
        assert_eq!(
            message_url("/queue#post-queue", "Moved to position 2 of 3."),
            "/queue?message=Moved%20to%20position%202%20of%203.#post-queue"
        );
    }

    #[test]
    fn message_url_escapes_the_message() {
        assert_eq!(message_url("/", "a&b=c"), "/?message=a%26b%3Dc");
    }

    #[test]
    fn forms_keep_repeated_keys_and_decode_them() {
        let form =
            parse_form(b"caption=hello+world&destinations=facebook&destinations=linkedin&x=%C3%A9");
        assert_eq!(form_get(&form, "caption"), Some("hello world"));
        assert_eq!(
            form_all(&form, "destinations"),
            vec!["facebook", "linkedin"]
        );
        assert_eq!(form_get(&form, "x"), Some("é"));
        assert!(form_has(&form, "destinations"));
        assert!(!form_has(&form, "destinations_field"));
    }

    #[test]
    fn truthy_fields_match_the_templates() {
        assert!(form_truthy(Some("1")));
        assert!(form_truthy(Some("on")));
        assert!(!form_truthy(Some("0")));
        assert!(!form_truthy(None));
    }

    #[test]
    fn timestamps_parse_naive_and_offset_forms() {
        assert_eq!(
            parse_iso_local("2026-11-26 07:00:00"),
            Some(date_time(2026, 11, 26, 7, 0))
        );
        assert!(parse_iso_local("2026-11-26T07:00:00+07:00").is_some());
        assert_eq!(parse_iso_local(""), None);
        assert_eq!(parse_iso_local("not a date"), None);
    }

    #[test]
    fn query_clamping_falls_back_to_the_default() {
        assert_eq!(clamp_query(Some("0"), 1, 200, 20), 1);
        assert_eq!(clamp_query(Some("500"), 1, 200, 20), 200);
        assert_eq!(clamp_query(Some("abc"), 1, 200, 20), 20);
        assert_eq!(clamp_query(None, 1, 200, 20), 20);
    }

    // --- schedule state helpers -------------------------------------------

    fn schedule_pair() -> BTreeMap<String, Vec<String>> {
        let mut schedule = BTreeMap::new();
        schedule.insert("facebook".into(), vec!["20:00-20:30".into()]);
        schedule.insert("linkedin".into(), vec!["14:00-14:30".into()]);
        schedule
    }

    #[test]
    fn startup_seeding_records_todays_due_slot_only() {
        let now = date_time(2026, 10, 14, 19, 50);
        let schedule = schedule_pair();
        let seed = seed_slots(&schedule, now);
        assert_eq!(seed["facebook"], None);
        let linkedin = seed["linkedin"].as_deref().expect("LinkedIn is due today");
        assert!(linkedin.starts_with("2026-10-14 "), "{linkedin}");
        // The window minute is stable but not Python's exact minute (FNV seed).
        let minutes = linkedin[11..13].parse::<u32>().unwrap() * 60
            + linkedin[14..16].parse::<u32>().unwrap();
        assert!((14 * 60..14 * 60 + 30).contains(&minutes), "{linkedin}");
    }

    #[test]
    fn post_times_unions_the_destinations_in_first_seen_order() {
        let mut schedule = BTreeMap::new();
        schedule.insert("facebook".into(), vec!["20:00".into(), "09:00".into()]);
        schedule.insert("linkedin".into(), vec!["09:00".into(), "14:00".into()]);
        assert_eq!(post_times(&schedule), vec!["20:00", "09:00", "14:00"]);
    }

    #[test]
    fn an_explicit_post_at_override_replaces_the_shared_default() {
        let mut config = Config::default();
        config.publish.destinations = vec!["facebook".into(), "linkedin".into()];
        config
            .publish
            .destination_post_at
            .insert("linkedin".into(), vec!["14:00".into()]);
        let schedule = build_post_schedule(&config, &["09:00".to_string()]);
        assert_eq!(schedule["facebook"], vec!["09:00"]);
        assert_eq!(schedule["linkedin"], vec!["14:00"]);
        // A destination with only an override is still scheduled (as in Python).
        config
            .publish
            .destination_post_at
            .insert("mastodon".into(), vec!["10:00".into()]);
        let schedule = build_post_schedule(&config, &["09:00".to_string()]);
        assert_eq!(schedule["mastodon"], vec!["10:00"]);
        let empty = build_post_schedule(&config, &[]);
        assert_eq!(empty["facebook"].len(), 0);
    }
}
