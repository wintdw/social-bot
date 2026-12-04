//! Scheduler slot arithmetic (pure, injectable `now`).
//!
//! A slot is `HH:MM` or a `HH:MM-HH:MM` window. A window fires once a day at a
//! minute chosen deterministically from the date and the slot text, so the
//! choice is stable across restarts and the "this slot already ran" guard can
//! recompute the same instant.

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::DomainError;
use crate::config::parse_hhmm;

/// The fixed clock time of a slot on a day, or the deterministic minute inside a window.
///
/// # Errors
/// Returns [`DomainError::InvalidConfig`] for a malformed slot.
pub fn slot_time(slot: &str, day: NaiveDate) -> Result<NaiveDateTime, DomainError> {
    if let Some((start, end)) = slot.split_once('-') {
        let start = parse_hhmm(start, "slot")?;
        let end = parse_hhmm(end, "slot")?;
        let span = end.saturating_sub(start);
        let offset = if span == 0 {
            0
        } else {
            seed(day, slot) % u64::from(span)
        } as u32;
        let minute = start + offset;
        return day
            .and_hms_opt(minute / 60, minute % 60, 0)
            .ok_or_else(|| DomainError::InvalidConfig(format!("invalid slot {slot:?}")));
    }
    let minute = parse_hhmm(slot, "slot")?;
    day.and_hms_opt(minute / 60, minute % 60, 0)
        .ok_or_else(|| DomainError::InvalidConfig(format!("invalid slot {slot:?}")))
}

