//! The operator HTTP service: dashboard, review, queue, publish log, status,
//! JSON API and the in-process schedulers.

pub mod routes;
pub mod schedule;
pub mod state;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use chrono::{Local, NaiveDateTime};
use serde_json::Value;
use social_bot_domain::config::Config;
use social_bot_domain::drafts::Draft;
use social_bot_pipeline::Pipeline;
use social_bot_store::Paths;

use state::{
    Backend, DEFAULT_REFRESH_TIMES, DEFAULT_SCAN_TIMES, RuntimeState, Views, build_post_schedule,
    current_slot_label, health_view, minute_label, next_post_moment, next_run_label, post_times,
};

/// The clocks and toggles the app is built with.
#[derive(Debug, Clone, Default)]
pub struct AppOptions {
    /// Explicit refresh slots; `None` uses [`DEFAULT_REFRESH_TIMES`].
    pub refresh_at: Option<Vec<String>>,
    /// Explicit scan slots; `None` uses `blog.scan_at`, then the default.
    pub scan_at: Option<Vec<String>>,
    /// Explicit shared post slots; `None` uses the pipeline's own schedule.
    pub post_at: Option<Vec<String>>,
    /// Refresh once at startup.
    pub boot_refresh: bool,
    /// Scan once at startup.
    pub boot_scan: bool,
}

/// Every schedule the app runs on, resolved once at startup.
#[derive(Debug, Clone)]
pub struct Schedules {
    /// The feed-refresh slots.
    pub refresh: Vec<String>,
    /// The source-scan slots.
    pub scan: Vec<String>,
    /// The per-destination posting slots.
    pub post: BTreeMap<String, Vec<String>>,
    /// The union of every posting slot (the loop's wake-ups).
    pub post_times: Vec<String>,
    /// Per-destination skipped weekdays (Mon=0..Sun=6).
    pub skip_days: BTreeMap<String, Vec<u8>>,
    /// Refresh once at startup.
    pub boot_refresh: bool,
    /// Scan once at startup.
    pub boot_scan: bool,
}

/// The application state shared by every route.
#[derive(Clone)]
pub struct AppState {
    /// The pipeline and account reader.
    pub backend: Arc<dyn Backend>,
    /// The pure HTML renderers.
    pub views: Arc<dyn Views>,
    /// The live scheduler state.
    pub runtime: RuntimeState,
    /// The resolved configuration (for the renderers and the media paths).
    pub config: Config,
    /// The data paths.
    pub paths: Paths,
    /// The resolved schedules.
    pub schedules: Schedules,
}

impl AppState {
    /// Build the state around a backend, its views and the requested options.
    #[must_use]
    pub fn new(backend: Arc<dyn Backend>, views: Arc<dyn Views>, options: AppOptions) -> Self {
        let config = backend.config().clone();
        let paths = backend.paths().clone();
        let refresh = options
            .refresh_at
            .filter(|slots| !slots.is_empty())
            .unwrap_or_else(|| {
                DEFAULT_REFRESH_TIMES
                    .iter()
                    .map(|slot| (*slot).to_string())
                    .collect()
            });
        let scan = options
            .scan_at
            .filter(|slots| !slots.is_empty())
            .unwrap_or_else(|| {
                if config.blog.scan_at.is_empty() {
                    DEFAULT_SCAN_TIMES
                        .iter()
                        .map(|slot| (*slot).to_string())
                        .collect()
                } else {
                    config.blog.scan_at.clone()
                }
            });
        let post = match options.post_at {
            Some(slots) => build_post_schedule(&config, &slots),
            None => backend.post_schedule(),
        };
        let times = post_times(&post);
        let skip_days = backend.destination_skip_days().unwrap_or_else(|error| {
            tracing::error!(%error, "cannot read destination skip days; posting every day");
            BTreeMap::new()
        });
        let schedules = Schedules {
            refresh,
            scan,
            post,
            post_times: times,
            skip_days,
            boot_refresh: options.boot_refresh,
            boot_scan: options.boot_scan,
        };
        Self {
            backend,
            views,
            runtime: RuntimeState::new(),
            config,
            paths,
            schedules,
        }
    }

