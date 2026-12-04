//! The in-process schedulers: refresh, scan and timed posting.
//!
//! Each loop is the port of the matching coroutine in `src/social_bot/web.py`:
//! it sleeps until its next slot, decides whether the slot is due, and runs the
//! job. The posting loop is the one with a real safety rule — it only ever
//! drains drafts a human already approved, it seeds each destination's slot
//! marker at startup (persisted in `data/state.json`), and it fires a
//! destination only when *today's* `due_slot` differs from that marker. A wake
//! is the union of every destination's slots, so this is what stops a wake for
//! one destination from firing another hours late.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::Local;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::AppState;
use crate::state::{
    DRAIN_TIMEOUT_SECONDS, RuntimeState, current_slot_label, due_now, next_run_label, seed_slots,
    summarize_post_errors,
};

/// How long a loop waits before its first decision, letting the server bind.
const STARTUP_GRACE: Duration = Duration::from_secs(1);
/// A fallback wait when a configured slot cannot be parsed (validation should
/// have rejected it, so this only keeps the loop alive rather than spinning).
const BROKEN_SLOT_WAIT: Duration = Duration::from_secs(60);

/// The handles of the spawned loops, so shutdown can cancel and await them.
#[derive(Debug)]
pub struct Handles {
    tasks: Vec<JoinHandle<()>>,
}

impl Handles {
    /// How many loops are running.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    /// True when no loop was spawned.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }
}

/// Mark a loop alive for as long as its task runs.
struct LoopGuard {
    runtime: RuntimeState,
    name: &'static str,
}

impl LoopGuard {
    fn new(state: &AppState, name: &'static str) -> Self {
        state.runtime.mark_loop(name, true);
        Self {
            runtime: state.runtime.clone(),
            name,
        }
    }
}

impl Drop for LoopGuard {
    fn drop(&mut self) {
        self.runtime.mark_loop(self.name, false);
    }
}

/// Spawn every configured loop.
#[must_use]
pub fn spawn(state: &AppState) -> Handles {
    let mut tasks = vec![
        tokio::spawn(scheduler_loop(state.clone())),
        tokio::spawn(scanner_loop(state.clone())),
    ];
    if state.backend.has_reader() {
        tasks.push(tokio::spawn(token_loop(state.clone())));
        tasks.push(tokio::spawn(page_loop(state.clone())));
    }
    if !state.schedules.post_times.is_empty() {
        tasks.push(tokio::spawn(posting_loop(state.clone())));
    }
    Handles { tasks }
}

/// Stop accepting publish work, drain an in-flight send, then cancel the loops.
pub async fn shutdown(state: &AppState, handles: Handles) {
    state.runtime.read().shutting_down = true;
    let inflight = state.runtime.inflight_publishes();
    if inflight > 0 {
        tracing::info!(inflight, "shutdown: draining in-flight publish(es)");
        let drained = state
            .runtime
            .wait_for_drain(Duration::from_secs_f64(DRAIN_TIMEOUT_SECONDS))
            .await;
        if !drained {
            tracing::warn!("shutdown: drain timed out");
        }
    }
    for task in &handles.tasks {
        task.abort();
    }
    for task in handles.tasks {
        let _ = task.await;
    }
}

fn now_local() -> chrono::NaiveDateTime {
    Local::now().naive_local()
}

fn wait_for(times: &[String]) -> Duration {
    match crate::state::seconds_until_any(times, now_local()) {
        Ok(seconds) if seconds.is_finite() && seconds > 0.0 => Duration::from_secs_f64(seconds),
        Ok(_) => Duration::from_secs(1),
        Err(error) => {
            tracing::error!(%error, "invalid schedule slot; backing off");
            BROKEN_SLOT_WAIT
        }
    }
}

// --- refresh ---------------------------------------------------------------

