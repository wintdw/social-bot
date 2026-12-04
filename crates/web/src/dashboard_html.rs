//! The dashboard, post queue, published log and status pages.
//!
//! Pure rendering: the pages compose fragments and hand them to
//! [`crate::ui::layout`]. Dynamic text is escaped here; the stylesheet, the
//! navigation and the notices belong to [`crate::ui`].

use std::collections::BTreeSet;

use chrono::{DateTime, Local};
use serde_json::Value;
use social_bot_domain::caption::{display_title, leading_masthead};
use social_bot_domain::config::Config;
use social_bot_domain::drafts::{Draft, parse_when};

use crate::ui;

/// The em dash the pages show when a value is not set.
const EM_DASH: &str = "—";

/// The post queue panel's id, and the target every queue control returns to.
const QUEUE_ANCHOR: &str = "post-queue";
/// Every move returns to the queue panel, so the controls share one `next` target.
const QUEUE_NEXT_URL: &str = "/queue#post-queue";

/// Short weekday labels for a skip-day entry (0 = Monday).
const DAY_LABELS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/// Short brand marks for the queue's per-platform Post buttons.
const DESTINATION_ICONS: [(&str, &str); 2] = [("facebook", "f"), ("linkedin", "in")];

/// Escape text the way Python's `html.escape` does, quotes included.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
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

/// A key of a JSON object; a missing key, or a non-object, is absent.
fn field<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    value
        .and_then(Value::as_object)
        .and_then(|map| map.get(key))
}

/// Python truthiness of a JSON value.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// Python `str(True)` / `str(False)`.
const fn py_bool(flag: bool) -> &'static str {
    if flag { "True" } else { "False" }
}

/// Python `str(value)` for a JSON scalar; a missing value takes `default`.
fn scalar(value: Option<&Value>, default: &str) -> String {
    match value {
        None => default.to_string(),
        Some(Value::Null) => "None".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => py_bool(*flag).to_string(),
        Some(other) => other.to_string(),
    }
}

/// Python `value or fallback` for a JSON value.
fn or_else_text(value: Option<&Value>, fallback: &str) -> String {
    if truthy(value) {
        scalar(value, fallback)
    } else {
        fallback.to_string()
    }
}

/// A JSON number or numeric string as an int.
fn int_value(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|number| number as i64)),
        Some(Value::String(text)) => text.trim().parse().ok(),
        Some(Value::Bool(flag)) => Some(i64::from(*flag)),
        _ => None,
    }
}

/// Python `int(value or 0)`.
fn int_or_zero(value: Option<&Value>) -> i64 {
    int_value(value).unwrap_or(0)
}

/// A JSON array, or an empty slice.
fn array(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// A JSON object's entries, in insertion order.
fn pairs(value: Option<&Value>) -> impl Iterator<Item = (&String, &Value)> + '_ {
    value
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|map| map.iter())
}

/// `separator.join(items)` over a JSON array of scalars.
fn join_array(value: Option<&Value>, separator: &str) -> String {
    array(value)
        .iter()
        .map(|item| scalar(Some(item), ""))
        .collect::<Vec<_>>()
        .join(separator)
}

/// `text`, or an em dash when it is empty.
fn dash_if_empty(text: &str) -> &str {
    if text.is_empty() { EM_DASH } else { text }
}

/// The human-facing label for a destination name.
///
/// Mirrors `social_bot_destinations::registry::label_for`; the web crate renders
/// fragments and does not depend on the destination adapters.
fn destination_label(name: &str) -> String {
    match name {
        "facebook" => "Facebook".to_string(),
        "linkedin" => "LinkedIn".to_string(),
        other => other.to_string(),
    }
}

/// The brand mark on a destination's Post button.
fn destination_icon(name: &str, label: &str) -> String {
    match DESTINATION_ICONS.iter().find(|(key, _)| *key == name) {
        Some((_, icon)) => (*icon).to_string(),
        None => label.chars().take(2).collect(),
    }
}

/// The local page stamp (`YYYY-MM-DD HH:MM TZ`).
fn stamp_of(when: DateTime<Local>) -> String {
    crate::stamp(when)
}

/// A titled panel: uppercase label head, optional right-hand pill, body.
fn panel(label: &str, body: &str, extra: &str, anchor: &str) -> String {
    let ident = if anchor.is_empty() {
        String::new()
    } else {
        format!(" id=\"{}\"", escape(anchor))
    };
    format!(
        "<section class=\"panel\"{ident}><div class=\"panel-head\"><span class=\"label\">{}</span>{extra}</div>{body}</section>",
        escape(label)
    )
}

/// A definition list of label/value rows (values are pre-escaped HTML).
fn kv_rows(rows: &[(&str, String)]) -> String {
    let rows: String = rows
        .iter()
        .map(|(key, value)| {
            format!(
                "<div class=\"kv-row\"><dt>{}</dt><dd>{value}</dd></div>",
                escape(key)
            )
        })
        .collect::<Vec<_>>()
        .concat();
    format!("<dl class=\"kv\">{rows}</dl>")
}

/// A stat card.
fn card(number: &str, label: &str, sub: &str) -> String {
    let extra = if sub.is_empty() {
        String::new()
    } else {
        format!("<div class=\"sub\">{}</div>", escape(sub))
    };
    format!(
        "<div class=\"card\"><div class=\"num\">{}</div><div class=\"label\">{}</div>{extra}</div>",
        escape(number),
        escape(label)
    )
}

/// A table: escaped headers, pre-escaped cells.
fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let head: String = headers
        .iter()
        .map(|header| format!("<th>{}</th>", escape(header)))
        .collect::<Vec<_>>()
        .concat();
    let body: String = rows
        .iter()
        .map(|row| {
            let cells: String = row
                .iter()
                .map(|cell| format!("<td>{cell}</td>"))
                .collect::<Vec<_>>()
                .concat();
            format!("<tr>{cells}</tr>")
        })
        .collect::<Vec<_>>()
        .concat();
    format!("<table><thead><tr>{head}</tr></thead><tbody>{body}</tbody></table>")
}

/// `(dot class, human-readable state)` for a scheduler's last run.
fn scheduler_state(runtime: &Value) -> (&'static str, String) {
    if truthy(field(Some(runtime), "busy")) {
        return ("dot-warn", "running now".to_string());
    }
    if truthy(field(Some(runtime), "paused")) {
        return ("dot-warn", "paused".to_string());
    }
    match field(Some(runtime), "ok") {
        Some(Value::Bool(true)) => ("dot-ok", "last run ok".to_string()),
        Some(Value::Bool(false)) => (
            "dot-danger",
            format!(
                "last run failed — {}",
                or_else_text(field(Some(runtime), "error"), "unknown error")
            ),
        ),
        _ => ("dot-warn", "not run yet".to_string()),
    }
}

/// One scheduler row: state dot, last run and schedule, and the next run.
fn run_line(name: &str, runtime: &Value, next_item: &str) -> String {
    let (dot, state) = scheduler_state(runtime);
    let last = or_else_text(field(Some(runtime), "last_finished"), EM_DASH);
    let schedule = join_array(field(Some(runtime), "schedule"), ", ");
    let schedule = if schedule.is_empty() {
        EM_DASH.to_string()
    } else {
        schedule
    };
    let detail = if next_item.is_empty() {
        String::new()
    } else {
        format!(" · next up {}", escape(next_item))
    };
    let when = if truthy(field(Some(runtime), "paused")) {
        "paused".to_string()
    } else {
        let next = or_else_text(field(Some(runtime), "next"), EM_DASH);
        format!("next {}", escape(&next))
    };
    format!(
        "<div class=\"sched-row\"><span class=\"{dot}\" aria-hidden=\"true\"></span><span class=\"sched-name\">{}<span class=\"small\">{} · last {} · at {}{detail}</span></span><span class=\"sched-when\">{when}</span></div>",
        escape(name),
        escape(&state),
        escape(&last),
        escape(&schedule)
    )
}

/// A short "which draft goes next" label from the publish stats, or `""`.
fn next_draft_label(publish: Option<&Value>) -> String {
    let Some(upcoming) = field(publish, "next_draft").filter(|value| truthy(Some(value))) else {
        return String::new();
    };
    let title = or_else_text(field(Some(upcoming), "title"), "")
        .trim()
        .to_string();
    let ident = or_else_text(field(Some(upcoming), "id"), "")
        .trim()
        .to_string();
    if !title.is_empty() && !ident.is_empty() {
        format!("{title} ({ident})")
    } else if !title.is_empty() {
        title
    } else {
        ident
    }
}

/// One skip-day entry as its short weekday label.
fn day_label(day: &Value) -> String {
    int_value(Some(day))
        .and_then(|index| usize::try_from(index).ok())
        .and_then(|index| DAY_LABELS.get(index))
        .map_or_else(|| scalar(Some(day), ""), |label| (*label).to_string())
}

/// The posting slots per destination (`facebook 20:00-20:30 · linkedin 14:00`).
fn post_at_label(publish: Option<&Value>) -> String {
    let schedule = field(publish, "destination_post_at");
    let skips = field(publish, "destination_skip_days");
    let entries: Vec<(&String, &Value)> = pairs(schedule).collect();
    if !entries.is_empty() {
        let parts: Vec<String> = entries
            .into_iter()
            .filter(|(_, slots)| truthy(Some(*slots)))
            .map(|(name, slots)| {
                let mut text = format!("{name} {}", join_array(Some(slots), ", "));
                let labels: Vec<String> = array(field(skips, name)).iter().map(day_label).collect();
                if !labels.is_empty() {
                    text = format!("{text} (skips {})", labels.join(", "));
                }
                text
            })
            .collect();
        return parts.join(" · ");
    }
    join_array(field(publish, "post_at"), ", ")
}

/// The "Next post" row's subtitle: when it may fire, and which draft.
fn next_post_note(publish: Option<&Value>) -> String {
    let mut parts: Vec<String> = Vec::new();
    let remaining = int_or_zero(field(publish, "interval_remaining"));
    if remaining > 0 {
        parts.push(format!("in {remaining} day(s)"));
    }
    let label = next_draft_label(publish);
    if !label.is_empty() {
        parts.push(label);
    } else if int_or_zero(field(publish, "approved")) == 0 {
        parts.push("nothing approved yet".to_string());
    }
    parts.join(" · ")
}