    /// Restore the persisted scheduler state, or infer the last runs from the
    /// artifacts a first boot finds on disk.
    pub fn restore_runtime(&self) {
        let saved = self.backend.read_runtime_state().unwrap_or(Value::Null);
        if saved.as_object().is_some_and(|object| !object.is_empty()) {
            self.runtime.restore(&saved);
            return;
        }
        let (refresh, scan) = state::infer_last_runs(&self.paths, &self.config);
        let mut data = self.runtime.read();
        if let Some(finished) = refresh {
            data.last_finished = Some(finished);
            data.last_ok = Some(true);
        }
        if let Some(finished) = scan {
            data.scan_finished = Some(finished);
            data.scan_ok = Some(true);
        }
    }

    /// True when every state directory the app writes is writable.
    #[must_use]
    pub fn state_writable(&self) -> bool {
        let review = self.paths.review_dir(&self.config);
        let published = self.paths.published_path(&self.config);
        let publish_parent = published.parent().map(std::path::Path::to_path_buf);
        state::writable_dir(&review)
            && publish_parent.is_some_and(|parent| state::writable_dir(&parent))
    }

    /// The refresh runtime view.
    #[must_use]
    pub fn refresh_runtime(&self, now: NaiveDateTime) -> Value {
        let data = self.runtime.read();
        serde_json::json!({
            "busy": data.busy,
            "ok": data.last_ok,
            "error": data.last_error,
            "last_finished": state::iso(data.last_finished),
            "schedule": self.schedules.refresh,
            "next": next_run_label(&self.schedules.refresh, now),
        })
    }

    /// The scan runtime view.
    #[must_use]
    pub fn scan_runtime(&self, now: NaiveDateTime) -> Value {
        let data = self.runtime.read();
        serde_json::json!({
            "busy": data.scan_busy,
            "ok": data.scan_ok,
            "error": data.scan_error,
            "last_added": data.last_added,
            "last_finished": state::iso(data.scan_finished),
            "schedule": self.schedules.scan,
            "next": next_run_label(&self.schedules.scan, now),
        })
    }

    /// The token runtime view.
    #[must_use]
    pub fn token_runtime(&self) -> Value {
        let data = self.runtime.read();
        let mut status = match data.token_status.clone() {
            Some(Value::Object(map)) => Value::Object(map),
            _ => serde_json::json!({}),
        };
        let object = status.as_object_mut();
        if let Some(object) = object {
            if let Some(error) = &data.token_error {
                object.insert("error".into(), Value::String(error.clone()));
            }
            object.insert(
                "checked_at".into(),
                state::iso(data.token_checked).map_or(Value::Null, Value::String),
            );
            object.insert("busy".into(), Value::Bool(data.token_busy));
        }
        status
    }

    /// The posting runtime view.
    #[must_use]
    pub fn post_runtime(&self, now: NaiveDateTime) -> Value {
        let data = self.runtime.read();
        let destination_schedule: BTreeMap<&String, &Vec<String>> = self
            .schedules
            .post
            .iter()
            .filter(|(_, slots)| !slots.is_empty())
            .collect();
        let skip_days: BTreeMap<&String, Vec<u8>> = self
            .schedules
            .skip_days
            .iter()
            .filter(|(_, days)| !days.is_empty())
            .map(|(name, days)| {
                let mut sorted = days.clone();
                sorted.sort_unstable();
                (name, sorted)
            })
            .collect();
        drop(data);
        let next_post = next_post_moment(
            &self.schedules.post,
            now,
            |destination| self.backend.interval_remaining(Some(destination)),
            &self.schedules.skip_days,
        )
        .map(minute_label)
        .unwrap_or_default();
        let data = self.runtime.read();
        serde_json::json!({
            "busy": data.post_busy,
            "ok": data.post_ok,
            "error": data.post_error,
            "errors": data.post_errors,
            "last_posted": data.last_posted,
            "last_finished": state::iso(data.post_finished),
            "schedule": self.schedules.post_times,
            "destination_schedule": destination_schedule,
            "destination_skip_days": skip_days,
            "paused": data.post_paused,
            "next": next_run_label(&self.schedules.post_times, now),
            "next_post": next_post,
        })
    }

