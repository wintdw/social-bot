//! Axum routes: the operator UI, the JSON API, health and metrics.
//!
//! Every handler is a thin adapter: it reads the request, calls the
//! [`Backend`](crate::state::Backend), and asks the [`Views`](crate::state::Views)
//! renderer for the page. The only logic here is HTTP-shaped — status codes,
//! redirects with a flash message, form parsing, and range requests for video.

use std::collections::HashMap;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use chrono::{DateTime, Local, NaiveDateTime, Utc};
use serde_json::{Map, Value, json};
use social_bot_domain::drafts::{Draft, State as DraftState, VideoMode};
use social_bot_pipeline::pipeline::EditRequest;
use social_bot_store::media;
use social_bot_web::{DraftListOptions, DraftOptions};

use crate::AppState;
use crate::schedule;
use crate::state::{
    DashboardView, REVIEW_MAX_PER_PAGE, REVIEW_PER_PAGE, SCHEDULER_LOOPS, ServiceError, StatusView,
    clamp_query, form_all, form_get, form_has, form_truthy, live_view, message_url, metrics_view,
    parse_form, quote, readiness_view, safe_local_path,
};

type Params = HashMap<String, String>;

/// Build the router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/review", get(review_index))
        .route("/review/{draft_id}", get(review_detail))
        .route("/review/{draft_id}/publish", post(review_publish))
        .route("/review/{draft_id}/save", post(review_save))
        .route("/review/{draft_id}/unapprove", post(review_unapprove))
        .route("/review/{draft_id}/reject", post(review_reject))
        .route(
            "/review/{draft_id}/restore-image",
            post(review_restore_image),
        )
        .route("/queue", get(queue_index))
        .route("/queue/order", post(queue_order))
        .route("/queue/reset", post(queue_reset))
        .route("/queue/{draft_id}/move", post(queue_move))
        .route("/queue/{draft_id}/destinations", post(queue_destinations))
        .route("/queue/{draft_id}/publish", post(queue_publish))
        .route("/publish", get(publish_index))
        .route("/status", get(status_page))
        .route("/refresh", post(refresh_now))
        .route("/scan", post(scan_now))
        .route("/publish/run", post(publish_run))
        .route("/publish/pause", post(publish_pause))
        .route("/publish/resume", post(publish_resume))
        .route("/live", get(live))
        .route("/ready", get(ready))
        .route("/health", get(health))
        .route("/metrics", get(metrics))
        .route("/api/status", get(api_status))
        .route("/favicon.svg", get(favicon))
        .route("/favicon.ico", get(favicon_ico))
        .route("/images/{name}", get(stored_image))
        .route("/videos/{name}", get(stored_video))
        .route("/drafts", get(drafts_redirect))
        .route("/drafts/{draft_id}", get(draft_redirect))
        .with_state(state)
}

// --- response helpers ------------------------------------------------------

fn now() -> NaiveDateTime {
    Local::now().naive_local()
}