/// The scheduler row's "next up …" detail, noting an interval hold.
fn posting_detail(publish: Option<&Value>) -> String {
    let label = next_draft_label(publish);
    let remaining = int_or_zero(field(publish, "interval_remaining"));
    if remaining <= 0 {
        return label;
    }
    let hold = format!("waits {remaining} day(s)");
    if label.is_empty() {
        hold
    } else {
        format!("{label} — {hold}")
    }
}

/// `expired 3 day(s) ago` / `expires today` / `in 59 day(s)`.
fn days_phrase(days: Option<i64>) -> String {
    match days {
        None => String::new(),
        Some(days) if days < 0 => format!("expired {} day(s) ago", -days),
        Some(0) => "expires today".to_string(),
        Some(days) => format!("in {days} day(s)"),
    }
}

/// The token's validity and expiry, from `/debug_token`.
fn token_section(token: Option<&Value>) -> String {
    let valid = field(token, "valid").filter(|value| !value.is_null());
    let checked = field(token, "checked_at").filter(|value| !value.is_null());
    let error = field(token, "error");
    if valid.is_none() && checked.is_none() && !truthy(error) {
        return panel(
            "Token",
            "<div class=\"panel-body\"><p class=\"muted\">Not checked yet.</p></div>",
            "",
            "",
        );
    }

    let state = match valid.and_then(Value::as_bool) {
        Some(true) => ui::badge("valid"),
        Some(false) => ui::badge("invalid"),
        None => ui::badge("unknown"),
    };

    let expires = field(token, "expires_at").filter(|value| truthy(Some(value)));
    let expiry = if let Some(expires) = expires {
        let raw = or_else_text(Some(expires), "");
        let stamp = parse_when(&raw).map_or_else(
            || escape(&raw),
            |when| escape(&stamp_of(when.with_timezone(&Local))),
        );
        let phrase = days_phrase(int_value(field(token, "expires_in_days")));
        if phrase.is_empty() {
            stamp
        } else {
            format!("{stamp} ({phrase})")
        }
    } else if truthy(field(token, "never_expires")) {
        "never".to_string()
    } else {
        EM_DASH.to_string()
    };

    let mut rows = vec![
        ("Status", state),
        ("Expires", expiry),
        ("Checked", escape(&or_else_text(checked, EM_DASH))),
        ("Type", escape(&or_else_text(field(token, "type"), EM_DASH))),
        (
            "Permissions",
            escape(&format!("{} granted", array(field(token, "scopes")).len())),
        ),
    ];
    if truthy(error) {
        rows.push(("Error", escape(&scalar(error, ""))));
    }
    panel(
        "Token",
        &format!("<div class=\"panel-body\">{}</div>", kv_rows(&rows)),
        "",
        "",
    )
}

/// A cap row's number: an em dash when it is unset or empty.
fn cap_number(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => EM_DASH.to_string(),
        Some(Value::String(text)) if text.is_empty() => EM_DASH.to_string(),
        Some(other) => scalar(Some(other), EM_DASH),
    }
}

/// The linkin-bot gateway's status, from its `GET /status`.
#[allow(clippy::too_many_lines)]
fn linkedin_section(linkedin: Option<&Value>) -> String {
    let Some(linkedin) = linkedin else {
        return String::new();
    };
    let base_url = or_else_text(field(Some(linkedin), "base_url"), "");
    let checked = or_else_text(field(Some(linkedin), "checked_at"), "");
    let configured = field(Some(linkedin), "configured").is_none_or(|value| truthy(Some(value)));

    if !configured {
        let mut rows = vec![
            ("Status", ui::badge("unknown")),
            ("Gateway", escape(dash_if_empty(&base_url))),
            ("Checked", escape(dash_if_empty(&checked))),
        ];
        let error = or_else_text(field(Some(linkedin), "error"), "");
        if !error.is_empty() {
            rows.push(("Error", escape(&error)));
        }
        return panel(
            "LinkedIn",
            &format!("<div class=\"panel-body\">{}</div>", kv_rows(&rows)),
            "",
            "",
        );
    }

    if !truthy(field(Some(linkedin), "ok")) {
        let rows = vec![
            ("Status", ui::badge("invalid")),
            ("Gateway", escape(dash_if_empty(&base_url))),
            ("Checked", escape(dash_if_empty(&checked))),
            (
                "Error",
                escape(&or_else_text(
                    field(Some(linkedin), "error"),
                    "unknown error",
                )),
            ),
        ];
        return panel(
            "LinkedIn",
            &format!("<div class=\"panel-body\">{}</div>", kv_rows(&rows)),
            "",
            "",
        );
    }

    let state = match field(Some(linkedin), "connected").and_then(Value::as_bool) {
        Some(true) => ui::badge("valid"),
        Some(false) => ui::badge("invalid"),
        None => ui::badge("unknown"),
    };
    let summary = {
        let session = or_else_text(field(Some(linkedin), "session_summary"), "");
        if session.is_empty() {
            or_else_text(field(Some(linkedin), "oauth_summary"), EM_DASH)
        } else {
            session
        }
    };
    let kill = if truthy(field(Some(linkedin), "kill_switch")) {
        "on"
    } else {
        "off"
    };

    let mut rows = vec![("Status", state), ("Session", escape(&summary))];
    let check = or_else_text(field(Some(linkedin), "session_check"), "");
    if !check.is_empty() {
        rows.push(("Session check", escape(&check)));
    }
    let page_url = or_else_text(field(Some(linkedin), "page_url"), "");
    if !page_url.is_empty() {
        rows.push((
            "Page posts",
            format!(
                "<a href=\"{}\">{}</a>",
                escape(&page_url),
                escape(&page_url)
            ),
        ));
    }
    rows.push(("Kill switch", escape(kill)));
    rows.push(("Checked", escape(dash_if_empty(&checked))));
    let mut blocks = vec![format!("<div>{}</div>", kv_rows(&rows))];

    let caps: Vec<&Value> = array(field(Some(linkedin), "caps"))
        .iter()
        .filter(|cap| cap.is_object())
        .collect();
    if !caps.is_empty() {
        let rows: Vec<Vec<String>> = caps
            .iter()
            .copied()
            .map(|cap| {
                vec![
                    escape(&scalar(field(Some(cap), "kind"), "")),
                    escape(&cap_number(field(Some(cap), "sent_today"))),
                    escape(&cap_number(field(Some(cap), "day_remaining"))),
                    escape(&cap_number(field(Some(cap), "week_remaining"))),
                ]
            })
            .collect();
        blocks.push(table(
            &["Flow", "Sent today", "Day left", "Week left"],
            &rows,
        ));
    }

    let schedule = field(Some(linkedin), "schedule");
    let next_run = field(Some(linkedin), "next_run");
    let flows: BTreeSet<String> = pairs(schedule)
        .map(|(flow, _)| flow.clone())
        .chain(pairs(next_run).map(|(flow, _)| flow.clone()))
        .collect();
    if !flows.is_empty() {
        let rows: Vec<Vec<String>> = flows
            .iter()
            .map(|flow| {
                let schedule = join_array(field(schedule, flow), ", ");
                let next = or_else_text(field(next_run, flow), EM_DASH);
                vec![
                    escape(flow),
                    escape(dash_if_empty(&schedule)),
                    escape(&next),
                ]
            })
            .collect();
        blocks.push(table(&["Flow", "Schedule", "Next run"], &rows));
    }

    panel(
        "LinkedIn",
        &format!("<div class=\"panel-body\">{}</div>", blocks.concat()),
        "",
        "",
    )
}

/// The four pipeline stages, left to right, with live counts.
///
/// The queue stage is tinted because it is the one that needs a human: nothing
/// publishes until someone reviews it.
fn pipeline(stats: &Value, scan: &Value, post: Option<&Value>) -> String {
    let drafts = field(Some(stats), "drafts");
    let published = field(Some(stats), "published");
    let publish = field(Some(stats), "publish").filter(|value| truthy(Some(value)));
    let open = int_or_zero(field(drafts, "open"));
    let approved = int_or_zero(field(publish, "approved"));

    let approved_sub = match post {
        Some(post) if truthy(field(Some(post), "paused")) => "posting paused".to_string(),
        Some(post) => format!(
            "next post {}",
            or_else_text(field(Some(post), "next_post"), EM_DASH)
        ),
        None => "ready to post".to_string(),
    };

    let stage = |name: &str, number: &str, sub: &str, dot: &str, focus: bool| {
        let class = if focus { "stage is-focus" } else { "stage" };
        format!(
            "<div class=\"{class}\"><div class=\"stage-name\"><span class=\"{dot}\" aria-hidden=\"true\"></span>{}</div><div class=\"stage-num\">{}</div><div class=\"stage-sub\">{}</div></div>",
            escape(name),
            escape(number),
            escape(sub)
        )
    };

    let stages = [
        stage(
            "Sources",
            &array(field(Some(stats), "sources")).len().to_string(),
            &format!(
                "next scan {}",
                or_else_text(field(Some(scan), "next"), EM_DASH)
            ),
            "dot-ok",
            false,
        ),
        stage(
            "Queue",
            &open.to_string(),
            &format!(
                "waiting for review · {} total",
                scalar(field(drafts, "total"), "0")
            ),
            if open == 0 { "dot-ok" } else { "dot-warn" },
            open != 0,
        ),
        stage(
            "Approved",
            &approved.to_string(),
            &approved_sub,
            if approved == 0 { "dot-warn" } else { "dot-ok" },
            false,
        ),
        stage(
            "Published",
            &scalar(field(published, "total"), "0"),
            "all time",
            "dot-ok",
            false,
        ),
    ];
    format!(
        "<div class=\"pipeline\" role=\"group\" aria-label=\"Pipeline stages\">{}</div>",
        stages.concat()
    )
}