    /// The `/api/status`-shaped view `health_view` reads (one definition).
    #[must_use]
    pub fn health_snapshot(&self, stats: &Value, linkedin: &Value) -> Value {
        let now = Local::now().naive_local();
        let publish = stats.get("publish").cloned().unwrap_or(Value::Null);
        let published = stats.get("published").cloned().unwrap_or(Value::Null);
        serde_json::json!({
            "token": self.token_runtime(),
            "refresh": self.refresh_runtime(now),
            "scan": self.scan_runtime(now),
            "post": self.post_runtime(now),
            "linkedin": linkedin,
            "publish": publish,
            "published": published,
        })
    }

    /// The health report and its HTTP status.
    #[must_use]
    pub fn health(&self, stats: &Value, linkedin: &Value) -> (Value, u16) {
        health_view(
            &self.health_snapshot(stats, linkedin),
            Local::now().naive_local(),
        )
    }

    /// The full `/api/status` payload.
    #[must_use]
    pub fn status_payload(&self, stats: &Value, linkedin: &Value) -> Value {
        let now = Local::now();
        let mut payload = match stats {
            Value::Object(map) => map.clone(),
            _ => serde_json::Map::new(),
        };
        payload.insert(
            "generated_at".into(),
            Value::String(now.format("%Y-%m-%d %H:%M:%S").to_string()),
        );
        payload.insert("scan".into(), self.scan_runtime(now.naive_local()));
        payload.insert("refresh".into(), self.refresh_runtime(now.naive_local()));
        payload.insert("post".into(), self.post_runtime(now.naive_local()));
        payload.insert("token".into(), self.token_runtime());
        payload.insert("linkedin".into(), linkedin.clone());
        payload.insert("health".into(), self.health(stats, linkedin).0);
        let (shutting_down, inflight_publishes) = {
            let data = self.runtime.read();
            (data.shutting_down, data.inflight_publishes)
        };
        payload.insert(
            "lifecycle".into(),
            serde_json::json!({
                "shutting_down": shutting_down,
                "inflight_publishes": inflight_publishes,
            }),
        );
        Value::Object(payload)
    }

    /// Set the timed poster's pause flag and persist it.
    pub fn set_post_paused(&self, paused: bool) {
        self.runtime.read().post_paused = paused;
        self.runtime.persist(self.backend.as_ref());
        tracing::info!(
            paused,
            "posting {}",
            if paused { "paused" } else { "resumed" }
        );
    }

    /// The review list's state filter (the states `/review` shows).
    #[must_use]
    pub fn review_states() -> [social_bot_domain::drafts::State; 3] {
        use social_bot_domain::drafts::State;
        [State::Extracted, State::AiDraft, State::Approved]
    }

    /// Record the slot a manual refresh consumed, so the loop does not re-run it.
    pub fn mark_refresh_slot(&self) {
        self.runtime.read().last_slot =
            current_slot_label(&self.schedules.refresh, Local::now().naive_local());
    }

    /// Record the slot a manual scan consumed.
    pub fn mark_scan_slot(&self) {
        self.runtime.read().scan_slot =
            current_slot_label(&self.schedules.scan, Local::now().naive_local());
    }

    /// The draft that follows `draft_id` on the review pages.
    #[must_use]
    pub fn next_draft_id(draft_id: &str, open: &[Draft]) -> Option<String> {
        let ids: Vec<&Draft> = open.iter().collect();
        if ids.len() <= 1 {
            return None;
        }
        let position = ids.iter().position(|draft| draft.id == draft_id)?;
        Some(ids[(position + 1) % ids.len()].id.clone())
    }
}

/// The router plus the state its schedulers need.
pub struct App {
    /// The Axum router.
    pub router: Router,
    /// The shared application state.
    pub state: AppState,
}

/// Build the app around a pipeline (the production composition root).
#[must_use]
pub fn build(pipeline: Arc<Pipeline>) -> App {
    let services = Arc::new(state::Services::new(pipeline));
    build_with(services, Arc::new(state::HtmlViews), AppOptions::default())
}

/// Build the app around any backend and views (the tests' entry point).
#[must_use]
pub fn build_with(backend: Arc<dyn Backend>, views: Arc<dyn Views>, options: AppOptions) -> App {
    let state = AppState::new(backend, views, options);
    state.restore_runtime();
    App {
        router: routes::router(state.clone()),
        state,
    }
}

/// Build the Axum router (the only composition root).
pub fn create_app(pipeline: Arc<Pipeline>) -> Router {
    build(pipeline).router
}