fn page(markup: String, status: StatusCode) -> Response {
    let mut response = (status, Html(markup)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

fn json_response(value: &Value, status: StatusCode) -> Response {
    let mut response = (status, axum::Json(value)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

fn json_ok(value: &Value) -> Response {
    json_response(value, StatusCode::OK)
}

fn redirect(url: &str) -> Response {
    Redirect::to(url).into_response()
}

fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"))
}

fn notice_with_status(
    state: &AppState,
    title: &str,
    message: &str,
    status: StatusCode,
) -> Response {
    page(
        state
            .views
            .message(title, message, "/review", "Back to review"),
        status,
    )
}

/// Map a service error onto the honest HTTP response (404/400/502/500).
fn failure(state: &AppState, title: &str, error: &ServiceError) -> Response {
    let status = match error {
        ServiceError::NotFound(_) => StatusCode::NOT_FOUND,
        ServiceError::Refused(_) => StatusCode::BAD_REQUEST,
        ServiceError::Destination(_) => StatusCode::BAD_GATEWAY,
        ServiceError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    tracing::warn!(%error, "request failed");
    notice_with_status(state, title, &error.to_string(), status)
}

fn private(state: &AppState) -> bool {
    state.config.publish.private
}

fn not_found_text(message: &'static str) -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        message,
    )
        .into_response()
}

// --- dashboard, review, queue, publish, status -----------------------------

async fn index(State(state): State<AppState>, Query(query): Query<Params>) -> Response {
    let message = query.get("message").cloned().unwrap_or_default();
    let stats = match state.backend.status() {
        Ok(stats) => stats,
        Err(error) => return failure(&state, "Dashboard unavailable", &error),
    };
    let linkedin = state.backend.linkedin_status().await;
    let now = now();
    let health = state.health(&stats, &linkedin).0;
    let refresh = state.refresh_runtime(now);
    let scan = state.scan_runtime(now);
    let post = state.post_runtime(now);
    let token = state.token_runtime();
    let (feed_section, feed_count, feed_label) = feed(&state);
    let page_name = state.runtime.read().page_name.clone();
    let account_label = page_name.unwrap_or_else(|| feed_label.clone());
    let body = state.views.dashboard(
        &state.config,
        &DashboardView {
            stats: &stats,
            refresh: &refresh,
            scan: &scan,
            post: &post,
            token: &token,
            health: &health,
            feed_section: &feed_section,
            feed_label: &feed_label,
            feed_count,
            account_label: &account_label,
            message: &message,
        },
    );
    page(body, StatusCode::OK)
}

fn feed(state: &AppState) -> (String, usize, String) {
    let Some(label) = state.backend.reader_label() else {
        return (String::new(), 0, String::new());
    };
    let feed_label = format!("{label} feed");
    match state.backend.cached_feed() {
        Ok(Some(items)) if !items.is_empty() => {
            let section = state.views.feed_section(&items, &state.config);
            (section, items.len(), feed_label)
        }
        Ok(_) => (String::new(), 0, feed_label),
        Err(error) => {
            tracing::error!(%error, "cannot read the cached feed");
            (String::new(), 0, feed_label)
        }
    }
}

async fn queue_index(State(state): State<AppState>, Query(query): Query<Params>) -> Response {
    let message = query.get("message").cloned().unwrap_or_default();
    let queue = match state.backend.scheduled_queue() {
        Ok(queue) => queue,
        Err(error) => return failure(&state, "Post queue unavailable", &error),
    };
    let post = state.post_runtime(now());
    let body = state
        .views
        .queue(&queue, Some(&post), &message, private(&state));
    page(body, StatusCode::OK)
}

async fn review_index(State(state): State<AppState>, Query(query): Query<Params>) -> Response {
    let per_page = clamp_query(
        query.get("per_page").map(String::as_str),
        1,
        i64::try_from(REVIEW_MAX_PER_PAGE).unwrap_or(i64::MAX),
        i64::try_from(REVIEW_PER_PAGE).unwrap_or(i64::MAX),
    ) as usize;
    let requested_page =
        clamp_query(query.get("page").map(String::as_str), 1, i64::MAX, 1) as usize;
    let message = query.get("message").cloned().unwrap_or_default();
    let source = query.get("source").cloned().unwrap_or_default();
    let status = query.get("status").cloned().unwrap_or_default();
    let search = query.get("q").cloned().unwrap_or_default();
    let sort = query.get("sort").cloned().unwrap_or_default();
    let states = AppState::review_states();
    let base = match state.backend.list_drafts(Some(&states)) {
        Ok(drafts) => drafts,
        Err(error) => return failure(&state, "Review queue unavailable", &error),
    };
    let drafts = sort_drafts(filter_drafts(&base, &source, &status, &search), &sort);

    // Keep every option visible but count each row within the other row's
    // selection and the active search, so the numbers add up to what clicking
    // each chip would actually show.
    let mut names: Vec<String> = base
        .iter()
        .filter(|draft| !draft.source.is_empty())
        .map(|draft| draft.source.clone())
        .collect();
    names.sort();
    names.dedup();
    let visible_states: Vec<DraftState> = states
        .iter()
        .copied()
        .filter(|state| base.iter().any(|draft| draft.state == *state))
        .collect();
    let source_scope = filter_drafts(&base, "", &status, &search);
    let state_scope = filter_drafts(&base, &source, "", &search);
    let sources: Vec<(String, usize)> = names
        .into_iter()
        .map(|name| {
            let count = source_scope
                .iter()
                .filter(|draft| draft.source == name)
                .count();
            (name, count)
        })
        .collect();
    let statuses: Vec<(String, usize)> = visible_states
        .iter()
        .map(|state| {
            let count = state_scope
                .iter()
                .filter(|draft| draft.state == *state)
                .count();
            (state.as_str().to_string(), count)
        })
        .collect();
    let (page_drafts, page_info) = paginate(&drafts, requested_page, per_page);
    let options = DraftListOptions {
        message,
        private: private(&state),
        total: base.len(),
        matched: drafts.len(),
        sources,
        statuses,
        selected_source: source,
        selected_status: status,
        source_total: Some(source_scope.len()),
        status_total: Some(state_scope.len()),
        page: Some(page_info),
        q: search,
        sort,
    };
    let body = state.views.drafts(&page_drafts, &state.config, &options);
    page(body, StatusCode::OK)
}

async fn review_detail(
    State(state): State<AppState>,
    Path(draft_id): Path<String>,
    Query(query): Query<Params>,
) -> Response {
    let message = query.get("message").cloned().unwrap_or_default();
    let kind = query
        .get("kind")
        .cloned()
        .unwrap_or_else(|| "info".to_string());
    let draft = match state.backend.get_draft(&draft_id) {
        Ok(Some(draft)) => draft,
        Ok(None) => {
            return notice_with_status(
                &state,
                "Draft not found",
                &format!("No draft {draft_id:?}."),
                StatusCode::NOT_FOUND,
            );
        }
        Err(error) => return failure(&state, "Draft unavailable", &error),
    };
    let open = state
        .backend
        .list_drafts(Some(&AppState::review_states()))
        .unwrap_or_default();
    let image_generated = state.backend.image_is_generated(&draft);
    let next_id = AppState::next_draft_id(&draft_id, &open);
    let post = state.post_runtime(now());
    let next_post = post
        .get("next_post")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let options = DraftOptions {
        message,
        message_kind: kind,
        private: private(&state),
        image_generated,
        next_id,
        scheduling: !state.schedules.post_times.is_empty(),
        next_post,
        posting_paused: state.runtime.read().post_paused,
    };
    let body = state.views.draft(&draft, &state.config, &options);
    page(body, StatusCode::OK)
}

async fn publish_index(State(state): State<AppState>) -> Response {
    let records = match state.backend.list_published() {
        Ok(records) => records,
        Err(error) => return failure(&state, "Publish log unavailable", &error),
    };
    page(
        state.views.publish(&records, private(&state)),
        StatusCode::OK,
    )
}

async fn status_page(State(state): State<AppState>) -> Response {
    let stats = match state.backend.status() {
        Ok(stats) => stats,
        Err(error) => return failure(&state, "Status unavailable", &error),
    };
    let linkedin = state.backend.linkedin_status().await;
    let now = now();
    let health = state.health(&stats, &linkedin).0;
    let refresh = state.refresh_runtime(now);
    let scan = state.scan_runtime(now);
    let post = state.post_runtime(now);
    let token = state.token_runtime();
    let body = state.views.status(
        &state.config,
        &StatusView {
            stats: &stats,
            refresh: &refresh,
            scan: &scan,
            post: &post,
            token: &token,
            linkedin: &linkedin,
            health: &health,
        },
    );
    page(body, StatusCode::OK)
}

// --- JSON API and probes ---------------------------------------------------

async fn live() -> Response {
    json_ok(&live_view())
}

async fn ready(State(state): State<AppState>) -> Response {
    let report = match state.backend.status() {
        Ok(stats) => {
            let linkedin = state.backend.linkedin_status().await;
            state.health(&stats, &linkedin).0
        }
        Err(error) => status_failed_report(&error),
    };
    let mut names: Vec<&str> = SCHEDULER_LOOPS.to_vec();
    if !state.schedules.post_times.is_empty() {
        names.push("posting");
    }
    let loops_alive = state.runtime.loops_alive(&names);
    let not_shutting_down = !state.runtime.read().shutting_down;
    let checks = [
        ("not_shutting_down", not_shutting_down),
        ("schedulers_alive", loops_alive),
        ("state_writable", state.state_writable()),
        (
            "pipeline_ok",
            report["issues"].as_array().is_some_and(Vec::is_empty),
        ),
    ];
    let (payload, status) = readiness_view(&checks);
    json_response(
        &payload,
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
    )
}

async fn health(State(state): State<AppState>) -> Response {
    let (stats, report, status) = match state.backend.status() {
        Ok(stats) => {
            let linkedin = state.backend.linkedin_status().await;
            let (report, status) = state.health(&stats, &linkedin);
            (stats, report, status)
        }
        Err(error) => {
            let report = status_failed_report(&error);
            (Value::Null, report, 503)
        }
    };
    let runtime = state.runtime.read();
    let mut payload = match report {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let open_drafts = stats
        .get("drafts")
        .and_then(|drafts| drafts.get("open"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let now = now();
    payload.insert("busy".into(), Value::Bool(runtime.busy));
    payload.insert(
        "last_started".into(),
        opt_string(crate::state::iso(runtime.last_started)),
    );
    payload.insert(
        "last_finished".into(),
        opt_string(crate::state::iso(runtime.last_finished)),
    );
    payload.insert("last_ok".into(), opt_bool(runtime.last_ok));
    payload.insert("last_error".into(), opt_string(runtime.last_error.clone()));
    payload.insert("schedule".into(), json!(state.schedules.refresh));
    payload.insert(
        "next_refresh".into(),
        Value::String(crate::state::next_run_label(&state.schedules.refresh, now)),
    );
    payload.insert("scan_busy".into(), Value::Bool(runtime.scan_busy));
    payload.insert("scan_ok".into(), opt_bool(runtime.scan_ok));
    payload.insert("scan_error".into(), opt_string(runtime.scan_error.clone()));
    payload.insert("last_added".into(), opt_usize(runtime.last_added));
    payload.insert("scan_schedule".into(), json!(state.schedules.scan));
    payload.insert(
        "next_scan".into(),
        Value::String(crate::state::next_run_label(&state.schedules.scan, now)),
    );
    payload.insert("post_busy".into(), Value::Bool(runtime.post_busy));
    payload.insert("post_ok".into(), opt_bool(runtime.post_ok));
    payload.insert("post_error".into(), opt_string(runtime.post_error.clone()));
    payload.insert("post_errors".into(), opt_usize(runtime.post_errors));
    payload.insert("last_posted".into(), opt_usize(runtime.last_posted));
    payload.insert("post_paused".into(), Value::Bool(runtime.post_paused));
    payload.insert("publish_schedule".into(), json!(state.schedules.post_times));
    payload.insert(
        "next_publish".into(),
        Value::String(crate::state::next_run_label(
            &state.schedules.post_times,
            now,
        )),
    );
    payload.insert("open_drafts".into(), Value::from(open_drafts));
    payload.insert("shutting_down".into(), Value::Bool(runtime.shutting_down));
    payload.insert(
        "inflight_publishes".into(),
        Value::from(runtime.inflight_publishes),
    );
    drop(runtime);
    json_response(
        &Value::Object(payload),
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
    )
}

async fn metrics(State(state): State<AppState>) -> Response {
    let (health, linkedin, published) = match state.backend.status() {
        Ok(stats) => {
            let linkedin = state.backend.linkedin_status().await;
            let (health, _) = state.health(&stats, &linkedin);
            (health, linkedin, stats.get("published").cloned())
        }
        Err(error) => (status_failed_report(&error), Value::Null, None),
    };
    let text = {
        let runtime = state.runtime.read();
        metrics_view(&runtime, Some(&health), Some(&linkedin), published.as_ref())
    };
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
        .into_response()
}

async fn api_status(State(state): State<AppState>) -> Response {
    match state.backend.status() {
        Ok(stats) => {
            let linkedin = state.backend.linkedin_status().await;
            json_ok(&state.status_payload(&stats, &linkedin))
        }
        Err(error) => json_response(
            &json!({"error": error.to_string()}),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

/// The health report when the pipeline snapshot itself cannot be read.
fn status_failed_report(error: &ServiceError) -> Value {
    json!({
        "status": "degraded",
        "issues": [{
            "kind": "status_failed",
            "title": "Pipeline status unavailable",
            "message": error.to_string(),
            "severity": "critical",
        }],
        "checked_at": crate::state::iso(Some(now())),
    })
}

fn opt_string(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::String)
}

fn opt_bool(value: Option<bool>) -> Value {
    value.map_or(Value::Null, Value::Bool)
}

fn opt_usize(value: Option<usize>) -> Value {
    value.map_or(Value::Null, |value| Value::from(value as u64))
}

// --- actions: refresh, scan, posting --------------------------------------

async fn refresh_now(State(state): State<AppState>) -> Response {
    let shutting_down = state.runtime.read().shutting_down;
    if shutting_down {
        return json_response(
            &json!({"started": false, "reason": "shutting down"}),
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
    if state.runtime.read().busy {
        return json_response(
            &json!({"started": false, "reason": "refresh already running"}),
            StatusCode::CONFLICT,
        );
    }
    state.mark_refresh_slot();
    tokio::spawn(schedule::refresh_job(state, "manual".to_string()));
    json_ok(&json!({"started": true}))
}

async fn scan_now(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let wants_html = wants_html(&headers);
    if state.runtime.read().shutting_down {
        if wants_html {
            return redirect(&format!("/review?message={}", quote("Shutting down")));
        }
        return json_response(
            &json!({"started": false, "reason": "shutting down"}),
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
    if state.runtime.read().scan_busy {
        if wants_html {
            return redirect(&format!(
                "/review?message={}",
                quote("Scan already running")
            ));
        }
        return json_response(
            &json!({"started": false, "reason": "scan already running"}),
            StatusCode::CONFLICT,
        );
    }
    state.mark_scan_slot();
    tokio::spawn(schedule::scan_job(state, "manual".to_string()));
    if wants_html {
        return redirect(&format!(
            "/review?message={}",
            quote("Scan started — refresh shortly")
        ));
    }
    json_ok(&json!({"started": true}))
}

async fn publish_run(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let wants_html = wants_html(&headers);
    let form = if wants_html {
        parse_form(&body)
    } else {
        Vec::new()
    };
    let target = safe_local_path(form_get(&form, "next").unwrap_or_default(), "/review");
    if state.runtime.read().shutting_down {
        if wants_html {
            return redirect(&message_url(&target, "Shutting down"));
        }
        return json_response(
            &json!({"started": false, "reason": "shutting down"}),
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
    if state.runtime.read().post_busy {
        if wants_html {
            return redirect(&message_url(&target, "Posting already running"));
        }
        return json_response(
            &json!({"started": false, "reason": "posting already running"}),
            StatusCode::CONFLICT,
        );
    }
    schedule::reseed_post_slots(&state);
    tokio::spawn(schedule::post_job(state, "manual".to_string(), None));
    if wants_html {
        return redirect(&message_url(
            &target,
            "Posting started — the approved queue drains shortly",
        ));
    }
    json_ok(&json!({"started": true}))
}

async fn publish_pause(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let wants_html = wants_html(&headers);
    state.set_post_paused(true);
    let message = "Posting paused — the scheduler skips its slots until you resume. Post approved now still works.";
    if wants_html {
        return redirect(&message_url("/", message));
    }
    json_ok(&json!({"paused": true, "message": message}))
}

async fn publish_resume(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let wants_html = wants_html(&headers);
    state.set_post_paused(false);
    let message = "Posting resumed — the next scheduled slot posts again.";
    if wants_html {
        return redirect(&message_url("/", message));
    }
    json_ok(&json!({"paused": false, "message": message}))
}

// --- post queue ordering and manual send ----------------------------------

async fn queue_order(State(state): State<AppState>, body: Bytes) -> Response {
    let decoded: Result<Value, _> = serde_json::from_slice(&body);
    let Ok(decoded) = decoded else {
        return json_response(
            &json!({"ok": false, "error": "invalid JSON body"}),
            StatusCode::BAD_REQUEST,
        );
    };
    let ids = decoded.get("ids").and_then(Value::as_array).cloned();
    let Some(ids) = ids else {
        return json_response(
            &json!({"ok": false, "error": "'ids' must be a list"}),
            StatusCode::BAD_REQUEST,
        );
    };
    let ids: Vec<String> = ids
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect();
    match state.backend.set_queue_order(&ids) {
        Ok(queue) => {
            let order: Vec<&str> = queue.iter().map(|draft| draft.id.as_str()).collect();
            json_ok(&json!({"ok": true, "order": order}))
        }
        Err(error @ ServiceError::Refused(_)) => json_response(
            &json!({"ok": false, "error": error.to_string()}),
            StatusCode::BAD_REQUEST,
        ),
        Err(error) => failure(&state, "Cannot reorder", &error),
    }
}

async fn queue_reset(State(state): State<AppState>, body: Bytes) -> Response {
    let form = parse_form(&body);
    let target = safe_local_path(form_get(&form, "next").unwrap_or_default(), "/");
    match state.backend.reset_queue_order() {
        Ok(cleared) => {
            let text = if cleared > 0 {
                format!("Cleared the manual order on {cleared} draft(s); back to oldest first.")
            } else {
                "Nothing to reset — the queue was already in its default order.".to_string()
            };
            redirect(&message_url(&target, &text))
        }
        Err(error) => failure(&state, "Cannot reset", &error),
    }
}

async fn queue_move(
    State(state): State<AppState>,
    Path(draft_id): Path<String>,
    body: Bytes,
) -> Response {
    let form = parse_form(&body);
    let direction = form_get(&form, "direction").unwrap_or_default().to_string();
    let target = safe_local_path(form_get(&form, "next").unwrap_or_default(), "/");
    match state.backend.move_in_queue(&draft_id, &direction) {
        Ok(queue) => {
            let position = queue
                .iter()
                .position(|draft| draft.id == draft_id)
                .map(|index| index + 1);
            let text = match position {
                Some(position) => format!("Moved to position {position} of {}.", queue.len()),
                None => "Moved.".to_string(),
            };
            redirect(&message_url(&target, &text))
        }
        Err(error @ ServiceError::Refused(_)) => notice_with_status(
            &state,
            "Cannot reorder",
            &error.to_string(),
            StatusCode::BAD_REQUEST,
        ),
        Err(error) => failure(&state, "Cannot reorder", &error),
    }
}

async fn queue_destinations(
    State(state): State<AppState>,
    Path(draft_id): Path<String>,
    body: Bytes,
) -> Response {
    let form = parse_form(&body);
    let target = safe_local_path(form_get(&form, "next").unwrap_or_default(), "/");
    let wanted = form_all(&form, "destinations");
    if let Err(error) = retarget(&state, &draft_id, &wanted) {
        return notice_with_status(
            &state,
            "Cannot retarget",
            &error.to_string(),
            StatusCode::BAD_REQUEST,
        );
    }
    let labels = if wanted.is_empty() {
        "no destination".to_string()
    } else {
        wanted.join(", ")
    };
    redirect(&message_url(&target, &format!("Retargeted to {labels}.")))
}

fn retarget(state: &AppState, draft_id: &str, wanted: &[String]) -> Result<(), ServiceError> {
    let draft = state
        .backend
        .get_draft(draft_id)?
        .ok_or_else(|| ServiceError::Refused(format!("no draft {draft_id:?}")))?;
    if draft.state != DraftState::Approved {
        return Err(ServiceError::Refused(format!(
            "draft {draft_id:?} is not in the post queue; retarget it on /review/{draft_id}"
        )));
    }
    let missing: Vec<String> = draft
        .posted_destinations()
        .into_iter()
        .filter(|name| !wanted.contains(name))
        .collect();
    if !missing.is_empty() {
        return Err(ServiceError::Refused(format!(
            "cannot drop already-posted destination(s): {}",
            missing.join(", ")
        )));
    }
    let request = EditRequest {
        destinations: Some(wanted.to_vec()),
        ..EditRequest::default()
    };
    state.backend.edit_draft(draft_id, &request)?;
    Ok(())
}

async fn queue_publish(
    State(state): State<AppState>,
    Path(draft_id): Path<String>,
    body: Bytes,
) -> Response {
    let form = parse_form(&body);
    let target = safe_local_path(
        form_get(&form, "next").unwrap_or_default(),
        "/queue#post-queue",
    );
    let destination = form_get(&form, "destination").filter(|value| !value.is_empty());
    if state.runtime.read().shutting_down {
        return redirect(&message_url(&target, "Shutting down."));
    }
    let Ok(guard) = state.runtime.begin_publish() else {
        return notice_with_status(
            &state,
            "Shutting down",
            "The service is shutting down; try again shortly.",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    };
    let result = state
        .backend
        .publish_draft(&draft_id, private(&state), true, destination, false)
        .await;
    drop(guard);
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error @ ServiceError::Refused(_)) => {
            return redirect(&message_url(&target, &format!("Cannot post: {error}")));
        }
        Err(error @ ServiceError::Destination(_)) => {
            return redirect(&message_url(&target, &format!("Post failed: {error}")));
        }
        Err(error) => return failure(&state, "Cannot post", &error),
    };
    let text = if outcome.results.is_empty() {
        "Nothing to post — already sent to every destination.".to_string()
    } else if outcome.private {
        let ids: Vec<String> = outcome
            .results
            .iter()
            .map(|entry| {
                if entry.permalink.is_empty() {
                    entry.post_id.clone()
                } else {
                    entry.permalink.clone()
                }
            })
            .collect();
        format!(
            "Posted privately (unpublished, admins only): {}. Draft kept in the queue.",
            quoted_list(&ids)
        )
    } else {
        let parts: Vec<String> = outcome
            .results
            .iter()
            .map(|entry| {
                let link = if entry.permalink.is_empty() {
                    &entry.post_id
                } else {
                    &entry.permalink
                };
                format!("{}: {link}", entry.destination)
            })
            .collect();
        format!("Posted {}", parts.join("; "))
    };
    if !outcome.results.is_empty() && !outcome.private && !state.runtime.read().shutting_down {
        tokio::spawn(schedule::refresh_job(
            state.clone(),
            format!("after manual post {draft_id}"),
        ));
    }
    redirect(&message_url(&target, &text))
}

fn quoted_list(values: &[String]) -> String {
    let quoted: Vec<String> = values.iter().map(|value| format!("'{value}'")).collect();
    format!("[{}]", quoted.join(", "))
}

// --- review actions --------------------------------------------------------

fn edit_request(form: &[(String, String)]) -> Result<EditRequest, ServiceError> {
    let hashtags = form_get(form, "hashtags").map(str::to_string);
    let destinations = if form_has(form, "destinations_field") {
        Some(form_all(form, "destinations"))
    } else {
        None
    };
    let video_mode = match form_get(form, "video_mode").filter(|value| !value.is_empty()) {
        Some(text) => Some(
            text.parse::<VideoMode>()
                .map_err(|error| ServiceError::Refused(error.to_string()))?,
        ),
        None => None,
    };
    Ok(EditRequest {
        caption: Some(form_get(form, "caption").unwrap_or_default().to_string()),
        hashtags,
        destinations,
        video_mode,
        mark_written: true,
        ..EditRequest::default()
    })
}

async fn review_publish(
    State(state): State<AppState>,
    Path(draft_id): Path<String>,
    body: Bytes,
) -> Response {
    let form = parse_form(&body);
    let dry_run = form_truthy(form_get(&form, "dry_run"));
    let approve = form_truthy(form_get(&form, "approve"));
    let destination = form_get(&form, "destination").filter(|value| !value.is_empty());
    let request = match edit_request(&form) {
        Ok(request) => request,
        Err(error) => return failure(&state, "Cannot publish", &error),
    };
    if let Err(error) = state.backend.edit_draft(&draft_id, &request) {
        return failure(&state, "Cannot publish", &error);
    }
    if approve {
        // Approve & schedule: save the edits, then queue for the poster.
        if let Err(error) = state.backend.approve_draft(&draft_id) {
            return notice_with_status(
                &state,
                "Cannot approve",
                &error.to_string(),
                StatusCode::BAD_REQUEST,
            );
        }
        let paused = state.runtime.read().post_paused;
        let next_post = state
            .post_runtime(now())
            .get("next_post")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let text = if paused {
            "Approved — posting is paused, so it waits until you resume. Post now sends it immediately."
                .to_string()
        } else if state.schedules.post_times.is_empty() {
            "Approved — the queue is drained. Post now sends it immediately.".to_string()
        } else {
            format!(
                "Approved — posts at the next slot ({next_post}). Post now sends it immediately."
            )
        };
        return redirect(&format!(
            "/review/{}?message={}&kind=success",
            quote(&draft_id),
            quote(&text)
        ));
    }
    let Ok(guard) = state.runtime.begin_publish() else {
        return notice_with_status(
            &state,
            "Shutting down",
            "The service is shutting down; try again shortly.",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    };
    let result = state
        .backend
        .publish_draft(&draft_id, private(&state), true, destination, dry_run)
        .await;
    drop(guard);
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error @ ServiceError::Refused(_)) => {
            return notice_with_status(
                &state,
                "Cannot publish",
                &error.to_string(),
                StatusCode::BAD_REQUEST,
            );
        }
        Err(error @ ServiceError::Destination(_)) => {
            return notice_with_status(
                &state,
                "Publish failed",
                &error.to_string(),
                StatusCode::BAD_GATEWAY,
            );
        }
        Err(error) => return failure(&state, "Cannot publish", &error),
    };
    let (text, kind) = if dry_run {
        let suffix = if private(&state) { " unpublished" } else { "" };
        let names: Vec<String> = outcome
            .results
            .iter()
            .map(|entry| entry.destination.clone())
            .collect();
        (
            format!("Dry run: would post{suffix} to {}.", quoted_list(&names)),
            "info",
        )
    } else if outcome.private {
        let ids: Vec<String> = outcome
            .results
            .iter()
            .map(|entry| {
                if entry.permalink.is_empty() {
                    entry.post_id.clone()
                } else {
                    entry.permalink.clone()
                }
            })
            .collect();
        (
            format!(
                "Posted privately (unpublished, admins only): {}. Draft kept in the review queue.",
                quoted_list(&ids)
            ),
            "warning",
        )
    } else {
        let parts: Vec<String> = outcome
            .results
            .iter()
            .map(|entry| {
                let link = if entry.permalink.is_empty() {
                    &entry.post_id
                } else {
                    &entry.permalink
                };
                format!("{}: {link}", entry.destination)
            })
            .collect();
        let text = if parts.is_empty() {
            "Nothing to post.".to_string()
        } else {
            format!("Posted {}", parts.join("; "))
        };
        (text, "success")
    };
    redirect(&format!(
        "/review/{}?message={}&kind={kind}",
        quote(&draft_id),
        quote(&text)
    ))
}

async fn review_save(
    State(state): State<AppState>,
    Path(draft_id): Path<String>,
    body: Bytes,
) -> Response {
    let form = parse_form(&body);
    let request = match edit_request(&form) {
        Ok(request) => request,
        Err(error) => return failure(&state, "Cannot save", &error),
    };
    if let Err(error) = state.backend.edit_draft(&draft_id, &request) {
        return failure(&state, "Cannot save", &error);
    }
    redirect(&format!(
        "/review/{}?message={}&kind=success",
        quote(&draft_id),
        quote("Saved. Your edits are live.")
    ))
}

async fn review_unapprove(State(state): State<AppState>, Path(draft_id): Path<String>) -> Response {
    if let Err(error) = state.backend.unapprove_draft(&draft_id) {
        return notice_with_status(
            &state,
            "Cannot unapprove",
            &error.to_string(),
            StatusCode::BAD_REQUEST,
        );
    }
    let text = "Unapproved — back in the review queue and no longer scheduled to post.";
    redirect(&format!(
        "/review/{}?message={}&kind=warning",
        quote(&draft_id),
        quote(text)
    ))
}

async fn review_reject(State(state): State<AppState>, Path(draft_id): Path<String>) -> Response {
    if let Err(error) = state.backend.reject_draft(&draft_id) {
        return notice_with_status(
            &state,
            "Cannot reject",
            &error.to_string(),
            StatusCode::BAD_REQUEST,
        );
    }
    redirect("/review")
}

async fn review_restore_image(
    State(state): State<AppState>,
    Path(draft_id): Path<String>,
) -> Response {
    let target = format!("/review/{}", quote(&draft_id));
    match state.backend.restore_source_image(&draft_id).await {
        Ok(_) => redirect(&format!(
            "{target}?message={}&kind=success",
            quote("Restored the source post’s own image.")
        )),
        Err(error @ ServiceError::Refused(_)) => redirect(&format!(
            "{target}?message={}&kind=warning",
            quote(&error.to_string())
        )),
        Err(error) => failure(&state, "Cannot restore the image", &error),
    }
}

// --- media and legacy paths ------------------------------------------------

async fn favicon(State(state): State<AppState>) -> Response {
    let mut response = state.views.favicon().into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    response
}

async fn favicon_ico() -> Response {
    Redirect::temporary("/favicon.svg").into_response()
}

async fn stored_image(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    let path = media::valid_name(&name)
        .then(|| media::images_dir(&state.paths, &state.config).join(&name));
    let Some(path) = path else {
        return not_found_text("no such image");
    };
    match tokio::fs::read(&path).await {
        Ok(data) => {
            let mut response = (StatusCode::OK, data).into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(media::media_type(&name)),
            );
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            response
        }
        Err(_) => not_found_text("no such image"),
    }
}

async fn stored_video(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    let path = media::valid_video_name(&name)
        .then(|| media::videos_dir(&state.paths, &state.config).join(&name));
    let Some(path) = path else {
        return not_found_text("no such video");
    };
    let Ok(data) = tokio::fs::read(&path).await else {
        return not_found_text("no such video");
    };
    let total = data.len() as u64;
    let content_type = HeaderValue::from_static(media::video_media_type(&name));
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let mut response = match range {
        None => (StatusCode::OK, data).into_response(),
        Some(value) => {
            if let Some((start, end)) = requested_range(Some(value), total) {
                let slice = data
                    .get(start as usize..=end as usize)
                    .map(<[u8]>::to_vec)
                    .unwrap_or_default();
                let mut response = (StatusCode::PARTIAL_CONTENT, slice).into_response();
                if let Ok(content_range) =
                    HeaderValue::from_str(&format!("bytes {start}-{end}/{total}"))
                {
                    response
                        .headers_mut()
                        .insert(header::CONTENT_RANGE, content_range);
                }
                response
            } else {
                let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                if let Ok(content_range) = HeaderValue::from_str(&format!("bytes */{total}")) {
                    response
                        .headers_mut()
                        .insert(header::CONTENT_RANGE, content_range);
                }
                response
            }
        }
    };
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

/// A single byte range from a `Range: bytes=...` header, when it is satisfiable.
fn requested_range(header_value: Option<&str>, length: u64) -> Option<(u64, u64)> {
    let value = header_value?;
    let spec = value.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = match end.trim() {
        "" => length.checked_sub(1)?,
        text => text.parse().ok()?,
    };
    if start >= length || end < start {
        return None;
    }
    Some((start, end.min(length.saturating_sub(1))))
}

async fn drafts_redirect() -> Response {
    Redirect::temporary("/review").into_response()
}

async fn draft_redirect(Path(draft_id): Path<String>) -> Response {
    Redirect::temporary(&format!("/review/{}", quote(&draft_id))).into_response()
}

// --- review list helpers (pure) -------------------------------------------

/// Narrow a listing by source, state and a free-text search (`""` = off).
#[must_use]
pub fn filter_drafts(drafts: &[Draft], source: &str, state: &str, query: &str) -> Vec<Draft> {
    let needle = query.trim().to_lowercase();
    drafts
        .iter()
        .filter(|draft| source.is_empty() || draft.source == source)
        .filter(|draft| state.is_empty() || draft.state.as_str() == state)
        .filter(|draft| {
            needle.is_empty()
                || draft.title.to_lowercase().contains(&needle)
                || draft.excerpt.to_lowercase().contains(&needle)
                || draft.caption.to_lowercase().contains(&needle)
        })
        .cloned()
        .collect()
}

fn sort_key(draft: &Draft) -> (DateTime<Utc>, DateTime<Utc>) {
    let queued = social_bot_domain::drafts::parse_when(&draft.created_at)
        .or_else(|| social_bot_domain::drafts::parse_when(&draft.updated_at))
        .unwrap_or_default();
    let published = social_bot_domain::drafts::parse_when(&draft.published).unwrap_or(queued);
    (published, queued)
}

/// Order the review listing for display: `newest` (default) or `oldest`.
#[must_use]
pub fn sort_drafts(mut drafts: Vec<Draft>, sort: &str) -> Vec<Draft> {
    if sort == "oldest" {
        drafts.sort_by_key(sort_key);
    } else {
        drafts.sort_by_key(|draft| std::cmp::Reverse(sort_key(draft)));
    }
    drafts
}

/// Slice an ordered listing into one page plus its metadata.
#[must_use]
pub fn paginate(drafts: &[Draft], page: usize, per_page: usize) -> (Vec<Draft>, Value) {
    let total = drafts.len();
    if per_page == 0 {
        return (
            drafts.to_vec(),
            json!({
                "page": 1,
                "per_page": total,
                "total": total,
                "pages": 1,
                "has_prev": false,
                "has_next": false,
            }),
        );
    }
    let pages = total.div_ceil(per_page).max(1);
    let current = page.max(1).min(pages);
    let start = (current - 1) * per_page;
    let end = (start + per_page).min(total);
    let items = drafts
        .get(start..end)
        .map(<[Draft]>::to_vec)
        .unwrap_or_default();
    (
        items,
        json!({
            "page": current,
            "per_page": per_page,
            "total": total,
            "pages": pages,
            "has_prev": current > 1,
            "has_next": current < pages,
        }),
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    use social_bot_destinations::base::{Account, PublishResult, RefreshResult};
    use social_bot_domain::config::Config;
    use social_bot_pipeline::{PublishOutcome, ScanResult, ScheduledOutcome};
    use social_bot_store::Paths;
    use social_bot_web::{DraftListOptions, DraftOptions};

    use crate::state::{
        Backend, BoxFuture, DashboardView, ServiceError, StatusView, Views, state_path,
    };
    use crate::{App, AppOptions, build_with, schedule};

    use super::*;

    // --- the fake backend --------------------------------------------------

    #[derive(Default)]
    struct FakeData {
        drafts: Vec<Draft>,
        runtime_state: Value,
        edits: Vec<(String, Option<String>, Option<Vec<String>>)>,
        publishes: Vec<(String, Option<String>, bool)>,
        published: Vec<Value>,
        linkedin: Value,
        status_error: bool,
    }

    struct Fake {
        _dir: tempfile::TempDir,
        config: Config,
        paths: Paths,
        data: Mutex<FakeData>,
    }

    impl Fake {
        fn locked(&self) -> std::sync::MutexGuard<'_, FakeData> {
            match self.data.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            }
        }

        fn find(&self, id: &str) -> Option<Draft> {
            self.locked()
                .drafts
                .iter()
                .find(|draft| draft.id == id)
                .cloned()
        }
    }

    impl Backend for Fake {
        fn config(&self) -> &Config {
            &self.config
        }

        fn paths(&self) -> &Paths {
            &self.paths
        }

        fn status(&self) -> Result<Value, ServiceError> {
            let data = self.locked();
            if data.status_error {
                return Err(ServiceError::Failed("the queue cannot be read".into()));
            }
            let approved = data
                .drafts
                .iter()
                .filter(|draft| draft.state == DraftState::Approved)
                .count();
            Ok(json!({
                "sources": [],
                "drafts": {"total": data.drafts.len(), "open": approved, "by_state": {}},
                "seen": 0,
                "published": {
                    "total": 0,
                    "private": 0,
                    "recent": [],
                    "last_post_at": Value::Null,
                    "last_public_post_at": Value::Null,
                },
                "publish": {
                    "enabled": true,
                    "private": self.config.publish.private,
                    "destinations": ["facebook"],
                    "approved": approved,
                    "interval_days": 1,
                },
                "ideas": {"source": "atento-original", "topics": 0},
                "images": {"with_image": 0},
            }))
        }

        fn list_drafts(&self, states: Option<&[DraftState]>) -> Result<Vec<Draft>, ServiceError> {
            let data = self.locked();
            Ok(data
                .drafts
                .iter()
                .filter(|draft| states.is_none_or(|states| states.contains(&draft.state)))
                .cloned()
                .collect())
        }

        fn get_draft(&self, id: &str) -> Result<Option<Draft>, ServiceError> {
            Ok(self.find(id))
        }

        fn scheduled_queue(&self) -> Result<Vec<Draft>, ServiceError> {
            let data = self.locked();
            Ok(data
                .drafts
                .iter()
                .filter(|draft| draft.state == DraftState::Approved)
                .cloned()
                .collect())
        }

        fn list_published(&self) -> Result<Vec<Value>, ServiceError> {
            Ok(self.locked().published.clone())
        }

        fn image_is_generated(&self, _draft: &Draft) -> bool {
            false
        }

        fn edit_draft(&self, id: &str, request: &EditRequest) -> Result<Draft, ServiceError> {
            let mut data = self.locked();
            data.edits.push((
                id.to_string(),
                request.caption.clone(),
                request.destinations.clone(),
            ));
            let draft = data
                .drafts
                .iter_mut()
                .find(|draft| draft.id == id)
                .ok_or_else(|| ServiceError::Refused(format!("no draft {id:?}")))?;
            if let Some(caption) = &request.caption {
                draft.caption.clone_from(caption);
                if !caption.trim().is_empty() && draft.state == DraftState::Extracted {
                    draft.state = DraftState::AiDraft;
                }
            }
            if let Some(destinations) = &request.destinations {
                draft.destinations.clone_from(destinations);
            }
            Ok(draft.clone())
        }

        fn approve_draft(&self, id: &str) -> Result<Draft, ServiceError> {
            let mut data = self.locked();
            let draft = data
                .drafts
                .iter_mut()
                .find(|draft| draft.id == id)
                .ok_or_else(|| ServiceError::Refused(format!("no draft {id:?}")))?;
            if !draft.state.can_publish() {
                return Err(ServiceError::Refused(format!(
                    "draft {id:?} cannot be approved"
                )));
            }
            draft.state = DraftState::Approved;
            Ok(draft.clone())
        }

        fn unapprove_draft(&self, id: &str) -> Result<Draft, ServiceError> {
            let mut data = self.locked();
            let draft = data
                .drafts
                .iter_mut()
                .find(|draft| draft.id == id)
                .ok_or_else(|| ServiceError::Refused(format!("no draft {id:?}")))?;
            draft.state = DraftState::AiDraft;
            Ok(draft.clone())
        }

        fn reject_draft(&self, id: &str) -> Result<Draft, ServiceError> {
            let mut data = self.locked();
            let draft = data
                .drafts
                .iter_mut()
                .find(|draft| draft.id == id)
                .ok_or_else(|| ServiceError::Refused(format!("no draft {id:?}")))?;
            draft.state = DraftState::Rejected;
            Ok(draft.clone())
        }

        fn set_queue_order(&self, ids: &[String]) -> Result<Vec<Draft>, ServiceError> {
            let mut data = self.locked();
            let mut ordered = Vec::new();
            for id in ids {
                if let Some(draft) = data.drafts.iter().find(|draft| &draft.id == id) {
                    ordered.push(draft.clone());
                }
            }
            data.edits
                .push((format!("order:{}", ids.join(",")), None, None));
            Ok(ordered)
        }

        fn move_in_queue(&self, id: &str, direction: &str) -> Result<Vec<Draft>, ServiceError> {
            if !matches!(direction, "up" | "down" | "top" | "bottom") {
                return Err(ServiceError::Refused(format!(
                    "unknown direction {direction:?}"
                )));
            }
            let _ = id;
            self.scheduled_queue()
        }

        fn reset_queue_order(&self) -> Result<usize, ServiceError> {
            Ok(0)
        }

        fn post_schedule(&self) -> BTreeMap<String, Vec<String>> {
            BTreeMap::new()
        }

        fn destination_skip_days(&self) -> Result<BTreeMap<String, Vec<u8>>, ServiceError> {
            Ok(BTreeMap::new())
        }

        fn interval_remaining(&self, _destination: Option<&str>) -> i64 {
            0
        }

        fn read_runtime_state(&self) -> Result<Value, ServiceError> {
            let path = state_path(&self.paths, &self.config);
            match std::fs::read(&path) {
                Ok(bytes) => serde_json::from_slice(&bytes)
                    .map_err(|error| ServiceError::Failed(error.to_string())),
                Err(_) => Ok(Value::Null),
            }
        }

        fn write_runtime_state(&self, state: &Value) -> Result<(), ServiceError> {
            self.locked().runtime_state = state.clone();
            let path = state_path(&self.paths, &self.config);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| ServiceError::Failed(error.to_string()))?;
            }
            let bytes = serde_json::to_vec_pretty(state)
                .map_err(|error| ServiceError::Failed(error.to_string()))?;
            std::fs::write(&path, bytes).map_err(|error| ServiceError::Failed(error.to_string()))
        }

        fn cached_feed(
            &self,
        ) -> Result<Option<Vec<social_bot_domain::feed::FeedItem>>, ServiceError> {
            Ok(None)
        }

        fn has_reader(&self) -> bool {
            false
        }

        fn reader_name(&self) -> Option<String> {
            None
        }

        fn reader_label(&self) -> Option<String> {
            None
        }

        fn refresh(&self) -> BoxFuture<'_, Result<RefreshResult, ServiceError>> {
            Box::pin(async { Err(ServiceError::Refused("no reader".into())) })
        }

        fn account(&self) -> BoxFuture<'_, Result<Account, ServiceError>> {
            Box::pin(async { Err(ServiceError::Refused("no reader".into())) })
        }

        fn token_status(&self) -> BoxFuture<'_, Result<Value, ServiceError>> {
            Box::pin(async { Ok(json!({"valid": true})) })
        }

        fn scan_sources(&self) -> BoxFuture<'_, Result<ScanResult, ServiceError>> {
            Box::pin(async { Ok(ScanResult::default()) })
        }

        fn publish_draft<'a>(
            &'a self,
            id: &'a str,
            _private: bool,
            manual: bool,
            destination: Option<&'a str>,
            dry_run: bool,
        ) -> BoxFuture<'a, Result<PublishOutcome, ServiceError>> {
            Box::pin(async move {
                let destination = destination.unwrap_or("facebook").to_string();
                if !dry_run {
                    self.locked().publishes.push((
                        id.to_string(),
                        Some(destination.clone()),
                        manual,
                    ));
                }
                Ok(PublishOutcome {
                    results: vec![PublishResult {
                        destination,
                        post_id: if dry_run { String::new() } else { "p1".into() },
                        permalink: if dry_run {
                            "https://graph.test/POST".into()
                        } else {
                            "https://fb.test/p1".into()
                        },
                        private: false,
                    }],
                    errors: Vec::new(),
                    private: false,
                })
            })
        }

        fn publish_scheduled<'a>(
            &'a self,
            _destination: Option<&'a str>,
        ) -> BoxFuture<'a, Result<ScheduledOutcome, ServiceError>> {
            Box::pin(async {
                Ok(ScheduledOutcome {
                    posted: 0,
                    errors: Vec::new(),
                    skipped: Vec::new(),
                    results: Vec::new(),
                })
            })
        }

        fn restore_source_image<'a>(
            &'a self,
            id: &'a str,
        ) -> BoxFuture<'a, Result<Draft, ServiceError>> {
            Box::pin(async move {
                self.find(id)
                    .ok_or_else(|| ServiceError::Refused(format!("no draft {id:?}")))
            })
        }

        fn linkedin_status(&self) -> BoxFuture<'_, Value> {
            Box::pin(async { self.locked().linkedin.clone() })
        }
    }

    /// A renderer that marks which page was asked for; the markup itself is
    /// `social-bot-web`'s tested job.
    struct StubViews;

    impl Views for StubViews {
        fn favicon(&self) -> String {
            "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_string()
        }

        fn dashboard(&self, _config: &Config, view: &DashboardView<'_>) -> String {
            format!(
                "STUB:dashboard:{}:{}:{}",
                view.message, view.account_label, view.feed_count
            )
        }

        fn queue(
            &self,
            _queue: &[Draft],
            _post: Option<&Value>,
            _message: &str,
            _private: bool,
        ) -> String {
            "STUB:queue".to_string()
        }

        fn publish(&self, _records: &[Value], _private: bool) -> String {
            "STUB:publish".to_string()
        }

        fn status(&self, _config: &Config, _view: &StatusView<'_>) -> String {
            "STUB:status".to_string()
        }

        fn drafts(&self, drafts: &[Draft], _config: &Config, options: &DraftListOptions) -> String {
            let page = options
                .page
                .as_ref()
                .and_then(|page| page.get("page"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!(
                "STUB:drafts:{}:{}:{}:{}:{page}",
                drafts.len(),
                options.matched,
                options.selected_source,
                options.selected_status
            )
        }

        fn draft(&self, draft: &Draft, _config: &Config, options: &DraftOptions) -> String {
            format!(
                "STUB:draft:{}:{}:{}",
                draft.id, options.message, options.message_kind
            )
        }

        fn message(&self, title: &str, message: &str, _back: &str, _back_label: &str) -> String {
            format!("STUB:message:{title}:{message}")
        }

        fn feed_section(
            &self,
            _items: &[social_bot_domain::feed::FeedItem],
            _config: &Config,
        ) -> String {
            "STUB:feed".to_string()
        }
    }

    // --- fixtures ----------------------------------------------------------

    fn draft(id: &str, state: DraftState) -> Draft {
        Draft {
            id: id.to_string(),
            source: "atento-blog".into(),
            title: format!("Title {id}"),
            caption: String::new(),
            state,
            destinations: vec!["facebook".into()],
            published: "2026-12-01T00:00:00Z".into(),
            created_at: "2026-12-01T00:00:00Z".into(),
            ..Draft::default()
        }
    }

    fn app_with(
        drafts: Vec<Draft>,
        linkedin: Value,
        post_at: Option<Vec<String>>,
    ) -> (App, Arc<Fake>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut config = Config::default();
        config.feed.dir = root.join("feed").to_string_lossy().into_owned();
        config.review.dir = root.join("review").to_string_lossy().into_owned();
        config.publish.dir = root.join("publish").to_string_lossy().into_owned();
        config.publish.destinations = vec!["facebook".into()];
        let fake = Arc::new(Fake {
            _dir: dir,
            config,
            paths: Paths::new(root),
            data: Mutex::new(FakeData {
                drafts,
                linkedin,
                ..FakeData::default()
            }),
        });
        let options = AppOptions {
            refresh_at: Some(vec!["07:00".into()]),
            scan_at: Some(vec!["06:00".into()]),
            post_at,
            boot_refresh: false,
            boot_scan: false,
        };
        let app = build_with(fake.clone(), Arc::new(StubViews), options);
        (app, fake)
    }

    fn default_app() -> (App, Arc<Fake>) {
        app_with(
            vec![
                draft("a", DraftState::AiDraft),
                draft("b", DraftState::Approved),
            ],
            json!({"ok": false, "error": "stubbed"}),
            Some(Vec::new()),
        )
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder().uri(uri).body(Body::empty()).unwrap()
    }

    fn form_post(uri: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn post_json(uri: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    async fn send(
        app: &App,
        request: Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let response = app.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            headers,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    async fn send_raw(
        app: &App,
        request: Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let response = app.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, headers, bytes.to_vec())
    }

    #[allow(
        clippy::needless_pass_by_value,
        reason = "the response is a test helper's owned result"
    )]
    fn json_body(response: (StatusCode, axum::http::HeaderMap, String)) -> Value {
        serde_json::from_str(&response.2).unwrap_or(Value::Null)
    }

    // --- route smoke tests (ported from tests/test_web_routes.py) ---------

    #[tokio::test]
    async fn liveness_and_favicon() {
        let (app, _fake) = default_app();
        let live = send(&app, get("/live")).await;
        assert_eq!(live.0, StatusCode::OK);
        assert_eq!(json_body(live), json!({"status": "alive"}));

        let favicon = send(&app, get("/favicon.svg")).await;
        assert_eq!(favicon.0, StatusCode::OK);
        assert!(
            favicon.1[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .contains("svg")
        );
    }

    #[tokio::test]
    async fn operator_pages_render() {
        let (app, _fake) = default_app();
        for (path, marker) in [
            ("/", "STUB:dashboard:"),
            ("/review", "STUB:drafts:"),
            ("/queue", "STUB:queue"),
            ("/publish", "STUB:publish"),
            ("/status", "STUB:status"),
        ] {
            let response = send(&app, get(path)).await;
            assert_eq!(response.0, StatusCode::OK, "{path}");
            assert!(response.2.starts_with(marker), "{path}: {}", response.2);
        }
    }

    #[tokio::test]
    async fn json_endpoints() {
        let (app, _fake) = default_app();
        let _handles = schedule::spawn(&app.state);
        tokio::task::yield_now().await;

        let health = send(&app, get("/health")).await;
        assert_eq!(health.0, StatusCode::OK);
        assert_eq!(json_body(health)["status"], "ok");

        let status = send(&app, get("/api/status")).await;
        assert_eq!(status.0, StatusCode::OK);
        let payload = json_body(status);
        assert_eq!(payload["linkedin"]["ok"], false);
        assert!(payload.get("drafts").is_some());
        assert!(payload.get("post").is_some());
        assert_eq!(payload["lifecycle"]["inflight_publishes"], 0);

        let ready = send(&app, get("/ready")).await;
        assert_eq!(ready.0, StatusCode::OK);
        assert_eq!(json_body(ready)["status"], "ready");
    }

    #[tokio::test]
    async fn health_flags_a_broken_gateway() {
        let (app, _fake) = app_with(
            Vec::new(),
            json!({
                "configured": true,
                "ok": false,
                "error": "linkedin: cannot reach the gateway: refused",
            }),
            Some(Vec::new()),
        );
        let _handles = schedule::spawn(&app.state);
        tokio::task::yield_now().await;

        let health = send(&app, get("/health")).await;
        assert_eq!(health.0, StatusCode::SERVICE_UNAVAILABLE);
        let payload = json_body(health);
        assert_eq!(payload["status"], "degraded");
        assert!(
            payload["issues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|issue| issue["kind"] == "linkedin_gateway_down")
        );

        let metrics = send(&app, get("/metrics")).await;
        assert!(
            metrics.2.contains("social_bot_health_ok 0.0"),
            "{}",
            metrics.2
        );
        assert!(
            metrics
                .2
                .contains(r#"social_bot_issue{kind="linkedin_gateway_down"} 1.0"#),
            "{}",
            metrics.2
        );
        assert!(
            metrics.1[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .contains("version=0.0.4")
        );

        let status = json_body(send(&app, get("/api/status")).await);
        assert_eq!(status["health"]["status"], "degraded");

        // The blackbox probe watches `/ready`: an unhealthy pipeline must fail it.
        let ready = send(&app, get("/ready")).await;
        assert_eq!(ready.0, StatusCode::SERVICE_UNAVAILABLE);
        let failed = json_body(ready)["failed"].clone();
        assert!(
            failed
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "pipeline_ok"),
            "{failed}"
        );
    }

    #[tokio::test]
    async fn ready_counts_a_live_poster() {
        let (app, _fake) = app_with(Vec::new(), json!({}), Some(vec!["20:00".into()]));
        let handles = schedule::spawn(&app.state);
        tokio::task::yield_now().await;
        assert_eq!(handles.len(), 3, "refresh, scan and posting");

        let ready = send(&app, get("/ready")).await;
        assert_eq!(ready.0, StatusCode::OK);
        assert_eq!(json_body(ready)["checks"]["schedulers_alive"], true);
    }

    #[tokio::test]
    async fn pause_and_resume_round_trip() {
        let (app, fake) = default_app();

        let paused = send(&app, post_json("/publish/pause", "{}")).await;
        assert_eq!(paused.0, StatusCode::OK);
        assert_eq!(json_body(paused)["paused"], true);
        assert_eq!(
            json_body(send(&app, get("/api/status")).await)["post"]["paused"],
            true
        );
        let saved = state_path(&fake.paths, &fake.config);
        let saved: Value = serde_json::from_slice(&std::fs::read(saved).unwrap()).unwrap();
        assert_eq!(saved["post"]["paused"], true);

        let resumed = send(&app, post_json("/publish/resume", "{}")).await;
        assert_eq!(resumed.0, StatusCode::OK);
        assert_eq!(json_body(resumed)["paused"], false);
        assert_eq!(
            json_body(send(&app, get("/api/status")).await)["post"]["paused"],
            false
        );
    }

    #[tokio::test]
    async fn queue_reset_redirects() {
        let (app, _fake) = default_app();
        let response = send(&app, form_post("/queue/reset", "")).await;
        assert_eq!(response.0, StatusCode::SEE_OTHER);
        let location = response.1[header::LOCATION].to_str().unwrap();
        assert!(location.starts_with('/'), "{location}");
        assert!(location.contains("message="), "{location}");
    }

    #[tokio::test]
    async fn missing_media_and_draft_are_404() {
        let (app, _fake) = default_app();
        assert_eq!(
            send(&app, get("/videos/nope.mp4")).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(&app, get("/images/nope.png")).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(&app, get("/review/missing")).await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn stored_media_serves_bytes_and_ranges() {
        let (app, fake) = default_app();
        let images = media::images_dir(&fake.paths, &fake.config);
        let videos = media::videos_dir(&fake.paths, &fake.config);
        std::fs::create_dir_all(&images).unwrap();
        std::fs::create_dir_all(&videos).unwrap();
        std::fs::write(images.join("plate.png"), b"\x89PNG\r\n\x1a\nbytes").unwrap();
        std::fs::write(videos.join("clip.mp4"), b"0123456789").unwrap();

        let image = send_raw(&app, get("/images/plate.png")).await;
        assert_eq!(image.0, StatusCode::OK);
        assert_eq!(image.1[header::CONTENT_TYPE], "image/png");
        assert_eq!(image.2, b"\x89PNG\r\n\x1a\nbytes");

        let video = send_raw(&app, get("/videos/clip.mp4")).await;
        assert_eq!(video.0, StatusCode::OK);
        assert_eq!(video.1[header::CONTENT_TYPE], "video/mp4");
        assert_eq!(video.1[header::ACCEPT_RANGES], "bytes");
        assert_eq!(video.2, b"0123456789");

        let mut range = get("/videos/clip.mp4");
        range
            .headers_mut()
            .insert(header::RANGE, "bytes=2-5".parse().unwrap());
        let partial = send_raw(&app, range).await;
        assert_eq!(partial.0, StatusCode::PARTIAL_CONTENT);
        assert_eq!(partial.2, b"2345");
        assert_eq!(partial.1[header::CONTENT_RANGE], "bytes 2-5/10");
    }

    #[tokio::test]
    async fn unsafe_media_names_are_404() {
        let (app, _fake) = default_app();
        assert_eq!(
            send(&app, get("/images/%2e%2e%2fsecret.png")).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(&app, get("/videos/%2e%2e%2fsecret.mp4")).await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn queue_order_persists_a_partial_reorder() {
        let (app, _fake) = default_app();
        let ok = send(&app, post_json("/queue/order", r#"{"ids": ["b"]}"#)).await;
        assert_eq!(ok.0, StatusCode::OK);
        assert_eq!(json_body(ok), json!({"ok": true, "order": ["b"]}));

        let bad_json = send(&app, post_json("/queue/order", "{not json")).await;
        assert_eq!(bad_json.0, StatusCode::BAD_REQUEST);
        assert_eq!(json_body(bad_json)["error"], "invalid JSON body");

        let bad_shape = send(&app, post_json("/queue/order", r#"{"ids": "b"}"#)).await;
        assert_eq!(bad_shape.0, StatusCode::BAD_REQUEST);
        assert_eq!(json_body(bad_shape)["error"], "'ids' must be a list");
    }

    #[tokio::test]
    async fn review_save_then_approve() {
        let (app, fake) = default_app();
        let saved = send(&app, form_post("/review/a/save", "caption=Hello+there")).await;
        assert_eq!(saved.0, StatusCode::SEE_OTHER);
        assert!(
            saved.1[header::LOCATION]
                .to_str()
                .unwrap()
                .starts_with("/review/a?message=")
        );
        assert_eq!(fake.find("a").unwrap().caption, "Hello there");
        assert_eq!(fake.find("a").unwrap().state, DraftState::AiDraft);

        let approved = send(
            &app,
            form_post("/review/a/publish", "approve=on&caption=Hello"),
        )
        .await;
        assert_eq!(approved.0, StatusCode::SEE_OTHER);
        let location = approved.1[header::LOCATION].to_str().unwrap();
        assert!(location.contains("&kind=success"), "{location}");
        assert_eq!(fake.find("a").unwrap().state, DraftState::Approved);
    }

    #[tokio::test]
    async fn approving_an_unwritten_draft_is_400() {
        // A draft with no caption never leaves `extracted`, so approval is
        // refused — the route must answer 400, not 500.
        let (app, _fake) = app_with(
            vec![draft("c", DraftState::Extracted)],
            json!({"ok": false, "error": "stubbed"}),
            Some(Vec::new()),
        );
        let response = send(&app, form_post("/review/c/publish", "approve=1&caption=")).await;
        assert_eq!(response.0, StatusCode::BAD_REQUEST);
        assert!(response.2.contains("Cannot approve"), "{}", response.2);
    }

    #[tokio::test]
    async fn review_reject_redirects_to_the_queue() {
        let (app, fake) = default_app();
        let response = send(&app, form_post("/review/a/reject", "")).await;
        assert_eq!(response.0, StatusCode::SEE_OTHER);
        assert_eq!(response.1[header::LOCATION], "/review");
        assert_eq!(fake.find("a").unwrap().state, DraftState::Rejected);
    }

    #[tokio::test]
    async fn review_restore_image_redirects_with_a_notice() {
        let (app, _fake) = default_app();
        let response = send(&app, form_post("/review/a/restore-image", "")).await;
        assert_eq!(response.0, StatusCode::SEE_OTHER);
        let location = response.1[header::LOCATION].to_str().unwrap();
        assert!(location.starts_with("/review/a?message="), "{location}");
        assert!(location.ends_with("&kind=success"), "{location}");
    }

    #[tokio::test]
    async fn post_now_sends_and_redirects() {
        let (app, fake) = default_app();
        let response = send(&app, form_post("/review/b/publish", "caption=Body")).await;
        assert_eq!(response.0, StatusCode::SEE_OTHER);
        let location = response.1[header::LOCATION].to_str().unwrap();
        assert!(location.contains("Posted%20facebook%3A"), "{location}");
        let publishes = fake.locked().publishes.clone();
        assert_eq!(publishes.len(), 1);
        assert_eq!(publishes[0].0, "b");
        assert!(publishes[0].2, "a draft's Post now is a manual send");
    }

    #[tokio::test]
    async fn a_dry_run_reports_the_destination_without_posting() {
        let (app, fake) = default_app();
        let response = send(&app, form_post("/review/b/publish", "dry_run=1")).await;
        assert_eq!(response.0, StatusCode::SEE_OTHER);
        let location = response.1[header::LOCATION].to_str().unwrap();
        assert!(
            location.contains("Dry%20run%3A%20would%20post"),
            "{location}"
        );
        assert!(location.contains("%5B%27facebook%27%5D"), "{location}");
        assert_eq!(fake.locked().publishes.len(), 0);
    }

    #[tokio::test]
    async fn queue_publish_sends_one_draft() {
        let (app, fake) = default_app();
        let response = send(&app, form_post("/queue/b/publish", "destination=facebook")).await;
        assert_eq!(response.0, StatusCode::SEE_OTHER);
        let location = response.1[header::LOCATION].to_str().unwrap();
        assert!(location.starts_with("/queue?message="), "{location}");
        assert_eq!(location.rsplit('#').next(), Some("post-queue"));
        assert_eq!(fake.locked().publishes[0].1.as_deref(), Some("facebook"));
    }

    #[tokio::test]
    async fn an_unknown_move_direction_is_a_400_page() {
        let (app, _fake) = default_app();
        let response = send(
            &app,
            form_post("/queue/b/move", "direction=sideways&next=%2Fqueue"),
        )
        .await;
        assert_eq!(response.0, StatusCode::BAD_REQUEST);
        assert!(response.2.contains("Cannot reorder"), "{}", response.2);
    }

    #[tokio::test]
    async fn retargeting_refuses_a_draft_outside_the_queue() {
        let (app, _fake) = default_app();
        let response = send(
            &app,
            form_post("/queue/a/destinations", "destinations=facebook"),
        )
        .await;
        assert_eq!(response.0, StatusCode::BAD_REQUEST);
        assert!(
            response.2.contains("not in the post queue"),
            "{}",
            response.2
        );
    }

    #[tokio::test]
    async fn scan_and_refresh_conflicts_are_honest() {
        let (app, _fake) = default_app();
        app.state.runtime.read().scan_busy = true;
        app.state.runtime.read().busy = true;

        let scan = send(&app, post_json("/scan", "{}")).await;
        assert_eq!(scan.0, StatusCode::CONFLICT);
        assert_eq!(json_body(scan)["reason"], "scan already running");

        let mut html = Request::builder()
            .method("POST")
            .uri("/scan")
            .header(header::ACCEPT, "text/html")
            .body(Body::empty())
            .unwrap();
        html.headers_mut().insert(
            header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let scan_html = send(&app, html).await;
        assert_eq!(scan_html.0, StatusCode::SEE_OTHER);
        assert!(
            scan_html.1[header::LOCATION]
                .to_str()
                .unwrap()
                .starts_with("/review?message=")
        );

        let refresh = send(&app, post_json("/refresh", "{}")).await;
        assert_eq!(refresh.0, StatusCode::CONFLICT);
        assert_eq!(json_body(refresh)["reason"], "refresh already running");
    }

    #[tokio::test]
    async fn health_reports_a_failed_post_run() {
        let (app, _fake) = default_app();
        {
            let mut data = app.state.runtime.read();
            data.post_ok = Some(false);
            data.post_error = Some("draft-a: connection refused".into());
        }
        let response = send(&app, get("/health")).await;
        assert_eq!(response.0, StatusCode::SERVICE_UNAVAILABLE);
        let payload = json_body(response);
        assert_eq!(payload["issues"][0]["kind"], "post_failed");
        assert!(
            payload["issues"][0]["message"]
                .as_str()
                .unwrap()
                .contains("connection refused")
        );
        assert_eq!(payload["open_drafts"], 1);
    }

    #[tokio::test]
    async fn ready_fails_while_shutting_down() {
        let (app, _fake) = default_app();
        let _handles = schedule::spawn(&app.state);
        tokio::task::yield_now().await;
        app.state.runtime.read().shutting_down = true;
        let response = send(&app, get("/ready")).await;
        assert_eq!(response.0, StatusCode::SERVICE_UNAVAILABLE);
        let failed = json_body(response)["failed"].clone();
        assert!(
            failed
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "not_shutting_down")
        );
    }

    #[tokio::test]
    async fn a_status_read_failure_is_degraded_everywhere() {
        let (app, fake) = default_app();
        fake.locked().status_error = true;

        let health = send(&app, get("/health")).await;
        assert_eq!(health.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json_body(health)["issues"][0]["kind"], "status_failed");

        let ready = send(&app, get("/ready")).await;
        assert_eq!(ready.0, StatusCode::SERVICE_UNAVAILABLE);
        let failed = json_body(ready)["failed"].clone();
        assert!(
            failed
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "pipeline_ok")
        );

        let status = send(&app, get("/api/status")).await;
        assert_eq!(status.0, StatusCode::INTERNAL_SERVER_ERROR);

        let metrics = send(&app, get("/metrics")).await;
        assert_eq!(metrics.0, StatusCode::OK);
        assert!(
            metrics.2.contains("social_bot_health_ok 0.0"),
            "{}",
            metrics.2
        );
        assert!(
            metrics
                .2
                .contains(r#"social_bot_issue{kind="status_failed"} 1.0"#),
            "{}",
            metrics.2
        );
    }

    #[tokio::test]
    async fn startup_restores_the_persisted_scheduler_state() {
        let (app, fake) = default_app();
        let path = state_path(&fake.paths, &fake.config);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let saved = json!({
            "refresh": {"ok": false, "error": "boom"},
            "post": {"paused": true, "slot": {}},
        });
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        app.state.restore_runtime();
        assert_eq!(app.state.runtime.read().last_ok, Some(false));
        assert_eq!(app.state.runtime.read().last_error.as_deref(), Some("boom"));
        assert!(app.state.runtime.read().post_paused);
    }

    #[tokio::test]
    async fn the_scheduler_persists_its_slot_markers_at_startup() {
        let (app, fake) = app_with(Vec::new(), json!({}), Some(vec!["20:00".into()]));
        let handles = schedule::spawn(&app.state);
        let path = state_path(&fake.paths, &fake.config);
        let mut seeded = None;
        for _ in 0..100 {
            if let Ok(bytes) = std::fs::read(&path) {
                let value: Value = serde_json::from_slice(&bytes).unwrap();
                if value["post"]["slot"].get("facebook").is_some() {
                    seeded = Some(value);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        schedule::shutdown(&app.state, handles).await;
        let seeded = seeded.expect("the posting loop seeds and persists its markers");
        assert!(seeded["post"]["slot"].get("facebook").is_some());
    }

    #[tokio::test]
    async fn legacy_paths_still_redirect() {
        let (app, _fake) = default_app();
        let drafts = send(&app, get("/drafts")).await;
        assert_eq!(drafts.0, StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(drafts.1[header::LOCATION], "/review");
        let one = send(&app, get("/drafts/a")).await;
        assert_eq!(one.0, StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(one.1[header::LOCATION], "/review/a");
        let icon = send(&app, get("/favicon.ico")).await;
        assert_eq!(icon.0, StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(icon.1[header::LOCATION], "/favicon.svg");
    }

    // --- review pages ------------------------------------------------------

    #[tokio::test]
    async fn the_review_list_filters_and_pages_before_rendering() {
        let (app, _fake) = app_with(
            vec![
                draft("a", DraftState::Extracted),
                draft("b", DraftState::AiDraft),
                draft("c", DraftState::Approved),
            ],
            json!({"ok": false, "error": "stubbed"}),
            Some(Vec::new()),
        );
        let filtered = send(&app, get("/review?status=approved")).await;
        assert_eq!(filtered.0, StatusCode::OK);
        assert_eq!(filtered.2, "STUB:drafts:1:1::approved:1");

        let paged = send(&app, get("/review?per_page=1&page=2")).await;
        assert_eq!(paged.2, "STUB:drafts:1:3:::2");

        // A stale bookmark past the end renders the last page, never an empty one.
        let last = send(&app, get("/review?per_page=2&page=99")).await;
        assert_eq!(last.2, "STUB:drafts:1:3:::2");
    }

    #[tokio::test]
    async fn the_draft_page_receives_the_notice() {
        let (app, _fake) = default_app();
        let response = send(&app, get("/review/a?message=Saved.&kind=warning")).await;
        assert_eq!(response.0, StatusCode::OK);
        assert_eq!(response.2, "STUB:draft:a:Saved.:warning");
    }

    #[tokio::test]
    async fn the_dashboard_receives_its_message() {
        let (app, _fake) = default_app();
        let response = send(&app, get("/?message=Hello")).await;
        assert_eq!(response.0, StatusCode::OK);
        assert_eq!(response.2, "STUB:dashboard:Hello::0");
    }

    #[test]
    fn the_next_draft_wraps_around_the_open_queue() {
        let open = vec![
            draft("a", DraftState::Extracted),
            draft("b", DraftState::AiDraft),
        ];
        assert_eq!(AppState::next_draft_id("a", &open).as_deref(), Some("b"));
        assert_eq!(AppState::next_draft_id("b", &open).as_deref(), Some("a"));
        assert_eq!(AppState::next_draft_id("missing", &open), None);
        assert_eq!(AppState::next_draft_id("a", &open[..1]), None);
    }

    // --- review list helpers ----------------------------------------------

    fn listable(
        id: &str,
        source: &str,
        state: DraftState,
        published: &str,
        caption: &str,
    ) -> Draft {
        Draft {
            id: id.into(),
            source: source.into(),
            title: format!("Title {id}"),
            caption: caption.into(),
            state,
            published: published.into(),
            created_at: published.into(),
            ..Draft::default()
        }
    }

    #[test]
    fn filters_by_source_state_and_search() {
        let drafts = vec![
            listable(
                "a",
                "atento-blog",
                DraftState::Extracted,
                "2026-12-01T00:00:00Z",
                "Redis",
            ),
            listable(
                "b",
                "martinfowler",
                DraftState::AiDraft,
                "2026-12-02T00:00:00Z",
                "Kafka",
            ),
        ];
        assert_eq!(filter_drafts(&drafts, "atento-blog", "", "").len(), 1);
        assert_eq!(filter_drafts(&drafts, "", "ai_draft", "").len(), 1);
        assert_eq!(filter_drafts(&drafts, "", "", "kafka")[0].id, "b");
        assert_eq!(filter_drafts(&drafts, "", "", "REDIS")[0].id, "a");
        assert_eq!(filter_drafts(&drafts, "", "", "clickhouse").len(), 0);
    }

    #[test]
    fn sorts_newest_and_oldest_by_publish_date() {
        let drafts = vec![
            listable(
                "old",
                "s",
                DraftState::Extracted,
                "2026-11-01T00:00:00Z",
                "",
            ),
            listable(
                "new",
                "s",
                DraftState::Extracted,
                "2026-12-01T00:00:00Z",
                "",
            ),
        ];
        assert_eq!(sort_drafts(drafts.clone(), "")[0].id, "new");
        assert_eq!(sort_drafts(drafts.clone(), "newest")[0].id, "new");
        assert_eq!(sort_drafts(drafts, "oldest")[0].id, "old");
    }

    #[test]
    fn pagination_clamps_and_reports_its_metadata() {
        let drafts: Vec<Draft> = (0..25)
            .map(|n| {
                listable(
                    &format!("d{n}"),
                    "s",
                    DraftState::Extracted,
                    "2026-12-01T00:00:00Z",
                    "",
                )
            })
            .collect();
        let (page, info) = paginate(&drafts, 2, 10);
        assert_eq!(page.len(), 10);
        assert_eq!(info["page"], 2);
        assert_eq!(info["pages"], 3);
        assert_eq!(info["has_prev"], true);
        assert_eq!(info["has_next"], true);

        let (last, info) = paginate(&drafts, 99, 10);
        assert_eq!(last.len(), 5);
        assert_eq!(info["page"], 3);
        assert_eq!(info["has_next"], false);

        let (all, info) = paginate(&drafts, 1, 0);
        assert_eq!(all.len(), 25);
        assert_eq!(info["pages"], 1);
    }
}