/// One attention row per active pipeline issue (the health check's own list).
fn health_rows(health: Option<&Value>) -> Vec<String> {
    array(field(health, "issues"))
        .iter()
        .filter(|issue| issue.is_object())
        .map(|issue| {
            let title = {
                let title = or_else_text(field(Some(issue), "title"), "");
                if title.is_empty() {
                    or_else_text(field(Some(issue), "kind"), "Pipeline issue")
                } else {
                    title
                }
            };
            let message = or_else_text(field(Some(issue), "message"), "");
            let severity = or_else_text(field(Some(issue), "severity"), "warning");
            let detail = if message.is_empty() {
                severity
            } else {
                format!("{message} · {severity}")
            };
            format!(
                "<div class=\"attn-row\"><span class=\"attn-ico warn\" aria-hidden=\"true\">!</span><span class=\"attn-text\"><strong>{}</strong><span class=\"small\">{}</span></span><a class=\"btn btn-quiet btn-sm\" href=\"/status\">Inspect</a></div>",
                escape(&title),
                escape(&detail)
            )
        })
        .collect()
}

/// The status page's Health panel: every active issue, or an explicit all clear.
fn health_panel(health: Option<&Value>) -> String {
    let Some(health) = health else {
        return String::new();
    };
    let rows = health_rows(Some(health));
    if rows.is_empty() {
        return panel(
            "Health",
            "<div class=\"panel-body\"><p class=\"muted\">No active issues.</p></div>",
            "<span class=\"pill\"><span class=\"dot dot-ok\"></span>all clear</span>",
            "",
        );
    }
    panel(
        "Health",
        &format!("<div class=\"attn\">{}</div>", rows.concat()),
        &format!(
            "<span class=\"pill\"><span class=\"dot dot-warn\"></span>{} issue(s)</span>",
            rows.len()
        ),
        "",
    )
}

/// What needs a person right now; says so explicitly when nothing does.
fn attention(stats: &Value, token: Option<&Value>, health: Option<&Value>) -> String {
    let drafts = field(Some(stats), "drafts");
    let open = int_or_zero(field(drafts, "open"));
    let mut rows: Vec<String> = Vec::new();

    if open != 0 {
        rows.push(format!(
            "<div class=\"attn-row\"><span class=\"attn-ico act\" aria-hidden=\"true\">{open}</span><span class=\"attn-text\"><strong>{open} draft(s) waiting for review</strong><span class=\"small\">{} in the queue · nothing posts until a human approves it</span></span><a class=\"btn btn-primary btn-sm\" href=\"/review\">Open queue</a></div>",
            scalar(field(drafts, "total"), "0")
        ));
    }
    if let Some(health) = health {
        rows.extend(health_rows(Some(health)));
    } else if field(token, "valid").and_then(Value::as_bool) == Some(false) {
        rows.push(format!(
            "<div class=\"attn-row\"><span class=\"attn-ico warn\" aria-hidden=\"true\">!</span><span class=\"attn-text\"><strong>Token invalid</strong><span class=\"small\">{}</span></span><a class=\"btn btn-quiet btn-sm\" href=\"/status\">Inspect</a></div>",
            escape(&or_else_text(field(token, "error"), "see Status"))
        ));
    }

    if rows.is_empty() {
        return panel(
            "Needs attention",
            "<div class=\"panel-body\"><p class=\"muted\">Nothing needs you right now.</p></div>",
            "<span class=\"pill\"><span class=\"dot dot-ok\"></span>all clear</span>",
            "",
        );
    }
    panel(
        "Needs attention",
        &format!("<div class=\"attn\">{}</div>", rows.concat()),
        &format!("<span class=\"pill\">{} item(s)</span>", rows.len()),
        "",
    )
}

/// Drag a row to reorder the queue; the server renumbers and the page reloads.
///
/// The drop surface is the whole document, not the rows: a drop is committed
/// wherever it lands, so a visible move can never silently revert on reload. The
/// row buttons do the same job with no JavaScript at all.
const QUEUE_SCRIPT: &str = r"<script>
(function () {
  var list = document.getElementById('post-queue-list');
  if (!list || !window.fetch) return;
  function rows() {
    return Array.prototype.slice.call(list.querySelectorAll('.qrow-manage'));
  }
  var managed = rows();
  if (managed.length < 2) return;
  var dragged = null;
  function save() {
    var ids = rows().map(function (row) { return row.getAttribute('data-draft-id'); });
    fetch('/queue/order', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ ids: ids })
    }).then(function (response) { return response.json(); }).then(function (data) {
      if (data && data.ok) window.location.reload();
    }).catch(function () {});
  }
  // Put the dragged row where the pointer is: into the half of the row it is over,
  // or at the end of the list when the pointer is past the last row.
  function place(event) {
    var under = document.elementFromPoint(event.clientX, event.clientY);
    var row = under && under.closest ? under.closest('.qrow-manage') : null;
    if (row) {
      if (row === dragged) return;
      var box = row.getBoundingClientRect();
      if (event.clientY < box.top + box.height / 2) list.insertBefore(dragged, row);
      else list.insertBefore(dragged, row.nextSibling);
      return;
    }
    var edge = list.getBoundingClientRect();
    if (event.clientY < edge.top) list.insertBefore(dragged, list.firstChild);
    else if (event.clientY > edge.bottom) list.appendChild(dragged);
  }
  managed.forEach(function (row) {
    row.setAttribute('draggable', 'true');
    row.addEventListener('dragstart', function (event) {
      dragged = row;
      row.classList.add('qrow-dragging');
      if (event.dataTransfer) {
        event.dataTransfer.effectAllowed = 'move';
        event.dataTransfer.setData('text/plain', row.getAttribute('data-draft-id') || '');
      }
    });
    row.addEventListener('dragend', function () {
      row.classList.remove('qrow-dragging');
      dragged = null;
    });
  });
  document.addEventListener('dragover', function (event) {
    if (!dragged) return;
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = 'move';
    place(event);
  });
  document.addEventListener('drop', function (event) {
    if (!dragged) return;
    event.preventDefault();
    save();
  });
})();
</script>";

/// One row's order controls: Top / Up / Down, as a plain form.
fn queue_move_form(draft: &Draft, position: usize, total: usize) -> String {
    let action = escape(&format!("/queue/{}/move", draft.id));
    let buttons: String = [
        ("top", "Top", "Move to the top of the queue", position <= 1),
        ("up", "Up", "Move up one place in the queue", position <= 1),
        ("down", "Down", "Move down one place in the queue", position >= total),
    ]
    .iter()
    .map(|(direction, text, label, blocked)| {
        let disabled = if *blocked { " disabled" } else { "" };
        format!(
            "<button type=\"submit\" name=\"direction\" value=\"{direction}\" class=\"btn btn-sm\" aria-label=\"{label}\"{disabled}>{text}</button>"
        )
    })
    .collect::<Vec<_>>()
    .concat();
    format!(
        "<form method=\"post\" action=\"{action}\"><input type=\"hidden\" name=\"next\" value=\"{QUEUE_NEXT_URL}\">{buttons}</form>"
    )
}

/// One manual-post icon button per destination still pending on this draft.
fn queue_publish_forms(draft: &Draft, private: bool) -> String {
    let posted = draft.posted_destinations();
    let destinations: Vec<&str> = if draft.destinations.is_empty() {
        vec!["facebook"]
    } else {
        draft.destinations.iter().map(String::as_str).collect()
    };
    destinations
        .iter()
        .filter(|name| !posted.iter().any(|done| done.as_str() == **name))
        .map(|name| {
            let label = destination_label(name);
            let icon = destination_icon(name, &label);
            let confirm = if private && *name == "facebook" {
                format!("Post this privately to {label} (admins only)?")
            } else {
                format!("Post this publicly to {label}?")
            };
            // Keep the inline JS string single-quote safe.
            let confirm = confirm.replace('\'', "’");
            let action = escape(&format!("/queue/{}/publish", draft.id));
            let escaped_label = escape(&label);
            format!(
                "<form method=\"post\" action=\"{action}\" onsubmit=\"return confirm('{}');\"><input type=\"hidden\" name=\"next\" value=\"{QUEUE_NEXT_URL}\"><input type=\"hidden\" name=\"destination\" value=\"{}\"><button type=\"submit\" class=\"btn btn-sm\" title=\"Post to {escaped_label}\" aria-label=\"Post now to {escaped_label}\"><span aria-hidden=\"true\">{}</span></button></form>",
                escape(&confirm),
                escape(name),
                escape(&icon)
            )
        })
        .collect::<Vec<_>>()
        .concat()
}