async fn scheduler_loop(state: AppState) {
    let _guard = LoopGuard::new(&state, "refresh");
    tokio::time::sleep(STARTUP_GRACE).await;
    let times = state.schedules.refresh.clone();
    tracing::info!(
        slots = %times.join(", "),
        next = %next_run_label(&times, now_local()),
        "scheduler up"
    );
    if state.schedules.boot_refresh {
        refresh_job(state.clone(), "startup".to_string()).await;
        state.runtime.read().last_slot = current_slot_label(&times, now_local());
    }
    loop {
        tokio::time::sleep(wait_for(&times)).await;
        let slot = current_slot_label(&times, now_local());
        let Some(slot) = slot else { continue };
        if state.runtime.read().last_slot.as_deref() == Some(slot.as_str()) {
            continue; // this slot already ran (startup or manual)
        }
        state.runtime.read().last_slot = Some(slot.clone());
        refresh_job(state.clone(), format!("scheduled {slot}")).await;
    }
}

/// Refresh the cached feed. A failed refresh never kills the app.
pub async fn refresh_job(state: AppState, reason: String) {
    if !state.backend.has_reader() {
        return; // no feed-capable destination is enabled
    }
    let guard = state.runtime.lock_refresh().await;
    {
        let mut data = state.runtime.read();
        if data.busy {
            return;
        }
        data.busy = true;
        data.last_started = Some(now_local());
    }
    tracing::info!(%reason, "refresh starting");
    let result = state.backend.refresh().await;
    {
        let mut data = state.runtime.read();
        match result {
            Ok(refresh) => {
                data.last_ok = Some(true);
                data.last_error = None;
                tracing::info!(%reason, posts = refresh.count, "refresh finished");
            }
            Err(error) => {
                data.last_ok = Some(false);
                data.last_error = Some(error.to_string());
                tracing::error!(%reason, %error, "refresh failed");
            }
        }
        data.last_finished = Some(now_local());
        data.busy = false;
    }
    drop(guard);
    state.runtime.persist(state.backend.as_ref());
    // A refresh needs a working token — refresh the token readout with it.
    token_job(state.clone(), format!("after refresh ({reason})")).await;
    let needs_page = state.runtime.read().page_name.is_none();
    if needs_page {
        page_job(state.clone()).await;
    }
}

// --- scan ------------------------------------------------------------------

async fn scanner_loop(state: AppState) {
    let _guard = LoopGuard::new(&state, "scan");
    tokio::time::sleep(STARTUP_GRACE).await;
    let times = state.schedules.scan.clone();
    tracing::info!(
        slots = %times.join(", "),
        next = %next_run_label(&times, now_local()),
        "scanner up"
    );
    if state.schedules.boot_scan {
        scan_job(state.clone(), "startup".to_string()).await;
        state.runtime.read().scan_slot = current_slot_label(&times, now_local());
    }
    loop {
        tokio::time::sleep(wait_for(&times)).await;
        let slot = current_slot_label(&times, now_local());
        let Some(slot) = slot else { continue };
        if state.runtime.read().scan_slot.as_deref() == Some(slot.as_str()) {
            continue;
        }
        state.runtime.read().scan_slot = Some(slot.clone());
        scan_job(state.clone(), format!("scheduled {slot}")).await;
    }
}

/// Scan source feeds into drafts. Never posts — publishing is human-gated.
pub async fn scan_job(state: AppState, reason: String) {
    let guard = state.runtime.lock_scan().await;
    {
        let mut data = state.runtime.read();
        if data.scan_busy {
            return;
        }
        data.scan_busy = true;
        data.scan_started = Some(now_local());
    }
    tracing::info!(%reason, "scan starting");
    let result = state.backend.scan_sources().await;
    {
        let mut data = state.runtime.read();
        match result {
            Ok(scan) => {
                data.scan_ok = Some(true);
                data.scan_error = None;
                data.last_added = Some(scan.queued);
                tracing::info!(%reason, added = scan.queued, seen = scan.seen, "scan finished");
                for error in &scan.errors {
                    tracing::error!(source = %source_name(error), error = %source_error(error), "scan source error");
                }
            }
            Err(error) => {
                data.scan_ok = Some(false);
                data.scan_error = Some(error.to_string());
                tracing::error!(%reason, %error, "scan failed");
            }
        }
        data.scan_finished = Some(now_local());
        data.scan_busy = false;
    }
    drop(guard);
    state.runtime.persist(state.backend.as_ref());
}