fn seed(day: NaiveDate, slot: &str) -> u64 {
    // FNV-1a: deterministic, dependency-free and stable across releases.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let text = format!("{}|{slot}", day.format("%Y-%m-%d"));
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn next_occurrence(slot: &str, now: NaiveDateTime) -> Result<NaiveDateTime, DomainError> {
    let occurrence = slot_time(slot, now.date())?;
    if occurrence <= now {
        return slot_time(slot, now.date() + Duration::days(1));
    }
    Ok(occurrence)
}

/// Seconds until a slot's next occurrence.
///
/// # Errors
/// Returns [`DomainError::InvalidConfig`] for a malformed slot.
pub fn seconds_until(slot: &str, now: NaiveDateTime) -> Result<f64, DomainError> {
    Ok((next_occurrence(slot, now)? - now).num_seconds() as f64)
}

/// The earliest next occurrence among `times`.
///
/// # Errors
/// Returns [`DomainError::InvalidConfig`] when `times` is empty or a slot is malformed.
pub fn next_run_at(times: &[String], now: NaiveDateTime) -> Result<NaiveDateTime, DomainError> {
    times
        .iter()
        .map(|slot| next_occurrence(slot, now))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .min()
        .ok_or_else(|| DomainError::InvalidConfig("no schedule times".into()))
}

/// The first slot that can actually post, honoring `interval_days` and skipped weekdays.
///
/// # Errors
/// Returns [`DomainError::InvalidConfig`] for a malformed slot.
pub fn next_post_at(
    times: &[String],
    interval_remaining: i64,
    now: NaiveDateTime,
    skip: Option<&[u8]>,
) -> Result<Option<NaiveDateTime>, DomainError> {
    if times.is_empty() {
        return Ok(None);
    }
    let skipped = skip.unwrap_or(&[]);
    let earliest_on = |day: NaiveDate| -> Result<NaiveDateTime, DomainError> {
        times
            .iter()
            .map(|slot| slot_time(slot, day))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .min()
            .ok_or_else(|| DomainError::InvalidConfig("no schedule times".into()))
    };
    let start = if interval_remaining <= 0 {
        let wake = next_run_at(times, now)?;
        if skipped.contains(&weekday(wake.date())) {
            wake.date()
        } else {
            return Ok(Some(wake));
        }
    } else {
        now.date() + Duration::days(interval_remaining)
    };
    for offset in 0..15 {
        let day = start + Duration::days(offset);
        if skipped.contains(&weekday(day)) {
            continue;
        }
        return earliest_on(day).map(Some);
    }
    Ok(None)
}

fn weekday(day: NaiveDate) -> u8 {
    day.weekday().num_days_from_monday() as u8
}

/// The most recent scheduled occurrence at/before `now`, as `YYYY-MM-DD HH:MM`.
///
/// Falls back to yesterday, because this is the refresh/scan variant where the
/// wake *is* the slot.
///
/// # Errors
/// Returns [`DomainError::InvalidConfig`] for a malformed slot.
pub fn current_slot(times: &[String], now: NaiveDateTime) -> Result<Option<String>, DomainError> {
    let mut latest: Option<NaiveDateTime> = None;
    for slot in times {
        let mut occurrence = slot_time(slot, now.date())?;
        if occurrence > now {
            occurrence = slot_time(slot, now.date() - Duration::days(1))?;
        }
        latest = Some(latest.map_or(occurrence, |current| current.max(occurrence)));
    }
    Ok(latest.map(format_slot))
}

/// Today's most recent scheduled occurrence at/before `now`, else `None`.
///
/// Never falls back to a previous day: a slot is only due on its own day.
///
/// # Errors
/// Returns [`DomainError::InvalidConfig`] for a malformed slot.
pub fn due_slot(times: &[String], now: NaiveDateTime) -> Result<Option<String>, DomainError> {
    let mut latest: Option<NaiveDateTime> = None;
    for slot in times {
        let occurrence = slot_time(slot, now.date())?;
        if occurrence > now {
            continue;
        }
        latest = Some(latest.map_or(occurrence, |current| current.max(occurrence)));
    }
    Ok(latest.map(format_slot))
}

fn format_slot(value: NaiveDateTime) -> String {
    let mut out = String::with_capacity(16);
    let _ = write!(out, "{}", value.format("%Y-%m-%d %H:%M"));
    out
}

/// The destinations whose slot is due now and has not run, as `(name, slot)`.
///
/// # Errors
/// Returns [`DomainError::InvalidConfig`] for a malformed slot.
pub fn due_destinations(
    post_schedule: &BTreeMap<String, Vec<String>>,
    post_slot: &BTreeMap<String, String>,
    now: NaiveDateTime,
    skip_days: Option<&BTreeMap<String, Vec<u8>>>,
) -> Result<Vec<(String, String)>, DomainError> {
    let mut due = Vec::new();
    for (name, slots) in post_schedule {
        if slots.is_empty() {
            continue;
        }
        if let Some(days) = skip_days {
            if days
                .get(name)
                .is_some_and(|days| days.contains(&weekday(now.date())))
            {
                continue;
            }
        }
        let Some(slot) = due_slot(slots, now)? else {
            continue;
        };
        if post_slot.get(name) == Some(&slot) {
            continue;
        }
        due.push((name.clone(), slot));
    }
    due.sort();
    Ok(due)
}

/// Parse a clock string into a `NaiveTime` (used by the UI helpers).
///
/// # Errors
/// Returns [`DomainError::InvalidConfig`] for a malformed time.
pub fn parse_time(value: &str) -> Result<NaiveTime, DomainError> {
    let minutes = parse_hhmm(value, "time")?;
    NaiveTime::from_hms_opt(minutes / 60, minutes % 60, 0)
        .ok_or_else(|| DomainError::InvalidConfig(format!("invalid time {value:?}")))
}

/// Format a datetime the way `/api/status` does.
#[must_use]
pub fn iso_minute(value: NaiveDateTime) -> String {
    let mut out = String::with_capacity(16);
    let _ = write!(out, "{}", value.format("%Y-%m-%d %H:%M:%S"));
    out
}

/// The hour and minute of a datetime.
#[must_use]
pub fn hour_minute(value: NaiveDateTime) -> (u32, u32) {
    (value.hour(), value.minute())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::assert_is_empty)]

    use super::*;

    fn at(hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 4)
            .expect("date")
            .and_hms_opt(hour, minute, 0)
            .expect("time")
    }

    #[test]
    fn a_fixed_slot_keeps_its_time() {
        assert_eq!(
            slot_time("14:00", at(0, 0).date()).expect("slot"),
            at(14, 0)
        );
    }

    #[test]
    fn a_window_is_stable_for_a_day() {
        let first = slot_time("20:00-20:30", at(0, 0).date()).expect("slot");
        let second = slot_time("20:00-20:30", at(0, 0).date()).expect("slot");
        assert_eq!(first, second);
        assert!((20 * 60..20 * 60 + 30).contains(&(first.hour() * 60 + first.minute())));
    }

    #[test]
    fn due_slot_never_falls_back_to_yesterday() {
        assert_eq!(due_slot(&["20:00".into()], at(10, 0)).unwrap(), None);
        assert_eq!(
            due_slot(&["20:00".into()], at(20, 30)).unwrap().as_deref(),
            Some("2026-12-04 20:00")
        );
    }

    #[test]
    fn current_slot_does_fall_back_to_yesterday() {
        assert_eq!(
            current_slot(&["20:00".into()], at(10, 0))
                .unwrap()
                .as_deref(),
            Some("2026-12-03 20:00")
        );
    }

    #[test]
    fn due_destinations_skip_a_slot_already_marked() {
        let mut schedule = BTreeMap::new();
        schedule.insert("facebook".to_string(), vec!["14:00".to_string()]);
        schedule.insert("linkedin".to_string(), vec!["14:00".to_string()]);
        let mut markers = BTreeMap::new();
        markers.insert("facebook".to_string(), "2026-12-04 14:00".to_string());
        let due = due_destinations(&schedule, &markers, at(14, 5), None).expect("due");
        assert_eq!(
            due,
            vec![("linkedin".to_string(), "2026-12-04 14:00".to_string())]
        );
    }

    #[test]
    fn due_destinations_obey_skip_days() {
        let mut schedule = BTreeMap::new();
        schedule.insert("linkedin".to_string(), vec!["14:00".to_string()]);
        let mut skip = BTreeMap::new();
        skip.insert("linkedin".to_string(), vec![5]);
        // 2026-12-05 is a Saturday.
        let saturday = NaiveDate::from_ymd_opt(2026, 12, 5)
            .expect("date")
            .and_hms_opt(14, 5, 0)
            .expect("time");
        let due =
            due_destinations(&schedule, &BTreeMap::new(), saturday, Some(&skip)).expect("due");
        assert!(due.is_empty());
    }

    #[test]
    fn next_post_at_walks_past_skipped_days() {
        let next = next_post_at(
            &["14:00".into()],
            0,
            NaiveDate::from_ymd_opt(2026, 12, 5)
                .expect("date")
                .and_hms_opt(10, 0, 0)
                .expect("time"),
            Some(&[5, 6]),
        )
        .expect("next")
        .expect("some");
        assert_eq!(
            next.date(),
            NaiveDate::from_ymd_opt(2026, 12, 7).expect("date")
        );
    }
}