/// One queued draft: what posts, where it posts, and where it sits in the order.
fn queue_row(draft: &Draft, position: usize, total: usize, private: bool) -> String {
    let url = escape(&format!("/review/{}", draft.id));
    let fallback = if draft.title.is_empty() {
        draft.id.as_str()
    } else {
        draft.title.as_str()
    };
    let title = escape(&display_title(&draft.caption, fallback));
    let thumb = if draft.image.is_empty() {
        "<span class=\"qthumb empty\" aria-hidden=\"true\"></span>".to_string()
    } else {
        format!(
            "<span class=\"qthumb\"><img src=\"{}\" alt=\"\" loading=\"lazy\"></span>",
            escape(&draft.image)
        )
    };

    let posted = draft.posted_destinations();
    let mut meta: Vec<String> = Vec::new();
    if position == 1 {
        // The row that goes out next — the same draft the poster takes first.
        meta.push("<span class=\"pill is-next\">Next to post</span>".to_string());
    }
    if !draft.source.is_empty() {
        meta.push(format!(
            "<span class=\"badge badge-source\">{}</span>",
            escape(&draft.source)
        ));
    }
    let destinations: Vec<&str> = if draft.destinations.is_empty() {
        vec!["facebook"]
    } else {
        draft.destinations.iter().map(String::as_str).collect()
    };
    for name in destinations {
        let done = posted.iter().any(|candidate| candidate.as_str() == name);
        let (state, dot) = if done {
            ("posted", "dot-ok")
        } else {
            ("pending", "dot-warn")
        };
        meta.push(format!(
            "<span class=\"pill\"><span class=\"dot {dot}\" aria-hidden=\"true\"></span>{} · {state}</span>",
            escape(&destination_label(name))
        ));
    }
    let masthead = leading_masthead(&draft.caption);
    if !masthead.is_empty() {
        meta.push(format!("<span class=\"pill\">{}</span>", escape(&masthead)));
    }
    let stamp = if !draft.published.is_empty() {
        draft.published.as_str()
    } else if !draft.created_at.is_empty() {
        draft.created_at.as_str()
    } else {
        draft.updated_at.as_str()
    };
    let shown = ui::fmt_when(stamp);
    if !shown.is_empty() {
        let label = if draft.published.is_empty() {
            "queued"
        } else {
            "published"
        };
        let shown = escape(&shown);
        meta.push(match parse_when(stamp) {
            // `<time datetime>` must be ISO 8601, not the raw source format.
            Some(machine) => format!(
                "<time datetime=\"{}\">{label} {shown}</time>",
                escape(&machine.to_rfc3339())
            ),
            None => format!("<span>{label} {shown}</span>"),
        });
    }

    let mut body = vec![
        format!("<span class=\"qtitle\">{title}</span>"),
        format!("<span class=\"qmeta\">{}</span>", meta.concat()),
    ];
    if !draft.excerpt.is_empty() {
        body.push(format!(
            "<span class=\"qpreview\">{}</span>",
            escape(&draft.excerpt)
        ));
    }

    let move_form = queue_move_form(draft, position, total);
    let publish_forms = queue_publish_forms(draft, private);
    format!(
        "<div class=\"qrow qrow-manage\" data-draft-id=\"{}\"><a class=\"qrow-main\" href=\"{url}\" draggable=\"false\">{thumb}<span class=\"qbody\">{}</span><span class=\"qgo\" aria-hidden=\"true\">›</span></a><div class=\"qmove\"><span class=\"qgrip\" role=\"img\" aria-label=\"Drag to reorder\" title=\"Drag to reorder\">⠿</span><span class=\"pill\">#{position} / {total}</span>{move_form}{publish_forms}</div></div>",
        escape(&draft.id),
        body.concat()
    )
}

/// The queue page's one-liner: how much is queued, and when it goes out.
fn queue_summary(total: usize, post: Option<&Value>) -> String {
    if truthy(field(post, "paused")) {
        return format!("{total} approved · posting paused");
    }
    if !truthy(field(post, "schedule")) {
        return format!("{total} approved · posting is manual");
    }
    format!(
        "{total} approved · next post {}",
        or_else_text(field(post, "next_post"), EM_DASH)
    )
}

/// The post queue: the approved drafts, in the order they will post.
fn queue_panel(queue: &[Draft], private: bool) -> String {
    let total = queue.len();
    if queue.is_empty() {
        return panel(
            "Queue",
            "<div class=\"panel-body\"><p class=\"muted\">Nothing approved yet — drafts you approve on the <strong>Review queue</strong> tab land here, in the order they will post. <a href=\"/review\">Open Review queue</a>.</p></div>",
            "",
            QUEUE_ANCHOR,
        );
    }
    let rows: String = queue
        .iter()
        .enumerate()
        .map(|(index, draft)| queue_row(draft, index + 1, total, private))
        .collect::<Vec<_>>()
        .concat();
    // One draft needs no ordering, so the hint and reset stay away until there
    // is an order to set.
    let foot = if total > 1 {
        format!(
            "<div class=\"qfoot\"><span>Drag a row, or use Top / Up / Down, to set what posts first.</span><form method=\"post\" action=\"/queue/reset\"><input type=\"hidden\" name=\"next\" value=\"{QUEUE_NEXT_URL}\"><button type=\"submit\" class=\"btn btn-sm btn-quiet\">Reset order</button></form></div>"
        )
    } else {
        String::new()
    };
    panel(
        "Queue",
        &format!("<div class=\"qlist\" id=\"post-queue-list\">{rows}</div>{foot}"),
        "",
        QUEUE_ANCHOR,
    )
}

/// The post queue page's body.
fn queue_body(
    queue: &[Draft],
    post: Option<&Value>,
    private: bool,
    generated_at: DateTime<Local>,
) -> String {
    let post_control = if truthy(field(post, "schedule")) {
        format!(
            "<div class=\"cmdbar\"><form method=\"post\" action=\"/publish/run\"><input type=\"hidden\" name=\"next\" value=\"{QUEUE_NEXT_URL}\"><button type=\"submit\">Post approved now</button></form></div>"
        )
    } else {
        String::new()
    };
    let header = format!(
        "<header><div><h1>Post queue</h1><div class=\"sub\">{} · generated {}</div></div>{post_control}</header>",
        escape(&queue_summary(queue.len(), post)),
        escape(&stamp_of(generated_at))
    );
    let body = format!("{header}{}", queue_panel(queue, private));
    if queue.is_empty() {
        body
    } else {
        // The drag-to-reorder enhancement only means anything with rows.
        format!("{body}{QUEUE_SCRIPT}")
    }
}

/// The dashboard page's body.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn dashboard_body(
    stats: &Value,
    refresh: &Value,
    scan: &Value,
    post: Option<&Value>,
    token: Option<&Value>,
    health: Option<&Value>,
    feed_section: &str,
    feed_label: &str,
    feed_count: usize,
    account_label: &str,
    generated_at: DateTime<Local>,
) -> String {
    let drafts = field(Some(stats), "drafts");
    let published = field(Some(stats), "published");
    let publish = field(Some(stats), "publish").filter(|value| truthy(Some(value)));

    let post_controls = match post {
        None => String::new(),
        Some(post) => {
            let toggle = if truthy(field(Some(post), "paused")) {
                "<form method=\"post\" action=\"/publish/resume\"><button type=\"submit\">Resume posting</button></form>"
            } else {
                "<form method=\"post\" action=\"/publish/pause\"><button type=\"submit\">Pause posting</button></form>"
            };
            format!(
                "<form method=\"post\" action=\"/publish/run\"><button type=\"submit\">Post approved now</button></form>{toggle}"
            )
        }
    };
    let refresh_control = if feed_label.is_empty() {
        String::new()
    } else {
        "<form method=\"post\" action=\"/refresh\"><button type=\"submit\">Refresh feed</button></form>".to_string()
    };
    let controls = format!(
        "<div class=\"cmdbar\">{refresh_control}<form method=\"post\" action=\"/scan\"><button type=\"submit\">Scan sources</button></form>{post_controls}</div>"
    );
    let who = if account_label.is_empty() {
        "no destination configured".to_string()
    } else {
        escape(account_label)
    };
    let header = format!(
        "<header><div><h1>Factory</h1><div class=\"sub\">{who} · generated {}</div></div>{controls}</header>",
        escape(&stamp_of(generated_at))
    );

    let feed_panel = if feed_label.is_empty() {
        // No reader for the enabled destinations — no feed panel to show.
        String::new()
    } else if feed_section.is_empty() {
        panel(
            feed_label,
            "<div class=\"panel-body\"><p class=\"muted\">No feed cached yet — click <strong>Refresh feed</strong> to load it.</p></div>",
            "",
            "",
        )
    } else {
        panel(
            feed_label,
            &format!("<div class=\"qlist\">{feed_section}</div>"),
            &format!("<span class=\"pill\">{feed_count} cached</span>"),
            "",
        )
    };

    let mut schedule_rows = run_line("Feed refresh", refresh, "");
    schedule_rows.push_str(&run_line("Source scan", scan, ""));
    if let Some(post) = post {
        schedule_rows.push_str(&run_line("Post schedule", post, &posting_detail(publish)));
        if truthy(field(Some(post), "paused")) {
            schedule_rows.push_str(
                "<div class=\"sched-row\"><span class=\"dot dot-warn\" aria-hidden=\"true\"></span><span class=\"sched-name\">Next post<span class=\"small\">paused — resume to schedule the next post</span></span><span class=\"sched-when\">—</span></div>",
            );
        } else {
            let note = escape(&next_post_note(publish));
            let next_post = escape(&or_else_text(field(Some(post), "next_post"), EM_DASH));
            let row = format!(
                "<div class=\"sched-row\"><span class=\"dot dot-ok\" aria-hidden=\"true\"></span><span class=\"sched-name\">Next post<span class=\"small\">{note}</span></span><span class=\"sched-when\">{next_post}</span></div>"
            );
            schedule_rows.push_str(&row);
        }
    }
    let schedule_panel = panel(
        "Schedulers",
        &format!("<div class=\"sched\">{schedule_rows}</div>"),
        &format!(
            "<span class=\"pill\">{} source(s)</span>",
            array(field(Some(stats), "sources")).len()
        ),
        "",
    );
    let ledger_rows = vec![
        (
            "Seen items",
            escape(&scalar(field(Some(stats), "seen"), "0")),
        ),
        ("Drafts total", escape(&scalar(field(drafts, "total"), "0"))),
        ("Open drafts", escape(&scalar(field(drafts, "open"), "0"))),
        ("Published", escape(&scalar(field(published, "total"), "0"))),
        (
            "Min interval (days)",
            escape(&scalar(field(publish, "interval_days"), "")),
        ),
    ];
    let ledger_panel = panel(
        "Ledger",
        &format!("<div class=\"panel-body\">{}</div>", kv_rows(&ledger_rows)),
        "",
        "",
    );

    let left = format!(
        "<div class=\"stack\">{}{feed_panel}</div>",
        attention(stats, token, health)
    );
    let right = format!("<div class=\"stack\">{schedule_panel}{ledger_panel}</div>");
    let cols = format!("<div class=\"cols\">{left}{right}</div>");
    format!("{header}{}{cols}", pipeline(stats, scan, post))
}