fn source_name(error: &Value) -> String {
    error
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string()
}

fn source_error(error: &Value) -> String {
    error
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("unknown error")
        .to_string()
}

// --- token and page identity ----------------------------------------------

async fn token_loop(state: AppState) {
    let _guard = LoopGuard::new(&state, "token");
    tokio::time::sleep(STARTUP_GRACE).await;
    token_job(state, "startup".to_string()).await;
}

async fn page_loop(state: AppState) {
    let _guard = LoopGuard::new(&state, "page");
    tokio::time::sleep(STARTUP_GRACE).await;
    page_job(state).await;
}

/// Check the token's validity and expiry so `/status` can display it.
pub async fn token_job(state: AppState, reason: String) {
    let busy = state.runtime.read().token_busy;
    if !state.backend.has_reader() || busy {
        return;
    }
    state.runtime.read().token_busy = true;
    let status = match state.backend.token_status().await {
        Ok(status) => status,
        Err(error) => json!({"valid": Value::Null, "error": error.to_string()}),
    };
    let destination = state.backend.reader_name();
    {
        let mut data = state.runtime.read();
        data.token_checked = Some(now_local());
        data.token_busy = false;
        data.token_error = status
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string);
        data.token_status = Some(status);
        data.token_destination = destination;
    }
    tracing::info!(%reason, "token checked");
}

/// Resolve the account's display name for the dashboard (best-effort).
pub async fn page_job(state: AppState) {
    if !state.backend.has_reader() {
        return;
    }
    match state.backend.account().await {
        Ok(account) => {
            let name = account.name.trim();
            if name.is_empty() {
                return;
            }
            let name = name.to_string();
            state.runtime.read().page_name = Some(name.clone());
            tracing::info!(page = %name, "page resolved");
        }
        Err(error) => tracing::error!(%error, "page name lookup failed"),
    }
}

// --- timed posting ---------------------------------------------------------

async fn posting_loop(state: AppState) {
    let _guard = LoopGuard::new(&state, "posting");
    tokio::time::sleep(STARTUP_GRACE).await;
    let skip_map = state
        .backend
        .destination_skip_days()
        .unwrap_or_else(|error| {
            tracing::error!(%error, "cannot read destination skip days; posting every day");
            BTreeMap::new()
        });
    for (name, slots) in &state.schedules.post {
        if slots.is_empty() {
            continue;
        }
        let skipped = skip_map.get(name).cloned().unwrap_or_default();
        if skipped.is_empty() {
            tracing::info!(destination = %name, slots = %slots.join(", "), "poster up");
        } else {
            let days: Vec<&str> = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
                .into_iter()
                .enumerate()
                .filter(|(index, _)| skipped.contains(&(*index as u8)))
                .map(|(_, day)| day)
                .collect();
            tracing::info!(
                destination = %name,
                slots = %slots.join(", "),
                skips = %days.join(", "),
                "poster up"
            );
        }
    }
    let post_times = state.schedules.post_times.clone();
    tracing::info!(
        next = %next_run_label(&post_times, now_local()),
        "poster up: next wake"
    );
    // Seed the already-passed slots before the first wake. The loop wakes on
    // the union of every destination's slots; without this a wake for one
    // destination would fire every other destination whose marker is stale.
    let seed = seed_slots(&state.schedules.post, now_local());
    state.runtime.read().post_slot = seed;
    state.runtime.persist(state.backend.as_ref());
    loop {
        tokio::time::sleep(wait_for(&post_times)).await;
        let due = {
            let data = state.runtime.read();
            due_now(
                &state.schedules.post,
                &data.post_slot,
                &skip_map,
                now_local(),
            )
        };
        for (name, slot) in due {
            state
                .runtime
                .read()
                .post_slot
                .insert(name.clone(), Some(slot.clone()));
            let paused = state.runtime.read().post_paused;
            if paused {
                // Paused: consume the slot anyway, so resuming posts from the
                // next slot rather than firing a backlog of missed ones.
                tracing::info!(%name, %slot, "posting paused — skipping slot");
                continue;
            }
            post_job(
                state.clone(),
                format!("scheduled {slot} {name}"),
                Some(name.clone()),
            )
            .await;
        }
    }
}