/// The publish audit log's body (records newest first on the page).
fn publish_body(records: &[Value], generated_at: DateTime<Local>) -> String {
    let sent = records
        .iter()
        .filter(|record| !truthy(field(Some(record), "deleted")))
        .count();
    let header = format!(
        "<header><div><h1>Published</h1><div class=\"sub\">{sent} post(s) · generated {}</div></div></header>",
        escape(&stamp_of(generated_at))
    );
    if records.is_empty() {
        return format!(
            "{header}{}",
            panel(
                "Audit log",
                "<div class=\"panel-body\"><p class=\"muted\">Nothing published yet.</p></div>",
                "",
                ""
            )
        );
    }
    let rows: Vec<Vec<String>> = records.iter().rev().map(publish_row).collect();
    format!(
        "{header}{}",
        panel(
            "Audit log",
            &format!(
                "<div class=\"panel-body\">{}</div>",
                table(&["When", "Source", "Destination", "Post"], &rows)
            ),
            &format!("<span class=\"pill\">{} record(s)</span>", records.len()),
            ""
        )
    )
}

/// One audit record's cells.
fn publish_row(record: &Value) -> Vec<String> {
    let source = or_else_text(field(Some(record), "source"), "");
    let url = or_else_text(field(Some(record), "url"), "");
    let deleted = truthy(field(Some(record), "deleted"));
    let source_cell = if url.is_empty() {
        escape(&source)
    } else {
        format!("<a href=\"{}\">{}</a>", escape(&url), escape(&source))
    };
    let destination = or_else_text(field(Some(record), "destination"), "");
    let permalink = or_else_text(field(Some(record), "permalink"), "");
    let (destination_cell, post_cell, when) = if deleted {
        // A retraction tombstone: the log keeps the fact that the send existed,
        // and names when it was taken down.
        (
            format!(
                "{} <span class=\"muted\">deleted</span>",
                escape(&destination)
            ),
            "<span class=\"muted\">removed</span>".to_string(),
            or_else_text(field(Some(record), "deleted_at"), ""),
        )
    } else if destination == "linkedin" {
        // LinkedIn's post URL is a read-back guess, not the created post's id.
        (
            escape(&destination),
            "<span class=\"muted\">posted</span>".to_string(),
            or_else_text(field(Some(record), "posted_at"), ""),
        )
    } else {
        // A send with no feed story returns no post — show no link.
        let post = if permalink.is_empty() {
            String::new()
        } else {
            format!(
                "<a href=\"{}\">{}</a>",
                escape(&permalink),
                escape(&permalink)
            )
        };
        (
            escape(&destination),
            post,
            or_else_text(field(Some(record), "posted_at"), ""),
        )
    };
    vec![escape(&when), source_cell, destination_cell, post_cell]
}

/// `yes` / `no` for a boolean setting.
fn yes_no(flag: bool) -> String {
    if flag {
        "yes".to_string()
    } else {
        "no".to_string()
    }
}

/// The status page's body: cards, health, tokens, schedules and tables.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn status_body(
    stats: &Value,
    refresh: &Value,
    scan: &Value,
    post: Option<&Value>,
    token: Option<&Value>,
    linkedin: Option<&Value>,
    health: Option<&Value>,
    generated_at: DateTime<Local>,
) -> String {
    let drafts = field(Some(stats), "drafts");
    let by_state = field(drafts, "by_state");
    let published = field(Some(stats), "published");
    let publish = field(Some(stats), "publish");

    let header = format!(
        "<header><div><h1>Status</h1><div class=\"sub\">generated {}</div></div></header>",
        escape(&stamp_of(generated_at))
    );
    let cards = format!(
        "<div class=\"cards\">{}{}{}</div>",
        card(
            &scalar(field(drafts, "open"), "0"),
            "Open drafts",
            &format!("{} total", scalar(field(drafts, "total"), "0"))
        ),
        card(&scalar(field(published, "total"), "0"), "Published", ""),
        card(&scalar(field(Some(stats), "seen"), "0"), "Seen items", "")
    );

    let source_rows: Vec<Vec<String>> = array(field(Some(stats), "sources"))
        .iter()
        .map(|source| {
            let url = scalar(field(Some(source), "url"), "");
            vec![
                escape(&scalar(field(Some(source), "name"), "")),
                escape(&scalar(field(Some(source), "type"), "")),
                format!("<a href=\"{}\">{}</a>", escape(&url), escape(&url)),
                escape(&scalar(field(Some(source), "lang"), "")),
            ]
        })
        .collect();

    let mut state_entries: Vec<(&String, &Value)> = pairs(by_state).collect();
    state_entries.sort_by(|left, right| left.0.cmp(right.0));
    let state_rows: Vec<Vec<String>> = state_entries
        .into_iter()
        .map(|(state, count)| vec![escape(state), escape(&scalar(Some(count), ""))])
        .collect();

    let destination_rows: Vec<Vec<String>> = array(field(publish, "destination_state"))
        .iter()
        .map(|destination| {
            vec![
                escape(&scalar(field(Some(destination), "name"), "")),
                escape(&scalar(field(Some(destination), "label"), "")),
                yes_no(truthy(field(Some(destination), "enabled"))),
                yes_no(truthy(field(Some(destination), "configured"))),
            ]
        })
        .collect();

    let publish_rows = vec![
        vec![
            "enabled".to_string(),
            py_bool(truthy(field(publish, "enabled"))).to_string(),
        ],
        vec![
            "routed".to_string(),
            escape(&join_array(field(publish, "destinations"), ", ")),
        ],
        vec![
            "min interval (days)".to_string(),
            escape(&scalar(field(publish, "interval_days"), "")),
        ],
        vec![
            "interval remaining (days)".to_string(),
            escape(&scalar(field(publish, "interval_remaining"), "")),
        ],
        vec![
            "approved waiting".to_string(),
            escape(&scalar(field(publish, "approved"), "")),
        ],
        vec![
            "next up".to_string(),
            escape(dash_if_empty(&next_draft_label(publish))),
        ],
        vec![
            "post at".to_string(),
            escape(dash_if_empty(&post_at_label(publish))),
        ],
        vec![
            "post per slot".to_string(),
            escape(&scalar(field(publish, "post_per_slot"), "")),
        ],
    ];

    let mut schedules = run_line("Feed refresh", refresh, "");
    schedules.push_str(&run_line("Source scan", scan, ""));
    if let Some(post) = post {
        schedules.push_str(&run_line("Post schedule", post, &posting_detail(publish)));
    }

    let destinations_panel = if destination_rows.is_empty() {
        String::new()
    } else {
        panel(
            "Destinations",
            &format!(
                "<div class=\"panel-body\">{}</div>",
                table(
                    &["Name", "Label", "Routed", "Configured"],
                    &destination_rows
                )
            ),
            "",
            "",
        )
    };

    let left = format!(
        "<div class=\"stack\">{}{}{}{}{}</div>",
        health_panel(health),
        token_section(token),
        linkedin_section(linkedin),
        panel(
            "Schedules",
            &format!("<div class=\"sched\">{schedules}</div>"),
            "",
            ""
        ),
        panel(
            "Sources",
            &format!(
                "<div class=\"panel-body\">{}</div>",
                table(&["Name", "Type", "URL", "Lang"], &source_rows)
            ),
            "",
            ""
        )
    );
    let right = format!(
        "<div class=\"stack\">{}{}{}</div>",
        panel(
            "Drafts by state",
            &format!(
                "<div class=\"panel-body\">{}</div>",
                table(&["State", "Count"], &state_rows)
            ),
            "",
            ""
        ),
        destinations_panel,
        panel(
            "Publishing",
            &format!(
                "<div class=\"panel-body\">{}</div>",
                table(&["Setting", "Value"], &publish_rows)
            ),
            "",
            ""
        )
    );
    format!("{header}{cards}<div class=\"cols\">{left}{right}</div>")
}

/// Render the single control surface.
///
/// The feed panel is platform-owned: the caller passes a pre-rendered
/// `feed_section` and its `feed_label`; when there is no reader the panel is
/// omitted entirely, so this module never imports a platform adapter. The post
/// queue has its own page ([`render_queue`]), so the order and the controls that
/// set it live together. `config` is carried for the composition root's
/// symmetry; this page renders only the snapshot it is handed.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn render_dashboard(
    _config: &Config,
    stats: &Value,
    refresh: &Value,
    scan: &Value,
    post: Option<&Value>,
    token: Option<&Value>,
    health: Option<&Value>,
    feed_section: &str,
    feed_label: &str,
    feed_count: usize,
    account_label: &str,
    message: &str,
    private: bool,
) -> String {
    let body = dashboard_body(
        stats,
        refresh,
        scan,
        post,
        token,
        health,
        feed_section,
        feed_label,
        feed_count,
        account_label,
        Local::now(),
    );
    ui::layout(
        "Social Content Factory — factory",
        &body,
        "dashboard",
        message,
        private,
        "info",
    )
}

/// Render the post queue, in the order the poster will drain it.
///
/// `queue` is the poster's own list, so row #1 is exactly the draft that posts
/// next; the reorder controls set that order and each row's Post buttons send
/// that one draft now (one platform per button).
#[must_use]
pub fn render_queue(queue: &[Draft], post: Option<&Value>, message: &str, private: bool) -> String {
    let body = queue_body(queue, post, private, Local::now());
    ui::layout(
        "Social Content Factory — post queue",
        &body,
        "queue",
        message,
        private,
        "info",
    )
}

/// Render the publish audit log, newest first.
#[must_use]
pub fn render_publish(records: &[Value], private: bool) -> String {
    let body = publish_body(records, Local::now());
    ui::layout(
        "Social Content Factory — published",
        &body,
        "publish",
        "",
        private,
        "info",
    )
}