/// Post a slot's worth of human-approved drafts. Never approves.
pub async fn post_job(state: AppState, reason: String, destination: Option<String>) {
    let guard = state.runtime.lock_post().await;
    {
        let mut data = state.runtime.read();
        if data.post_busy {
            return;
        }
        data.post_busy = true;
        data.post_started = Some(now_local());
    }
    tracing::info!(%reason, "posting starting");
    let result = state
        .backend
        .publish_scheduled(destination.as_deref())
        .await;
    let posted = match result {
        Ok(outcome) => {
            // A drain that returns without raising is not automatically a
            // success: per-draft failures travel in `errors`, and a run where
            // every send failed must never read as "last run ok".
            let errors = &outcome.errors;
            {
                let mut data = state.runtime.read();
                data.post_ok = Some(errors.is_empty());
                data.post_error = if errors.is_empty() {
                    None
                } else {
                    Some(summarize_post_errors(errors))
                };
                data.post_errors = Some(errors.len());
                data.last_posted = Some(outcome.posted);
            }
            for (id, error) in errors {
                tracing::error!(%id, %error, "posting error");
            }
            tracing::info!(%reason, posted = outcome.posted, "posting finished");
            outcome.posted
        }
        Err(error) => {
            let mut data = state.runtime.read();
            data.post_ok = Some(false);
            data.post_error = Some(error.to_string());
            tracing::error!(%reason, %error, "posting failed");
            0
        }
    };
    {
        let mut data = state.runtime.read();
        data.post_finished = Some(now_local());
        data.post_busy = false;
    }
    drop(guard);
    state.runtime.persist(state.backend.as_ref()); // durable slot markers
    // A post lands in the feed, so refresh the cache right away instead of
    // waiting for the next refresh slot: the dashboard shows it now.
    let shutting_down = state.runtime.read().shutting_down;
    if posted > 0 && !shutting_down {
        refresh_job(state, format!("after posting ({reason})")).await;
    }
}

/// Reset this run's slot markers to what is already due today.
///
/// A manual drain (`POST /publish/run`) seeds them just like startup does, so
/// running it by hand cannot leave a stale marker behind for the poster.
pub fn reseed_post_slots(state: &AppState) {
    let seed = seed_slots(&state.schedules.post, now_local());
    state.runtime.read().post_slot = seed;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::state::{DRAIN_TIMEOUT_SECONDS, due_now, post_times, seconds_until_any, seed_slots};
    use chrono::NaiveDate;
    use social_bot_domain::schedule::{
        current_slot, due_slot, next_post_at, next_run_at, seconds_until, slot_time,
    };

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn at(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> chrono::NaiveDateTime {
        date(year, month, day).and_hms_opt(hour, minute, 0).unwrap()
    }

    fn schedule(pairs: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(name, slots)| {
                (
                    (*name).to_string(),
                    slots.iter().map(|slot| (*slot).to_string()).collect(),
                )
            })
            .collect()
    }

    // --- slot windows (ported from TestSlotWindows) -----------------------

    #[test]
    fn invalid_slots_are_rejected() {
        for bad in ["7", "0700", "24:00", "12:60", "aa:bb", "", "-1:00"] {
            assert!(slot_time(bad, date(2026, 9, 10)).is_err(), "input {bad:?}");
        }
    }

    #[test]
    fn a_fixed_time_is_unchanged() {
        assert_eq!(
            slot_time("07:00", date(2026, 9, 10)).unwrap(),
            at(2026, 9, 10, 7, 0)
        );
    }

    #[test]
    fn a_window_time_is_inside_and_on_the_day() {
        let moment = slot_time("19:30-21:00", date(2026, 9, 10)).unwrap();
        assert_eq!(moment.date(), date(2026, 9, 10));
        assert!(moment >= at(2026, 9, 10, 19, 30));
        assert!(moment < at(2026, 9, 10, 21, 0));
    }

    #[test]
    fn a_window_time_is_stable_for_the_day() {
        assert_eq!(
            slot_time("19:30-21:00", date(2026, 9, 10)).unwrap(),
            slot_time("19:30-21:00", date(2026, 9, 10)).unwrap()
        );
    }

    #[test]
    fn seconds_until_a_window_lands_in_the_window() {
        let now = at(2026, 9, 10, 12, 0);
        let seconds = seconds_until("19:30-21:00", now).unwrap();
        let target = now + chrono::Duration::seconds(seconds as i64);
        assert!(target >= at(2026, 9, 10, 19, 30));
        assert!(target < at(2026, 9, 10, 21, 0));
    }

    #[test]
    fn current_slot_uses_today_once_past_the_window() {
        let slot = current_slot(&["19:30-21:00".to_string()], at(2026, 9, 10, 23, 0))
            .unwrap()
            .expect("a slot");
        assert!(slot.starts_with("2026-09-10 "), "{slot}");
        assert!(slot.as_str() >= "2026-09-10 19:30", "{slot}");
        assert!(slot.as_str() < "2026-09-10 21:00", "{slot}");
    }

    #[test]
    fn current_slot_uses_yesterday_before_the_window() {
        let slot = current_slot(&["19:30-21:00".to_string()], at(2026, 9, 10, 12, 0))
            .unwrap()
            .expect("a slot");
        assert!(slot.starts_with("2026-09-09 "), "{slot}");
    }

    // --- seconds until (ported from TestSecondsUntil) ---------------------

    #[test]
    fn seconds_until_later_today() {
        assert_eq!(
            seconds_until("07:00", at(2026, 9, 10, 6, 0)).unwrap(),
            3600.0
        );
    }

    #[test]
    fn seconds_until_already_passed_rolls_to_tomorrow() {
        assert_eq!(
            seconds_until("07:00", at(2026, 9, 10, 8, 0)).unwrap(),
            23.0 * 3600.0
        );
    }

    #[test]
    fn seconds_until_exactly_at_the_time_rolls_forward() {
        assert_eq!(
            seconds_until("07:00", at(2026, 9, 10, 7, 0)).unwrap(),
            24.0 * 3600.0
        );
    }

    #[test]
    fn seconds_until_any_picks_the_nearest() {
        let now = at(2026, 9, 10, 6, 0);
        assert_eq!(
            seconds_until_any(&["07:00".into(), "19:00".into()], now).unwrap(),
            3600.0
        );
        assert_eq!(
            seconds_until_any(&["19:00".into(), "07:00".into()], now).unwrap(),
            3600.0
        );
    }

    // --- next run (ported from TestNextRunAt) -----------------------------

    #[test]
    fn next_run_is_today_when_ahead() {
        let times = ["07:00".to_string(), "19:00".to_string()];
        assert_eq!(
            next_run_at(&times, at(2026, 9, 10, 18, 0)).unwrap(),
            at(2026, 9, 10, 19, 0)
        );
    }

    #[test]
    fn next_run_rolls_to_tomorrow() {
        let times = ["07:00".to_string(), "19:00".to_string()];
        assert_eq!(
            next_run_at(&times, at(2026, 9, 10, 20, 0)).unwrap(),
            at(2026, 9, 11, 7, 0)
        );
    }

    // --- next post (ported from TestNextPostAt) ---------------------------

    fn next_post(
        times: &[&str],
        remaining: i64,
        now: chrono::NaiveDateTime,
        skip: &[u8],
    ) -> Option<chrono::NaiveDateTime> {
        let times: Vec<String> = times.iter().map(|slot| (*slot).to_string()).collect();
        next_post_at(&times, remaining, now, Some(skip)).unwrap()
    }

    #[test]
    fn no_schedule_is_none() {
        assert_eq!(next_post(&[], 2, at(2026, 9, 12, 15, 57), &[]), None);
    }

    #[test]
    fn without_a_hold_it_is_the_next_wake() {
        assert_eq!(
            next_post(&["09:00", "20:00"], 0, at(2026, 9, 12, 15, 57), &[]),
            Some(at(2026, 9, 12, 20, 0))
        );
    }

    #[test]
    fn a_hold_lands_on_the_day_the_gate_lifts() {
        assert_eq!(
            next_post(&["09:00", "20:00"], 1, at(2026, 9, 12, 15, 57), &[]),
            Some(at(2026, 9, 13, 9, 0))
        );
    }

    #[test]
    fn a_hold_picks_the_earliest_of_several_slots() {
        assert_eq!(
            next_post(&["20:00", "09:00"], 2, at(2026, 9, 12, 15, 57), &[]),
            Some(at(2026, 9, 14, 9, 0))
        );
    }

    #[test]
    fn a_hold_with_a_window_lands_inside_the_window() {
        let moment =
            next_post(&["19:30-21:00"], 1, at(2026, 9, 12, 15, 57), &[]).expect("a moment");
        assert_eq!(moment.date(), date(2026, 9, 13));
        assert!(moment >= at(2026, 9, 13, 19, 30));
        assert!(moment < at(2026, 9, 13, 21, 0));
    }

    #[test]
    fn skip_days_walk_past_the_weekend() {
        // Friday evening: the next wake is Saturday, but the skip holds to Monday.
        assert_eq!(
            next_post(&["14:00"], 0, at(2026, 10, 16, 21, 0), &[5, 6]),
            Some(at(2026, 10, 19, 14, 0))
        );
    }

    #[test]
    fn skip_days_keep_a_weekday_wake() {
        assert_eq!(
            next_post(&["14:00"], 0, at(2026, 10, 14, 10, 0), &[5, 6]),
            Some(at(2026, 10, 14, 14, 0))
        );
    }

    #[test]
    fn skip_days_apply_past_the_interval() {
        assert_eq!(
            next_post(&["14:00"], 1, at(2026, 10, 16, 10, 0), &[5, 6]),
            Some(at(2026, 10, 19, 14, 0))
        );
    }

    // --- current slot (ported from TestCurrentSlot) -----------------------

    fn current(times: &[&str], now: chrono::NaiveDateTime) -> Option<String> {
        let times: Vec<String> = times.iter().map(|slot| (*slot).to_string()).collect();
        current_slot(&times, now).unwrap()
    }

    #[test]
    fn current_slot_is_the_most_recent_today() {
        assert_eq!(
            current(&["07:00", "19:00"], at(2026, 9, 10, 12, 0)).as_deref(),
            Some("2026-09-10 07:00")
        );
    }

    #[test]
    fn current_slot_after_the_evening_run() {
        assert_eq!(
            current(&["07:00", "19:00"], at(2026, 9, 10, 20, 0)).as_deref(),
            Some("2026-09-10 19:00")
        );
    }

    #[test]
    fn current_slot_before_the_first_uses_yesterday() {
        assert_eq!(
            current(&["07:00", "19:00"], at(2026, 9, 10, 6, 0)).as_deref(),
            Some("2026-09-09 19:00")
        );
    }

    // --- due slot (ported from TestDueSlot) ------------------------------

    fn due(times: &[&str], now: chrono::NaiveDateTime) -> Option<String> {
        let times: Vec<String> = times.iter().map(|slot| (*slot).to_string()).collect();
        due_slot(&times, now).unwrap()
    }

    #[test]
    fn todays_most_recent_slot_is_due_once_past() {
        assert_eq!(
            due(&["07:00", "19:00"], at(2026, 9, 10, 20, 0)).as_deref(),
            Some("2026-09-10 19:00")
        );
    }

    #[test]
    fn nothing_is_due_before_todays_first_slot() {
        assert_eq!(due(&["07:00", "19:00"], at(2026, 9, 10, 6, 0)), None);
    }

    #[test]
    fn nothing_is_due_for_a_window_still_ahead() {
        assert_eq!(due(&["19:30-21:00"], at(2026, 9, 10, 12, 0)), None);
    }

    #[test]
    fn a_window_is_due_inside_and_after_it() {
        // The window's minute is hashed per day, so anchor to the instant it
        // actually picks rather than a literal clock time.
        let moment = slot_time("19:30-21:00", date(2026, 9, 10)).unwrap();
        let inside =
            due(&["19:30-21:00"], moment + chrono::Duration::minutes(1)).expect("due inside");
        let after = due(&["19:30-21:00"], at(2026, 9, 10, 23, 0)).expect("due after");
        assert_eq!(inside, after);
        assert!(inside.starts_with("2026-09-10 "), "{inside}");
        assert!(inside.as_str() >= "2026-09-10 19:30", "{inside}");
        assert!(inside.as_str() < "2026-09-10 21:00", "{inside}");
    }

    #[test]
    fn a_union_wake_does_not_make_a_later_destination_due() {
        // The Oct 2026 bug: the loop woke at LinkedIn's 14:25 and also fired
        // Facebook with yesterday's 20:12 slot.
        let now = at(2026, 10, 14, 14, 25);
        assert_eq!(due(&["20:00"], now), None);
        assert_eq!(due(&["14:00"], now).as_deref(), Some("2026-10-14 14:00"));
    }

    #[test]
    fn an_empty_schedule_is_never_due() {
        assert_eq!(due(&[], at(2026, 9, 10, 12, 0)), None);
    }

    // --- due destinations (ported from TestDueDestinations) --------------

    fn pair() -> BTreeMap<String, Vec<String>> {
        schedule(&[("facebook", &["20:00"]), ("linkedin", &["14:00"])])
    }

    fn markers(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
        pairs
            .iter()
            .map(|(name, slot)| ((*name).to_string(), slot.map(str::to_string)))
            .collect()
    }

    fn due_at(
        schedule: &BTreeMap<String, Vec<String>>,
        recorded: &BTreeMap<String, Option<String>>,
        now: chrono::NaiveDateTime,
        skip: &BTreeMap<String, Vec<u8>>,
    ) -> Vec<(String, String)> {
        due_now(schedule, recorded, skip, now)
    }

    #[test]
    fn a_union_wake_fires_only_the_arrived_destination() {
        let schedule = pair();
        let seed = seed_slots(&schedule, at(2026, 10, 13, 20, 46));
        let due = due_at(&schedule, &seed, at(2026, 10, 14, 14, 25), &BTreeMap::new());
        assert_eq!(
            due,
            vec![("linkedin".to_string(), "2026-10-14 14:00".to_string())]
        );
    }

    #[test]
    fn facebook_still_fires_at_its_own_slot() {
        let schedule = pair();
        let seed = seed_slots(&schedule, at(2026, 10, 13, 20, 46));
        let mut recorded = seed;
        recorded.insert("linkedin".into(), Some("2026-10-14 14:00".into()));
        let due = due_at(
            &schedule,
            &recorded,
            at(2026, 10, 14, 20, 1),
            &BTreeMap::new(),
        );
        assert_eq!(
            due,
            vec![("facebook".to_string(), "2026-10-14 20:00".to_string())]
        );
    }

    #[test]
    fn a_restart_midday_does_not_refire_a_slot_that_already_ran() {
        let schedule = pair();
        let seed = seed_slots(&schedule, at(2026, 10, 14, 19, 50));
        assert_eq!(seed["facebook"], None);
        assert_eq!(seed["linkedin"].as_deref(), Some("2026-10-14 14:00"));
        assert_eq!(
            due_at(&schedule, &seed, at(2026, 10, 14, 19, 55), &BTreeMap::new()).len(),
            0
        );
        assert_eq!(
            due_at(&schedule, &seed, at(2026, 10, 14, 20, 1), &BTreeMap::new()),
            vec![("facebook".to_string(), "2026-10-14 20:00".to_string())]
        );
    }

    #[test]
    fn without_seeding_both_slots_read_due() {
        // Why the loop must seed: at 20:01 an unseeded map reads LinkedIn's
        // already-past 14:00 slot as due and would re-post it.
        let due = due_at(
            &pair(),
            &markers(&[]),
            at(2026, 10, 14, 20, 1),
            &BTreeMap::new(),
        );
        assert_eq!(
            due,
            vec![
                ("facebook".to_string(), "2026-10-14 20:00".to_string()),
                ("linkedin".to_string(), "2026-10-14 14:00".to_string()),
            ]
        );
    }

    #[test]
    fn a_disabled_destination_is_skipped() {
        let schedule = schedule(&[("facebook", &["20:00"]), ("linkedin", &[])]);
        let due = due_at(
            &schedule,
            &markers(&[]),
            at(2026, 10, 14, 20, 1),
            &BTreeMap::new(),
        );
        assert_eq!(
            due,
            vec![("facebook".to_string(), "2026-10-14 20:00".to_string())]
        );
    }

    #[test]
    fn skip_days_hold_back_only_that_destination() {
        let schedule = schedule(&[("facebook", &["14:00"]), ("linkedin", &["14:00"])]);
        let now = at(2026, 10, 17, 14, 25); // Saturday
        assert_eq!(
            due_at(&schedule, &markers(&[]), now, &BTreeMap::new()),
            vec![
                ("facebook".to_string(), "2026-10-17 14:00".to_string()),
                ("linkedin".to_string(), "2026-10-17 14:00".to_string()),
            ]
        );
        let mut skip = BTreeMap::new();
        skip.insert("linkedin".to_string(), vec![5, 6]);
        assert_eq!(
            due_at(&schedule, &markers(&[]), now, &skip),
            vec![("facebook".to_string(), "2026-10-17 14:00".to_string())]
        );
    }

    #[test]
    fn skip_days_do_not_hold_back_a_weekday() {
        let schedule = schedule(&[("facebook", &["14:00"]), ("linkedin", &["14:00"])]);
        let mut skip = BTreeMap::new();
        skip.insert("linkedin".to_string(), vec![5, 6]);
        let due = due_at(&schedule, &markers(&[]), at(2026, 10, 14, 14, 25), &skip);
        assert_eq!(
            due,
            vec![
                ("facebook".to_string(), "2026-10-14 14:00".to_string()),
                ("linkedin".to_string(), "2026-10-14 14:00".to_string()),
            ]
        );
    }

    #[test]
    fn the_poster_wakes_on_the_union_of_every_destination() {
        let schedule = schedule(&[("facebook", &["20:00"]), ("linkedin", &["14:00"])]);
        let mut times = post_times(&schedule);
        times.sort();
        assert_eq!(times, vec!["14:00", "20:00"]);
    }

    #[test]
    fn the_drain_window_covers_the_longest_publish() {
        const {
            assert!(DRAIN_TIMEOUT_SECONDS > social_bot_store::media::UPLOAD_TIMEOUT_SECONDS);
        }
    }
}