/// Render the status page from the `/api/status` snapshot.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn render_status(
    stats: &Value,
    refresh: &Value,
    scan: &Value,
    post: Option<&Value>,
    token: Option<&Value>,
    linkedin: Option<&Value>,
    health: Option<&Value>,
    private: bool,
) -> String {
    let body = status_body(
        stats,
        refresh,
        scan,
        post,
        token,
        linkedin,
        health,
        Local::now(),
    );
    ui::layout(
        "Social Content Factory — status",
        &body,
        "status",
        "",
        private,
        "info",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use social_bot_domain::drafts::State;

    fn generated() -> DateTime<Local> {
        // The tests assert page content, never the clock.
        Local::now()
    }

    fn stats() -> Value {
        json!({
            "sources": [
                {"name": "atento-blog", "type": "index", "url": "https://atento.vn/blog", "lang": "vi"}
            ],
            "drafts": {"total": 8, "open": 8, "by_state": {"extracted": 0, "ai_draft": 8}},
            "seen": 8,
            "published": {"total": 2, "private": 1, "recent": []},
            "publish": {
                "enabled": true,
                "private": false,
                "destinations": ["facebook"],
                "destination_state": [
                    {"name": "facebook", "label": "Facebook", "enabled": true, "configured": true},
                    {"name": "linkedin", "label": "LinkedIn", "enabled": false, "configured": false}
                ],
                "post_at": ["09:00", "20:00"],
                "post_per_slot": 1,
                "interval_days": 2,
                "interval_remaining": 0,
                "approved": 2,
                "next_draft": {
                    "id": "post-old",
                    "title": "Oldest approved draft",
                    "source": "atento-blog",
                    "has_image": true
                }
            }
        })
    }

    fn refresh() -> Value {
        json!({
            "busy": false,
            "ok": true,
            "error": null,
            "last_finished": "2026-09-10 07:00:00",
            "schedule": ["07:00", "19:00"],
            "next": "2026-09-10 19:00"
        })
    }

    fn scan() -> Value {
        json!({
            "busy": false,
            "ok": null,
            "error": null,
            "last_added": null,
            "last_finished": null,
            "schedule": ["06:00"],
            "next": "2026-09-11 06:00"
        })
    }

    fn post() -> Value {
        json!({
            "busy": false,
            "ok": null,
            "error": null,
            "last_posted": null,
            "last_finished": null,
            "schedule": ["09:00", "20:00"],
            "next": "2026-09-11 09:00",
            "next_post": "2026-09-11 09:00"
        })
    }

    fn health() -> Value {
        json!({
            "status": "degraded",
            "issues": [
                {
                    "kind": "linkedin_gateway_down",
                    "title": "LinkedIn gateway unreachable",
                    "message": "cannot reach the gateway: connection refused",
                    "severity": "critical"
                },
                {
                    "kind": "posting_silent",
                    "title": "Nothing published recently",
                    "message": "no public post for 2.0 d while 2 approved draft(s) wait",
                    "severity": "warning"
                }
            ],
            "checked_at": "2026-09-10 12:00:00"
        })
    }

    /// `render_dashboard_html` as the app wires it: a Facebook feed panel.
    fn dash() -> String {
        dashboard_body(
            &stats(),
            &refresh(),
            &scan(),
            None,
            None,
            None,
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        )
    }

    fn queued(draft_id: &str) -> Draft {
        Draft {
            id: draft_id.to_string(),
            state: State::Approved,
            caption: format!("[Học cùng Atento]\n\nHook for {draft_id}."),
            excerpt: format!("Excerpt for {draft_id}."),
            source: "bytebytego".to_string(),
            published: "2026-09-09T15:30:00+00:00".to_string(),
            destinations: vec!["facebook".to_string()],
            ..Draft::default()
        }
    }

    fn queue_out(queue: &[Draft], post: Option<&Value>, private: bool) -> String {
        queue_body(queue, post, private, generated())
    }

    fn records() -> Vec<Value> {
        vec![
            json!({
                "id": "a",
                "source": "atento-blog",
                "url": "https://atento.vn/blog/a",
                "destination": "facebook",
                "post_id": "1_2",
                "permalink": "https://www.facebook.com/1_2",
                "posted_at": "2026-09-09T10:00:00+00:00"
            }),
            json!({
                "id": "b",
                "source": "atento-blog",
                "url": "",
                "destination": "facebook",
                "post_id": "122131563729359840",
                "permalink": "",
                "posted_at": "2026-09-10T09:07:15+00:00",
                "private": true
            }),
        ]
    }

    fn status_out(
        stats: &Value,
        post: Option<&Value>,
        token: Option<&Value>,
        health: Option<&Value>,
    ) -> String {
        status_body(
            stats,
            &refresh(),
            &scan(),
            post,
            token,
            None,
            health,
            generated(),
        )
    }

    fn blocked(row: &str, direction: &str) -> bool {
        let needle = format!("value=\"{direction}\"");
        let Some(start) = row.find(&needle) else {
            return false;
        };
        let rest = &row[start..];
        let end = rest.find('>').unwrap_or(rest.len());
        rest[..end].contains(" disabled")
    }

    // -- dashboard ------------------------------------------------------

    #[test]
    fn dashboard_controls_post_to_refresh_and_scan() {
        let out = dash();
        assert!(out.contains("action=\"/refresh\"") && out.contains("Refresh feed"));
        assert!(out.contains("action=\"/scan\"") && out.contains("Scan sources"));
    }

    #[test]
    fn dashboard_shows_counts_and_schedule() {
        let out = dash();
        assert!(out.contains(">8<"), "open drafts: {out}");
        assert!(out.contains("2026-09-10 19:00"), "next refresh: {out}");
        assert!(out.contains("2026-09-11 06:00"), "next scan: {out}");
    }

    #[test]
    fn dashboard_renders_feed_items() {
        let out = dashboard_body(
            &stats(),
            &refresh(),
            &scan(),
            None,
            None,
            None,
            "<div class=\"qrow\">Hello fans</div>",
            "Facebook feed",
            1,
            "Atento Education",
            generated(),
        );
        assert!(out.contains("Hello fans"));
        assert!(out.contains("Facebook feed"));
    }

    #[test]
    fn dashboard_no_cache_hint() {
        assert!(dash().contains("No feed cached yet"));
    }

    #[test]
    fn dashboard_no_reader_hides_the_feed_panel_and_control() {
        let out = dashboard_body(
            &stats(),
            &refresh(),
            &scan(),
            None,
            None,
            None,
            "",
            "",
            0,
            "",
            generated(),
        );
        assert!(!out.contains("No feed cached yet"));
        assert!(!out.contains("action=\"/refresh\""));
        assert!(out.contains("no destination configured"));
    }

    #[test]
    fn dashboard_shows_the_account_label() {
        assert!(dash().contains("Atento Education"));
    }

    #[test]
    fn dashboard_health_issues_are_attention_rows() {
        let out = dashboard_body(
            &stats(),
            &refresh(),
            &scan(),
            None,
            None,
            Some(&health()),
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(out.contains("LinkedIn gateway unreachable"));
        assert!(out.contains("cannot reach the gateway"));
        assert!(out.contains("Nothing published recently"));
    }

    #[test]
    fn dashboard_a_clean_health_report_has_no_token_row() {
        let token = json!({"valid": false, "error": "OAuthException"});
        let clean = json!({"status": "ok", "issues": []});
        let out = dashboard_body(
            &stats(),
            &refresh(),
            &scan(),
            None,
            Some(&token),
            Some(&clean),
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(!out.contains("Token invalid"));
        assert!(out.contains("draft(s) waiting for review"));
    }

    #[test]
    fn dashboard_has_no_image_jobs_panel() {
        assert!(!dash().contains("Image jobs"));
    }

    #[test]
    fn dashboard_no_longer_carries_the_queue() {
        let out = dash();
        assert!(!out.contains("id=\"post-queue\""));
        assert!(!out.contains("/queue/order"));
        assert!(!out.contains("class=\"qrow qrow-manage\""));
        assert!(!out.contains("data-draft-id"));
    }

    // -- post queue -----------------------------------------------------

    #[test]
    fn queue_rows_show_position_and_controls() {
        let out = queue_out(&[queued("a"), queued("b")], None, false);
        assert!(out.contains("id=\"post-queue\""));
        assert!(out.contains("class=\"qrow qrow-manage\" data-draft-id=\"a\""));
        assert!(out.contains("class=\"qrow-main\" href=\"/review/a\""));
        assert!(out.contains("class=\"qgrip\""));
        assert!(out.contains("<span class=\"pill\">#1 / 2</span>"));
        assert!(out.contains("action=\"/queue/a/move\""));
        assert!(out.contains("value=\"top\"") && out.contains("value=\"up\""));
        assert!(out.contains("value=\"down\""));
        assert!(out.contains(">Hook for a.</span>")); // the hook titles the row
    }

    #[test]
    fn queue_next_to_post_marks_only_the_first_row() {
        let out = queue_out(&[queued("a"), queued("b")], None, false);
        assert_eq!(out.matches("Next to post").count(), 1);
        assert!(out.find("Next to post") < out.find("Hook for b"));
    }

    #[test]
    fn queue_only_the_ends_are_blocked() {
        let out = queue_out(&[queued("a"), queued("b"), queued("c")], None, false);
        let rows: Vec<&str> = out.split("class=\"qrow qrow-manage\"").skip(1).collect();
        let states: Vec<Vec<bool>> = rows
            .iter()
            .map(|row| {
                ["top", "up", "down"]
                    .iter()
                    .map(|direction| blocked(row, direction))
                    .collect()
            })
            .collect();
        assert_eq!(
            states,
            vec![
                vec![true, true, false],   // #1 is at the top: it can only move down
                vec![false, false, false], // #2 can move either way
                vec![false, false, true],  // #3 is last: it can only move up
            ]
        );
    }

    #[test]
    fn queue_headline_names_the_next_post() {
        let out = queue_out(&[queued("a")], Some(&post()), false);
        assert!(out.contains("1 approved · next post 2026-09-11 09:00"));
    }

    #[test]
    fn queue_headline_reports_a_pause() {
        let mut paused = post();
        paused["paused"] = json!(true);
        let out = queue_out(&[queued("a")], Some(&paused), false);
        assert!(out.contains("1 approved · posting paused"));
    }

    #[test]
    fn queue_headline_says_when_posting_is_manual() {
        let mut manual = post();
        manual["schedule"] = json!([]);
        let out = queue_out(&[queued("a")], Some(&manual), false);
        assert!(out.contains("1 approved · posting is manual"));
    }

    #[test]
    fn queue_carries_post_approved_now_when_scheduled() {
        let out = queue_out(&[queued("a")], Some(&post()), false);
        assert!(out.contains("action=\"/publish/run\""));
        assert!(out.contains("Post approved now"));
    }

    #[test]
    fn queue_no_post_approved_now_without_a_schedule() {
        let mut manual = post();
        manual["schedule"] = json!([]);
        let out = queue_out(&[queued("a")], Some(&manual), false);
        assert!(!out.contains("action=\"/publish/run\""));
        assert!(!out.contains("Post approved now"));
    }

    #[test]
    fn queue_footer_only_appears_with_an_order_to_set() {
        assert!(!queue_out(&[queued("a")], None, false).contains("Reset order"));
        let out = queue_out(&[queued("a"), queued("b")], None, false);
        assert!(out.contains("class=\"qfoot\""));
        assert!(out.contains("Drag a row, or use Top / Up / Down, to set what posts first."));
        assert!(out.contains("action=\"/queue/reset\""));
        assert!(out.contains("name=\"next\" value=\"/queue#post-queue\""));
    }

    #[test]
    fn queue_empty_queue_says_where_drafts_come_from() {
        let out = queue_out(&[], None, false);
        assert!(out.contains("Nothing approved yet"));
        assert!(out.contains("href=\"/review\""));
        assert!(!out.contains("class=\"qrow qrow-manage\""));
    }

    #[test]
    fn queue_drag_script_posts_to_the_queue_endpoint() {
        let out = queue_out(&[queued("a"), queued("b")], None, false);
        assert!(out.contains("getElementById('post-queue-list')"));
        assert!(out.contains("fetch('/queue/order'"));
        // The drop surface is the whole document, not the rows.
        assert!(out.contains("document.addEventListener('dragover'"));
        assert!(out.contains("document.addEventListener('drop'"));
    }

    #[test]
    fn queue_no_drag_script_without_rows() {
        assert!(!queue_out(&[], None, false).contains("getElementById('post-queue-list')"));
    }

    #[test]
    fn queue_renders_exactly_the_list_it_is_given() {
        let out = queue_out(&[queued("a")], None, false);
        assert!(out.contains("qrow"));
        assert_eq!(out.matches("class=\"qrow qrow-manage\"").count(), 1);
    }

    #[test]
    fn queue_row_content_is_escaped() {
        let mut draft = queued("x");
        draft.caption = "[Học cùng Atento]\n\n<script>alert(1)</script>".to_string();
        draft.excerpt = "<b>boom</b>".to_string();
        let out = queue_out(&[draft], None, false);
        assert!(!out.contains("<script>alert(1)</script>"));
        assert!(out.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(out.contains("&lt;b&gt;boom&lt;/b&gt;"));
    }

    #[test]
    fn queue_rows_name_each_destination_with_its_send_state() {
        let mut draft = queued("a");
        draft.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
        let out = queue_out(&[draft], None, false);
        assert!(out.contains("Facebook · pending"));
        assert!(out.contains("LinkedIn · pending"));
        assert!(out.contains("class=\"dot dot-warn\""));
    }

    #[test]
    fn queue_a_posted_destination_reads_as_posted() {
        let mut draft = queued("a");
        draft.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
        draft.posts.insert(
            "facebook".to_string(),
            social_bot_domain::drafts::PostRecord {
                post_id: "1_2".to_string(),
                permalink: "u".to_string(),
                posted_at: "now".to_string(),
                ..Default::default()
            },
        );
        let out = queue_out(&[draft], None, false);
        assert!(out.contains("Facebook · posted"));
        assert!(out.contains("LinkedIn · pending"));
    }

    #[test]
    fn queue_rows_carry_a_manual_post_button_per_pending_destination() {
        let mut draft = queued("a");
        draft.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
        let out = queue_out(&[draft], None, false);
        assert!(out.contains("action=\"/queue/a/publish\""));
        assert!(out.contains("name=\"destination\" value=\"facebook\""));
        assert!(out.contains("name=\"destination\" value=\"linkedin\""));
        // Icon-only buttons: the platform rides in title/aria-label, the face
        // shows just the brand mark.
        assert!(out.contains("title=\"Post to Facebook\""));
        assert!(out.contains("title=\"Post to LinkedIn\""));
        assert!(out.contains("<span aria-hidden=\"true\">f</span>"));
        assert!(out.contains("<span aria-hidden=\"true\">in</span>"));
        assert!(!out.contains("Post to Facebook</button>"));
    }

    #[test]
    fn queue_a_posted_destination_is_not_offered_again() {
        let mut draft = queued("a");
        draft.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
        draft.posts.insert(
            "facebook".to_string(),
            social_bot_domain::drafts::PostRecord {
                post_id: "1_2".to_string(),
                permalink: "u".to_string(),
                posted_at: "now".to_string(),
                ..Default::default()
            },
        );
        let out = queue_out(&[draft], None, false);
        let Some(start) = out.find("data-draft-id=\"a\"") else {
            panic!("the row is present");
        };
        let row = &out[start..];
        let Some(end) = row.find("</div></div>") else {
            panic!("the row closes");
        };
        let row = &row[..end];
        let publish_forms: Vec<&str> = row
            .split("<form")
            .filter(|segment| segment.contains("/publish"))
            .collect();
        assert_eq!(publish_forms.len(), 1);
        assert!(publish_forms[0].contains("value=\"linkedin\""));
        assert!(!publish_forms[0].contains("value=\"facebook\""));
    }

    #[test]
    fn queue_private_mode_confirms_a_private_facebook_send() {
        let out = queue_out(&[queued("a")], None, true);
        assert!(out.contains("Post this privately to Facebook"));
    }

    #[test]
    fn queue_public_mode_confirms_a_public_send() {
        let mut draft = queued("a");
        draft.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
        let out = queue_out(&[draft], None, false);
        assert!(out.contains("Post this publicly to LinkedIn?"));
    }

    #[test]
    fn queue_rows_carry_no_destination_retarget_form() {
        let out = queue_out(&[queued("a")], None, false);
        assert!(!out.contains("action=\"/queue/a/destinations\""));
        assert!(!out.contains(">Save</button>"));
    }

    #[test]
    fn queue_no_destination_checkboxes_even_with_two_destinations() {
        let mut draft = queued("a");
        draft.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
        let out = queue_out(&[draft], None, false);
        assert!(!out.contains("name=\"destinations\""));
        assert!(!out.contains("action=\"/queue/a/destinations\""));
    }

    #[test]
    fn queue_linkedin_row_has_no_image_note() {
        let mut draft = queued("a");
        draft.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
        draft.image = "https://img/x.jpg".to_string();
        let out = queue_out(&[draft], None, false);
        assert!(!out.contains("Facebook only"));
    }

    // -- published ------------------------------------------------------

    #[test]
    fn publish_lists_records_newest_first() {
        let out = publish_body(&records(), generated());
        assert!(out.contains("2 post(s)"));
        assert!(
            out.find("2026-09-10T09:07:15") < out.find("2026-09-09T10:00:00"),
            "newest first: {out}"
        );
    }

    #[test]
    fn publish_links_permalink_without_a_visibility_column() {
        let out = publish_body(&records(), generated());
        assert!(out.contains("https://www.facebook.com/1_2"));
        assert!(!out.contains("Visibility"));
        assert!(out.contains("<div class=\"sub\">2 post(s) · generated"));
    }

    #[test]
    fn publish_no_permalink_shows_no_post_id() {
        let out = publish_body(&records(), generated());
        assert!(!out.contains("122131563729359840"));
    }

    #[test]
    fn publish_linkedin_permalink_is_not_shown() {
        let records = vec![json!({
            "id": "c",
            "source": "atento-blog",
            "url": "",
            "destination": "linkedin",
            "post_id": "urn:li:activity:123",
            "permalink": "https://www.linkedin.com/feed/update/urn:li:activity:123/",
            "posted_at": "2026-09-11T10:00:00+00:00"
        })];
        let out = publish_body(&records, generated());
        assert!(!out.contains("linkedin.com"));
        assert!(!out.contains("urn:li:activity:123"));
        assert!(out.contains("posted"));
    }

    #[test]
    fn publish_a_retracted_send_is_shown_as_deleted() {
        let records = vec![
            json!({
                "id": "d",
                "source": "bytebytego",
                "url": "",
                "destination": "facebook",
                "post_id": "1_2",
                "permalink": "https://www.facebook.com/1_2",
                "posted_at": "2026-09-11T17:33:00+07:00",
                "audit_id": "abc"
            }),
            json!({
                "id": "d",
                "source": "bytebytego",
                "url": "",
                "destination": "facebook",
                "post_id": "1_2",
                "audit_id": "abc",
                "deleted": true,
                "deleted_at": "2026-09-11T17:50:00+07:00"
            }),
        ];
        let out = publish_body(&records, generated());
        assert!(out.contains("<div class=\"sub\">1 post(s) · generated"));
        assert!(out.contains("2026-09-11T17:50:00"));
        assert!(out.contains("<span class=\"muted\">deleted</span>"));
        assert!(out.contains("https://www.facebook.com/1_2</a>")); // the historical send
    }

    #[test]
    fn publish_empty() {
        assert!(publish_body(&[], generated()).contains("Nothing published yet."));
    }

    #[test]
    fn publish_escapes_source() {
        let records = vec![json!({"source": "<script>alert(1)</script>", "posted_at": "x"})];
        let out = publish_body(&records, generated());
        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;script&gt;"));
    }

    // -- status ---------------------------------------------------------

    #[test]
    fn status_renders_snapshot() {
        let out = status_out(&stats(), None, None, None);
        assert!(out.contains("atento-blog"));
        assert!(out.contains("ai_draft"));
        assert!(out.contains("min interval"));
        assert!(out.contains("2026-09-10 07:00:00")); // last refresh run
    }

    #[test]
    fn status_has_no_image_jobs_panel() {
        assert!(!status_out(&stats(), None, None, None).contains("Image jobs"));
    }

    #[test]
    fn status_shows_the_health_panel() {
        let out = status_out(&stats(), None, None, Some(&health()));
        assert!(out.contains("Health"));
        assert!(out.contains("LinkedIn gateway unreachable"));
        assert!(out.contains("2 issue(s)"));
    }

    #[test]
    fn status_health_all_clear() {
        let clean = json!({"status": "ok", "issues": []});
        let out = status_out(&stats(), None, None, Some(&clean));
        assert!(out.contains("No active issues."));
        assert!(out.contains("all clear"));
    }

    #[test]
    fn status_token_not_checked_yet() {
        assert!(status_out(&stats(), None, None, None).contains("Not checked yet."));
    }

    #[test]
    fn status_lists_destinations() {
        let out = status_out(&stats(), None, None, None);
        assert!(out.contains("Destinations"));
        assert!(out.contains("Facebook") && out.contains("LinkedIn"));
    }

    #[test]
    fn status_token_valid_with_expiry() {
        let token = json!({
            "valid": true,
            "type": "PAGE",
            "expires_at": "2026-11-09T21:12:21+00:00",
            "never_expires": false,
            "expires_in_days": 59,
            "scopes": ["pages_read_engagement", "pages_manage_posts"],
            "checked_at": "2026-09-11 08:00:00"
        });
        let out = status_out(&stats(), None, Some(&token), None);
        assert!(out.contains("badge-valid"));
        assert!(out.contains("in 59 day"));
        assert!(out.contains("2 granted"));
        assert!(out.contains("2026-09-11 08:00:00"));
    }

    #[test]
    fn status_token_never_expires() {
        let token = json!({
            "valid": true,
            "never_expires": true,
            "checked_at": "2026-09-11 08:00:00"
        });
        let out = status_out(&stats(), None, Some(&token), None);
        assert!(out.contains("badge-valid"));
        assert!(out.contains(">never<"));
    }

    #[test]
    fn status_token_invalid_shows_error() {
        let token = json!({
            "valid": false,
            "error": "Session has expired",
            "checked_at": "2026-09-11 08:00:00"
        });
        let out = status_out(&stats(), None, Some(&token), None);
        assert!(out.contains("badge-invalid"));
        assert!(out.contains("Session has expired"));
    }

    #[test]
    fn status_token_error_is_escaped() {
        let token = json!({
            "valid": false,
            "error": "<script>alert(1)</script>",
            "checked_at": "x"
        });
        let out = status_out(&stats(), None, Some(&token), None);
        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;script&gt;"));
    }

    #[test]
    fn status_shows_schedule_and_settings() {
        let out = status_out(&stats(), Some(&post()), None, None);
        assert!(out.contains("Post schedule"));
        assert!(out.contains("post at"));
        assert!(out.contains("09:00, 20:00"));
        assert!(out.contains("min interval (days)"));
        assert!(out.contains(">2<"));
    }

    #[test]
    fn status_lists_the_next_draft_and_interval() {
        let out = status_out(&stats(), Some(&post()), None, None);
        assert!(out.contains("next up"));
        assert!(out.contains("Oldest approved draft (post-old)"));
        assert!(out.contains("interval remaining (days)"));
    }

    #[test]
    fn status_posting_line_notes_the_interval_hold() {
        let mut stats = stats();
        stats["publish"]["interval_remaining"] = json!(2);
        let out = status_out(&stats, Some(&post()), None, None);
        assert!(out.contains("waits 2 day(s)"));
    }

    #[test]
    fn status_hides_posting_without_a_schedule() {
        let out = status_out(&stats(), None, None, None);
        assert!(!out.contains("Post schedule"));
        assert!(out.contains("post at")); // the setting row still renders, as "—"
    }

    #[test]
    fn status_reports_the_pause() {
        let mut paused = post();
        paused["paused"] = json!(true);
        let out = status_out(&stats(), Some(&paused), None, None);
        assert!(out.contains("<span class=\"sched-when\">paused</span>"));
    }

    // -- timed posting --------------------------------------------------

    #[test]
    fn dashboard_shows_next_post_and_control() {
        let out = dashboard_body(
            &stats(),
            &refresh(),
            &scan(),
            Some(&post()),
            None,
            None,
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(out.contains("Next post"));
        assert!(out.contains("2026-09-11 09:00"));
        assert!(out.contains("Post schedule"));
        assert!(out.contains("action=\"/publish/run\""));
    }

    #[test]
    fn dashboard_hides_posting_without_a_schedule() {
        let out = dash();
        assert!(!out.contains("Next post"));
        assert!(!out.contains("Post schedule"));
        assert!(!out.contains("action=\"/publish/run\""));
    }

    #[test]
    fn dashboard_next_post_card_names_the_draft() {
        let out = dashboard_body(
            &stats(),
            &refresh(),
            &scan(),
            Some(&post()),
            None,
            None,
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(out.contains("Next post"));
        assert!(out.contains("Oldest approved draft (post-old)"));
    }

    #[test]
    fn dashboard_posting_line_names_the_draft() {
        let out = dashboard_body(
            &stats(),
            &refresh(),
            &scan(),
            Some(&post()),
            None,
            None,
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(out.contains("next up Oldest approved draft (post-old)"));
    }

    #[test]
    fn dashboard_says_when_nothing_is_approved() {
        let mut stats = stats();
        stats["publish"]["approved"] = json!(0);
        stats["publish"]["next_draft"] = Value::Null;
        let out = dashboard_body(
            &stats,
            &refresh(),
            &scan(),
            Some(&post()),
            None,
            None,
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(out.contains("nothing approved yet"));
    }

    #[test]
    fn dashboard_shows_the_interval_hold() {
        let mut stats = stats();
        stats["publish"]["interval_remaining"] = json!(2);
        let out = dashboard_body(
            &stats,
            &refresh(),
            &scan(),
            Some(&post()),
            None,
            None,
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(out.contains("in 2 day(s)"));
    }

    #[test]
    fn dashboard_next_post_shows_the_interval_aware_time() {
        // The scheduler wakes tomorrow, but the interval holds the post back:
        // the Next post row shows the slot that can send, not the next wake.
        let mut stats = stats();
        stats["publish"]["interval_remaining"] = json!(1);
        let mut post = post();
        post["next"] = json!("2026-09-12 19:51");
        post["next_post"] = json!("2026-09-13 20:14");
        let out = dashboard_body(
            &stats,
            &refresh(),
            &scan(),
            Some(&post),
            None,
            None,
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(out.contains("<span class=\"sched-when\">2026-09-13 20:14</span>"));
        // the scheduler wake stays, but only on the Post schedule row
        assert!(out.contains("<span class=\"sched-when\">next 2026-09-12 19:51</span>"));
    }

    #[test]
    fn dashboard_next_draft_title_is_escaped() {
        let mut stats = stats();
        stats["publish"]["next_draft"] = json!({"id": "x", "title": "<script>alert(1)</script>"});
        let out = dashboard_body(
            &stats,
            &refresh(),
            &scan(),
            Some(&post()),
            None,
            None,
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;script&gt;"));
    }

    // -- posting pause --------------------------------------------------

    #[test]
    fn dashboard_offers_pause_when_running() {
        let out = dashboard_body(
            &stats(),
            &refresh(),
            &scan(),
            Some(&post()),
            None,
            None,
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(out.contains("action=\"/publish/pause\"") && out.contains("Pause posting"));
        assert!(!out.contains("action=\"/publish/resume\""));
    }

    #[test]
    fn dashboard_offers_resume_when_paused() {
        let mut paused = post();
        paused["paused"] = json!(true);
        let out = dashboard_body(
            &stats(),
            &refresh(),
            &scan(),
            Some(&paused),
            None,
            None,
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(out.contains("action=\"/publish/resume\"") && out.contains("Resume posting"));
        assert!(!out.contains("action=\"/publish/pause\""));
    }

    #[test]
    fn dashboard_reports_the_pause() {
        let mut paused = post();
        paused["paused"] = json!(true);
        let out = dashboard_body(
            &stats(),
            &refresh(),
            &scan(),
            Some(&paused),
            None,
            None,
            "",
            "Facebook feed",
            0,
            "Atento Education",
            generated(),
        );
        assert!(out.contains("<span class=\"sched-when\">paused</span>"));
        assert!(out.contains("resume to schedule the next post"));
        assert!(out.contains("posting paused")); // the Approved pipeline stage
    }

    #[test]
    fn dashboard_no_pause_control_without_a_schedule() {
        let out = dash();
        assert!(!out.contains("action=\"/publish/pause\""));
        assert!(!out.contains("action=\"/publish/resume\""));
    }

    // -- helpers --------------------------------------------------------

    #[test]
    fn post_at_label_names_the_slots_and_skip_days() {
        let publish = json!({
            "destination_post_at": {"facebook": ["20:00-20:30"], "linkedin": ["14:00-14:30"]},
            "destination_skip_days": {"linkedin": [5, 6]},
            "post_at": ["09:00"]
        });
        assert_eq!(
            post_at_label(Some(&publish)),
            "facebook 20:00-20:30 · linkedin 14:00-14:30 (skips Sat, Sun)"
        );
        let plain = json!({"post_at": ["09:00", "20:00"]});
        assert_eq!(post_at_label(Some(&plain)), "09:00, 20:00");
    }

    #[test]
    fn scheduler_state_carries_a_dot_and_a_label() {
        assert_eq!(
            scheduler_state(&json!({"busy": true})),
            ("dot-warn", "running now".to_string())
        );
        assert_eq!(
            scheduler_state(&json!({"paused": true})),
            ("dot-warn", "paused".to_string())
        );
        assert_eq!(
            scheduler_state(&json!({"ok": true})),
            ("dot-ok", "last run ok".to_string())
        );
        assert_eq!(
            scheduler_state(&json!({"ok": false, "error": "boom"})),
            ("dot-danger", "last run failed — boom".to_string())
        );
        assert_eq!(
            scheduler_state(&json!({"ok": null})),
            ("dot-warn", "not run yet".to_string())
        );
    }

    #[test]
    fn escape_matches_pythons_html_escape() {
        assert_eq!(
            escape("<b class=\"x\">a & b's</b>"),
            "&lt;b class=&quot;x&quot;&gt;a &amp; b&#x27;s&lt;/b&gt;"
        );
    }
}
