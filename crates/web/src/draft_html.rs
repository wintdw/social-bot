//! The review queue and one draft's page.
//!
//! The list is [`render_drafts`]; the detail page with the editable caption and
//! the approve/reject actions is [`render_draft`]. Every dynamic value is
//! escaped, and every page returns through [`crate::ui::layout`].
//!
//! The Python module reaches the destination registry for labels and caps. The
//! web crate stays platform-agnostic and has no dependency on the destination
//! adapters, so the three registry facts the page needs (labels, the body cap on
//! `LinkedIn`, and which platforms take video) are mirrored here as private
//! constants. They are presentation data, not publishing behaviour.

use std::fmt::Write as _;
use std::sync::OnceLock;

use chrono::{Local, SecondsFormat};
use html_escape::encode_quoted_attribute;
use serde_json::Value;
use social_bot_domain::caption::{display_title, leading_masthead};
use social_bot_domain::config::Config;
use social_bot_domain::drafts::{Draft, State, VideoMode, parse_when};
use social_bot_store::Paths;
use social_bot_store::media;

use crate::ui::{self, BRAND_EYEBROW};
use crate::{DraftListOptions, DraftOptions};

/// The human label for a status filter chip (the badge shows the raw state).
const STATE_LABELS: [(&str, &str); 5] = [
    ("extracted", "Extracted"),
    ("ai_draft", "AI draft"),
    ("approved", "Approved"),
    ("posted", "Posted"),
    ("rejected", "Rejected"),
];

/// The pipeline stages a draft moves through, in order.
const PIPELINE_STEPS: [(&str, &str); 4] = [
    ("extracted", "Extracted"),
    ("ai_draft", "AI draft"),
    ("approved", "Approved"),
    ("posted", "Posted"),
];

/// The sort orders offered on the review list.
const SORTS: [(&str, &str); 2] = [("newest", "Newest first"), ("oldest", "Oldest first")];

/// Every known destination, registry order (Facebook first).
const DESTINATIONS: [&str; 2] = ["facebook", "linkedin"];

/// Destinations that can publish a video.
const VIDEO_DESTINATIONS: [&str; 1] = ["facebook"];

/// The platform whose post body has a hard cap, and that cap.
const LINKEDIN_MAX_CHARS: usize = 3000;

/// Client-side enhancement for the detail page: it keeps the post preview and
/// the character count in sync while editing, blocks a double submit, and asks
/// for confirmation before a public post. The form still works without it.
const DETAIL_SCRIPT: &str = r#"<script>
(function () {
  var form = document.getElementById('publish-form');
  if (!form) return;
  var caption = document.getElementById('caption');
  var tags = document.getElementById('hashtags');
  var count = document.getElementById('caption-count');
  var buttons = document.querySelectorAll('button[form="publish-form"]');
  function normTags() {
    return tags.value.trim().replace(/[,\n]+/g, ' ').replace(/\s+/g, ' ');
  }
  function sync() {
    var text = caption.value;
    var tagText = normTags();
    var body = document.getElementById('preview-body');
    var tagLine = document.getElementById('preview-tags');
    if (body) body.textContent = text;
    if (tagLine) tagLine.textContent = tagText;
    // `data-extra` is what the server appends beyond the caption (the source
    // link line) — without it the count here and the count on save disagree.
    var extra = parseInt(count.dataset.extra || '0', 10) || 0;
    count.textContent = String(text.length + extra + (tagText ? 2 + tagText.length : 0));
  }
  caption.addEventListener('input', sync);
  tags.addEventListener('input', sync);
  sync();
  form.addEventListener('submit', function (event) {
    if (form.dataset.submitting === '1') { event.preventDefault(); return; }
    var button = event.submitter;
    // What a submit *does* is read off where it goes, not off a list of button
    // names: Save overrides the form's action with formaction, so only a submit of
    // the form's own action publishes — and only that one asks for the posting
    // confirmation. A submit with no button (Enter in a field) counts as a post.
    var target = (button && button.getAttribute('formaction')) || form.getAttribute('action');
    var posts = target === form.getAttribute('action');
    var isApprove = !!button && button.name === 'approve';
    if (posts && !isApprove && form.dataset.private !== 'true') {
      // The button names the platform it sends to, so the confirmation matches
      // which one is about to go out rather than the draft's whole target list.
      var dest = (button && button.dataset && button.dataset.dest) || '__DEST__';
      if (!window.confirm('Post this publicly to ' + dest + '?')) {
        event.preventDefault();
        return;
      }
    }
    form.dataset.submitting = '1';
    for (var i = 0; i < buttons.length; i++) {
      if (buttons[i] !== button) buttons[i].disabled = true;
    }
    if (!button) return;
    // The button's own name is only a cue for which verb to show.
    if (isApprove) button.textContent = 'Approving…';
    else if (button.name === 'save') button.textContent = 'Saving…';
    else if (posts) button.textContent = 'Posting…';
  });
  var reject = document.getElementById('reject-form');
  if (reject) reject.addEventListener('submit', function (event) {
    if (!window.confirm('Reject this draft? It leaves the review queue.')) {
      event.preventDefault();
    }
  });
})();
</script>"#;

/// Escape text for an HTML text node or a double-quoted attribute, exactly as
/// Python's `html.escape` does (`&`, `<`, `>`, `"`, `'`; never `/`).
fn esc(value: &str) -> String {
    encode_quoted_attribute(value).into_owned()
}

/// The project root every served-media URL is versioned against.
///
/// `SOCIAL_BOT_HOME` when set, else the current directory — the same resolution
/// the API composition root uses. The Python renderer took the config dict and
/// skipped versioning when it was absent; the Rust renderer always has a
/// [`Config`], so every local media URL is versioned.
fn media_paths() -> &'static Paths {
    static PATHS: OnceLock<Paths> = OnceLock::new();
    PATHS.get_or_init(|| {
        let root = std::env::var("SOCIAL_BOT_HOME").unwrap_or_else(|_| ".".to_string());
        Paths::new(root)
    })
}

/// A media URL for HTML, versioned when it points at a local file.
fn src(config: &Config, url: &str) -> String {
    if url.is_empty() {
        return String::new();
    }
    media::served_url(media_paths(), config, url)
}

/// The human-facing label for a destination name.
fn label_for(name: &str) -> String {
    match name {
        "facebook" => "Facebook".to_string(),
        "linkedin" => "LinkedIn".to_string(),
        other => other.to_string(),
    }
}

/// Labels for several destination names, in order.
fn labels_for(names: &[String]) -> Vec<String> {
    names.iter().map(|name| label_for(name)).collect()
}

/// A destination's post-body cap, 0 when it has none.
const fn text_limit(name: &str) -> usize {
    match name.as_bytes() {
        b"linkedin" => LINKEDIN_MAX_CHARS,
        _ => 0,
    }
}

/// `application/x-www-form-urlencoded` escaping, as `urllib.parse.quote_plus`
/// produces it (unreserved characters stay, a space becomes `+`).
fn encode_param(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// The /review URL for these filters, omitting empties and page defaults.
fn review_query(
    source: &str,
    status: &str,
    q: &str,
    sort: &str,
    page: usize,
    per_page: usize,
) -> String {
    let mut params: Vec<(&str, String)> = Vec::with_capacity(6);
    if !source.is_empty() {
        params.push(("source", encode_param(source)));
    }
    if !status.is_empty() {
        params.push(("status", encode_param(status)));
    }
    if !q.is_empty() {
        params.push(("q", encode_param(q)));
    }
    if !sort.is_empty() {
        params.push(("sort", encode_param(sort)));
    }
    if page > 1 {
        params.push(("page", page.to_string()));
    }
    if per_page > 0 {
        params.push(("per_page", per_page.to_string()));
    }
    if params.is_empty() {
        return "/review".to_string();
    }
    let query = params
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    format!("/review?{query}")
}

/// One row: thumbnail, title, state/source/date, caption preview.
fn draft_card(draft: &Draft, config: &Config) -> String {
    let url = esc(&format!("/review/{}", draft.id));
    let fallback = if draft.title.is_empty() {
        &draft.id
    } else {
        &draft.title
    };
    let title = esc(&display_title(&draft.caption, fallback));

    let thumb = if !draft.video.is_empty() {
        // A video row shows the clip's first frame implicitly (browsers paint a
        // poster from metadata); no separate thumbnail is generated.
        format!(
            "<span class=\"qthumb video\"><video src=\"{}\" preload=\"metadata\" muted aria-hidden=\"true\"></video></span>",
            esc(&src(config, &draft.video))
        )
    } else if !draft.image.is_empty() {
        format!(
            "<span class=\"qthumb\"><img src=\"{}\" alt=\"\" loading=\"lazy\"></span>",
            esc(&src(config, &draft.image))
        )
    } else {
        "<span class=\"qthumb empty\" aria-hidden=\"true\"></span>".to_string()
    };

    let mut meta = vec![ui::badge(draft.state.as_str())];
    if !draft.source.is_empty() {
        meta.push(format!(
            "<span class=\"badge badge-source\">{}</span>",
            esc(&draft.source)
        ));
    }
    let masthead = leading_masthead(&draft.caption);
    if !masthead.is_empty() {
        meta.push(format!("<span class=\"pill\">{}</span>", esc(&masthead)));
    }
    // Show the item's own date — the one the list is sorted by — falling back
    // to when it was queued (a source without dates still shows something).
    let stamp = if !draft.published.is_empty() {
        &draft.published
    } else if !draft.created_at.is_empty() {
        &draft.created_at
    } else {
        &draft.updated_at
    };
    let label = if draft.published.is_empty() {
        "queued"
    } else {
        "published"
    };
    let shown = ui::fmt_when(stamp);
    if !shown.is_empty() {
        if let Some(machine) = parse_when(stamp) {
            // <time datetime> must be ISO 8601, not the raw RFC 822.
            meta.push(format!(
                "<time datetime=\"{}\">{label} {}</time>",
                esc(&machine.to_rfc3339_opts(SecondsFormat::Secs, false)),
                esc(&shown)
            ));
        } else {
            meta.push(format!("<span>{label} {}</span>", esc(&shown)));
        }
    }

    let mut body = vec![
        format!("<span class=\"qtitle\">{title}</span>"),
        format!("<span class=\"qmeta\">{}</span>", meta.concat()),
    ];
    if !draft.excerpt.is_empty() {
        body.push(format!(
            "<span class=\"qpreview\">{}</span>",
            esc(&draft.excerpt)
        ));
    }

    format!(
        "<a class=\"qrow\" href=\"{url}\">{thumb}<span class=\"qbody\">{}</span><span class=\"qgo\" aria-hidden=\"true\">›</span></a>",
        body.concat()
    )
}

/// One option in the status segmented control (a plain link, no JS).
fn segment(label: &str, href: &str, active: bool, count: Option<usize>) -> String {
    let current = if active { " aria-current=\"true\"" } else { "" };
    let num = count.map_or_else(String::new, |count| {
        format!("<span class=\"count\">{count}</span>")
    });
    format!(
        "<a class=\"seg-item\" href=\"{}\"{current}>{}{num}</a>",
        esc(href),
        esc(label)
    )
}

/// One source filter chip.
fn chip(label: &str, href: &str, active: bool, count: Option<usize>) -> String {
    let current = if active { " aria-current=\"true\"" } else { "" };
    let class = if active { "chip chip-active" } else { "chip" };
    let num = count.map_or_else(String::new, |count| {
        format!("<span class=\"count\">{count}</span>")
    });
    format!(
        "<a class=\"{class}\" href=\"{}\"{current}>{}{num}</a>",
        esc(href),
        esc(label)
    )
}

/// Prev/next pager for the review list, preserving the active filters.
fn pagination_bar(page: &Value, source: &str, status: &str, q: &str, sort: &str) -> String {
    let pages = number(page, "pages").max(1);
    if pages <= 1 {
        return String::new();
    }
    let per_page = number(page, "per_page");
    let total = number(page, "total");
    let current = number(page, "page").max(1);
    let first = current.saturating_sub(1) * per_page + 1;
    let last = (current * per_page).min(total);
    let mut nav: Vec<String> = Vec::with_capacity(3);
    if flag(page, "has_prev") {
        nav.push(format!(
            "<a class=\"btn btn-sm\" href=\"{}\">← Newer</a>",
            esc(&review_query(
                source,
                status,
                q,
                sort,
                current - 1,
                per_page
            ))
        ));
    }
    nav.push(format!(
        "<span class=\"pill\">Page {current} / {pages}</span>"
    ));
    if flag(page, "has_next") {
        nav.push(format!(
            "<a class=\"btn btn-sm\" href=\"{}\">Older →</a>",
            esc(&review_query(
                source,
                status,
                q,
                sort,
                current + 1,
                per_page
            ))
        ));
    }
    format!(
        "<div class=\"pager\"><span>Showing {first}–{last} / {total}</span><span class=\"cmdbar\">{}</span></div>",
        nav.concat()
    )
}

/// A non-negative integer field of a pager object.
fn number(page: &Value, key: &str) -> usize {
    page.get(key)
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0)
}

/// A boolean field of a pager object.
fn flag(page: &Value, key: &str) -> bool {
    page.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// The filter choices for the review list.
struct FilterBar<'a> {
    sources: &'a [(String, usize)],
    statuses: &'a [(String, usize)],
    selected_source: &'a str,
    selected_status: &'a str,
    source_total: usize,
    status_total: usize,
    q: &'a str,
    sort: &'a str,
}

/// Status as a segmented control, source as chips (plain links, no JS).
fn filter_bar(filters: &FilterBar<'_>) -> String {
    if filters.sources.is_empty() && filters.statuses.is_empty() {
        return String::new();
    }
    let mut rows: Vec<String> = Vec::with_capacity(2);
    if !filters.statuses.is_empty() {
        let mut segs = vec![segment(
            "All",
            &review_query(filters.selected_source, "", filters.q, filters.sort, 0, 0),
            filters.selected_status.is_empty(),
            Some(filters.status_total),
        )];
        segs.extend(filters.statuses.iter().map(|(state, count)| {
            let label = STATE_LABELS
                .iter()
                .find(|(key, _)| key == state)
                .map_or(state.as_str(), |(_, label)| label);
            segment(
                label,
                &review_query(
                    filters.selected_source,
                    state,
                    filters.q,
                    filters.sort,
                    0,
                    0,
                ),
                state == filters.selected_status,
                Some(*count),
            )
        }));
        rows.push(format!(
            "<div class=\"filter-row\"><span class=\"filter-label\">Status</span><span class=\"seg\">{}</span></div>",
            segs.concat()
        ));
    }
    if !filters.sources.is_empty() {
        let mut chips = vec![chip(
            "All",
            &review_query("", filters.selected_status, filters.q, filters.sort, 0, 0),
            filters.selected_source.is_empty(),
            Some(filters.source_total),
        )];
        chips.extend(filters.sources.iter().map(|(name, count)| {
            chip(
                name,
                &review_query(name, filters.selected_status, filters.q, filters.sort, 0, 0),
                name == filters.selected_source,
                Some(*count),
            )
        }));
        rows.push(format!(
            "<div class=\"filter-row\"><span class=\"filter-label\">Source</span>{}</div>",
            chips.concat()
        ));
    }
    format!("<div class=\"filters\">{}</div>", rows.concat())
}

/// Search + sort as a plain GET form, so it works without JS.
fn search_form(
    selected_source: &str,
    selected_status: &str,
    q: &str,
    sort: &str,
    per_page: usize,
) -> String {
    let mut hidden = String::new();
    for (name, value) in [("source", selected_source), ("status", selected_status)] {
        if !value.is_empty() {
            let _ = write!(
                hidden,
                "<input type=\"hidden\" name=\"{name}\" value=\"{}\">",
                esc(value)
            );
        }
    }
    if per_page > 0 {
        let _ = write!(
            hidden,
            "<input type=\"hidden\" name=\"per_page\" value=\"{per_page}\">"
        );
    }
    let options = SORTS.iter().fold(String::new(), |mut out, (value, label)| {
        let selected = if *value == effective_sort(sort) {
            " selected"
        } else {
            ""
        };
        let _ = write!(
            out,
            "<option value=\"{}\"{selected}>{}</option>",
            esc(value),
            esc(label)
        );
        out
    });
    format!(
        "<form class=\"search-form\" method=\"get\" action=\"/review\">{hidden}<span class=\"field-inline\"><label class=\"filter-label\" for=\"q\">Search</label><input type=\"search\" id=\"q\" name=\"q\" value=\"{}\" placeholder=\"Title, excerpt, or caption…\"></span><span class=\"field-inline\"><label class=\"filter-label\" for=\"sort\">Sort</label><select id=\"sort\" name=\"sort\">{options}</select></span><button type=\"submit\" class=\"btn btn-sm\">Apply</button></form>",
        esc(q)
    )
}

/// The sort an empty option means (`newest`).
fn effective_sort(sort: &str) -> &str {
    if sort.is_empty() { "newest" } else { sort }
}

/// Render the review queue list.
#[must_use]
pub fn render_drafts(drafts: &[Draft], config: &Config, options: &DraftListOptions) -> String {
    // The struct's zero defaults mean "unset" here: a filtered-empty page has
    // both `matched == 0` and no rows, so treating 0 as unset cannot change the
    // rendered count.
    let matched = if options.matched == 0 {
        drafts.len()
    } else {
        options.matched
    };
    let total = if options.total == 0 {
        matched
    } else {
        options.total
    };
    let source_total = options.source_total.unwrap_or(total);
    let status_total = options.status_total.unwrap_or(total);
    let page = options.page.as_ref();
    let per_page = page.map_or(0, |page| number(page, "per_page"));
    let filtered = total != matched || !options.q.is_empty();
    let count_text = if filtered {
        format!("{matched} of {total} open draft(s)")
    } else {
        format!("{matched} open draft(s)")
    };
    let header = format!(
        "<header><div><h1>Review queue</h1><div class=\"sub\">{count_text} · generated {}</div></div><div class=\"cmdbar\"><form method=\"post\" action=\"/scan\"><button type=\"submit\" class=\"btn-primary\">Scan sources now</button></form></div></header>",
        esc(&crate::stamp(Local::now()))
    );
    let toolbar = search_form(
        &options.selected_source,
        &options.selected_status,
        &options.q,
        &options.sort,
        per_page,
    );
    let filters = filter_bar(&FilterBar {
        sources: &options.sources,
        statuses: &options.statuses,
        selected_source: &options.selected_source,
        selected_status: &options.selected_status,
        source_total,
        status_total,
        q: &options.q,
        sort: &options.sort,
    });
    let pager = page.map_or_else(String::new, |page| {
        pagination_bar(
            page,
            &options.selected_source,
            &options.selected_status,
            &options.q,
            &options.sort,
        )
    });

    let body = if drafts.is_empty() {
        if filtered {
            "<div class=\"panel-body\"><p class=\"muted\">No drafts match this filter. <a href=\"/review\">Clear filters</a>.</p></div>".to_string()
        } else {
            "<div class=\"panel-body\"><p class=\"muted\">No open drafts. Click <strong>Scan sources now</strong> (or wait for the scheduled scan).</p></div>".to_string()
        }
    } else {
        let rows = drafts
            .iter()
            .map(|draft| draft_card(draft, config))
            .collect::<String>();
        format!("<div class=\"qlist\">{rows}</div>")
    };

    let queue = format!(
        "<section class=\"panel\"><div class=\"panel-head\"><span class=\"label\">Queue</span>{pager}</div>{body}</section>"
    );
    ui::layout(
        "Social Content Factory — review",
        &(header + &toolbar + &filters + &queue),
        "review",
        &options.message,
        options.private,
        "info",
    )
}

/// The advisory AI-tell warnings on a caption (empty when clean).
///
/// Lint is advice, never a gate: it never blocks an approval or a post, so it
/// renders as a warning notice above the caption the reviewer is about to edit.
fn lint_notice(draft: &Draft) -> String {
    if draft.lint.is_empty() {
        return String::new();
    }
    let items = draft.lint.iter().fold(String::new(), |mut out, warning| {
        let _ = write!(out, "<li>{}</li>", esc(&warning.message));
        out
    });
    format!(
        "<div class=\"notice notice-warn\"><strong>AI tells to check</strong><ul class=\"lint-list\">{items}</ul></div>"
    )
}

/// The draft's position in the pipeline: `extracted` -> `ai_draft` -> `approved` -> `posted`.
fn stepper(draft: &Draft) -> String {
    let current = PIPELINE_STEPS
        .iter()
        .position(|(key, _)| *key == draft.state.as_str())
        .map_or(-1, |index| i64::try_from(index).unwrap_or(0));
    let posted = draft.posted_destinations();
    let post_id = draft.post_id();
    let rows = PIPELINE_STEPS.iter().enumerate().fold(
        String::new(),
        |mut out, (index, (key, label))| {
            let index = i64::try_from(index).unwrap_or(0);
            let (class, mark, mut note) = match index.cmp(&current) {
                std::cmp::Ordering::Less => ("step is-done", "✓", "done".to_string()),
                std::cmp::Ordering::Equal => ("step is-now", "●", "now".to_string()),
                std::cmp::Ordering::Greater => ("step", "·", "not yet".to_string()),
            };
            if *key == "extracted" && !draft.source.is_empty() {
                note = format!("queued from {}", draft.source);
            } else if *key == "ai_draft" && draft.state == State::AiDraft {
                note = "caption written · waiting on you".to_string();
            } else if *key == "posted" && !post_id.is_empty() {
                if posted.iter().any(|name| name == "facebook") {
                    note =
                        if draft.permalink().is_empty() { post_id.clone() } else { draft.permalink() };
                } else {
                    // The primary post is LinkedIn, whose URL is a read-back
                    // guess — don't present it as the post's link.
                    note = "posted".to_string();
                }
            }
            let _ = write!(
                out,
                "<div class=\"{class}\"><span class=\"step-dot\" aria-hidden=\"true\">{mark}</span><span class=\"step-name\">{}<span class=\"small\">{}</span></span></div>",
                esc(label),
                esc(&note)
            );
            out
        },
    );
    format!("<div class=\"stepper\">{rows}</div>")
}

/// Render one draft: the post it will create, its source, and the actions.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn render_draft(draft: &Draft, config: &Config, options: &DraftOptions) -> String {
    let fallback = if draft.title.is_empty() {
        &draft.id
    } else {
        &draft.title
    };
    let title = esc(&display_title(&draft.caption, fallback));
    let dest_names = if draft.destinations.is_empty() {
        vec!["facebook".to_string()]
    } else {
        draft.destinations.clone()
    };
    let dest_text = labels_for(&dest_names).join(", ");
    let mut meta_bits = vec![ui::badge(draft.state.as_str())];
    if !draft.source.is_empty() {
        meta_bits.push(format!(
            "<span class=\"badge badge-source\">{}</span>",
            esc(&draft.source)
        ));
    }
    if !draft.published.is_empty() {
        // Sources date items several ways (RFC 822, ISO 8601); show it the same
        // way the list rows do rather than leaking the raw string.
        meta_bits.push(format!(
            "<span>published {}</span>",
            esc(&ui::fmt_when(&draft.published))
        ));
    }
    let next_link = options
        .next_id
        .as_ref()
        .map_or_else(String::new, |next_id| {
            format!(
                "<a class=\"next\" href=\"/review/{}\">Next draft →</a>",
                esc(next_id)
            )
        });
    let header = format!(
        "<header><div><a class=\"crumbs\" href=\"/review\">← Review queue</a><h1>{title}</h1><div class=\"head-meta\">{}{next_link}</div></div></header>",
        meta_bits.concat()
    );

    let hero = if !draft.video.is_empty() {
        format!(
            "<figure class=\"hero\"><video src=\"{}\" controls preload=\"metadata\"></video></figure>",
            esc(&src(config, &draft.video))
        )
    } else if !draft.image.is_empty() {
        let alt = if draft.title.is_empty() {
            "Post image"
        } else {
            &draft.title
        };
        format!(
            "<figure class=\"hero\"><img src=\"{}\" alt=\"{}\" loading=\"lazy\"></figure>",
            esc(&src(config, &draft.image)),
            esc(alt)
        )
    } else {
        String::new()
    };

    // Images are the source post's own cover or a drawn plate —
    // nothing is generated in the background anymore.
    let image_note = if !draft.video.is_empty() {
        format!(
            "<p class=\"muted\">Video attached — this post publishes as a {}, on Facebook only.</p>",
            draft.video_mode.label()
        )
    } else if draft.image.is_empty() {
        "<p class=\"muted\">No image yet — the post will publish without one.</p>".to_string()
    } else if options.image_generated {
        "<p class=\"muted\">A drawn plate, not the source post’s own — “Restore source image” below puts the original back.</p>".to_string()
    } else {
        String::new()
    };

    let caption = esc(&draft.caption);
    let tags = esc(&draft.hashtags.join(" "));
    let action = esc(&format!("/review/{}", draft.id));
    // The source link rides the post itself (never a comment), so the operator
    // does not have to write a "link in the comment" CTA — and the count above
    // includes the line the pipeline adds.
    let link_hint = if draft.url.is_empty() {
        String::new()
    } else {
        "<div class=\"field-hint\">The source link is posted for you as the closing line “Bài gốc: …” — a closing “đọc bài gốc ở comment” line is replaced by it.</div>".to_string()
    };

    // Where this post goes. One checkbox chip per known destination, submitted
    // with whichever button is pressed, so the picker saves alongside the
    // caption — and the action bar then carries one Post button per pending
    // platform, so Facebook and LinkedIn are separate sends rather than one
    // glued action.
    let mut known: Vec<&str> = DESTINATIONS.to_vec();
    if !draft.video.is_empty() {
        // A video post is Facebook only: only platforms that can take a video
        // are offered, so LinkedIn can never be ticked onto a video draft.
        known.retain(|name| VIDEO_DESTINATIONS.contains(name));
    }
    let selected: Vec<String> = draft
        .destinations
        .iter()
        .filter(|name| known.contains(&name.as_str()))
        .cloned()
        .collect();
    let posted = draft.posted_destinations();
    let dest_picker = if known.len() > 1 {
        let boxes = known.iter().fold(String::new(), |mut out, name| {
            let state = if posted.iter().any(|posted| posted == name) {
                "<span class=\"count\">· posted</span>"
            } else if selected.iter().any(|selected| selected == name) {
                "<span class=\"count\">· pending</span>"
            } else {
                ""
            };
            let checked = if selected.iter().any(|selected| selected == name) {
                " checked"
            } else {
                ""
            };
            let _ = write!(
                out,
                "<label class=\"chip\"><input type=\"checkbox\" name=\"destinations\" value=\"{}\"{checked}>{}{state}</label>",
                esc(name),
                esc(&label_for(name))
            );
            out
        });
        let mut hints =
            vec!["Every ticked platform posts separately, with its own button below.".to_string()];
        if !draft.video.is_empty() {
            hints.push("Video posts are Facebook only.".to_string());
        }
        if selected.iter().any(|name| name == "linkedin") && options.private {
            hints.push(
                "Private mode does not apply to LinkedIn — it still posts publicly.".to_string(),
            );
        }
        format!(
            "<div class=\"field\"><span class=\"field-label\">Destinations</span><div class=\"cmdbar\">{boxes}</div><input type=\"hidden\" name=\"destinations_field\" value=\"1\"><div class=\"field-hint\">{}</div></div>",
            hints.join(" ")
        )
    } else {
        String::new()
    };

    // The placement of an attached clip: the page feed or the Reels tab. Reach
    // differs by placement, so it is a content choice, saved with the caption
    // like the destination chips. A radio group always submits one value.
    let video_picker = if draft.video.is_empty() {
        String::new()
    } else {
        let mode = draft.video_mode;
        let boxes = [(VideoMode::Post, "Video post"), (VideoMode::Reel, "Reel")]
            .iter()
            .fold(String::new(), |mut out, (value, label)| {
                let checked = if *value == mode { " checked" } else { "" };
                let _ = write!(
                    out,
                    "<label class=\"chip\"><input type=\"radio\" name=\"video_mode\" value=\"{}\"{checked}>{label}</label>",
                    value.as_str()
                );
                out
            });
        format!(
            "<div class=\"field\"><span class=\"field-label\">Publish video as</span><div class=\"cmdbar\">{boxes}</div><div class=\"field-hint\">A Reel lives in the Reels tab; a video post sits in the page feed. Reach differs, so pick what this clip was made for.</div></div>"
        )
    };

    // The character count is the posted text (caption, source link, hashtags),
    // shown against the tightest cap among the draft's destinations and against
    // the writing budget from `publish.caption_max_chars`. The count syncs live
    // in the script below; `data-extra` carries what the server appends beyond
    // the caption so the live count matches the saved one.
    let tags_text = draft
        .hashtags
        .iter()
        .filter(|tag| !tag.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    let post_text = draft.post_text();
    let body_text = draft.body();
    let tag_extra = if tags_text.is_empty() {
        0
    } else {
        2 + tags_text.chars().count()
    };
    let extra = i64::try_from(post_text.chars().count()).unwrap_or(i64::MAX)
        - i64::try_from(body_text.chars().count()).unwrap_or(0)
        - i64::try_from(tag_extra).unwrap_or(0);
    let mut limit_name: Option<&str> = None;
    let mut limit_cap = 0;
    for name in &selected {
        let cap = text_limit(name);
        if cap > 0 && (limit_name.is_none() || cap < limit_cap) {
            limit_name = Some(name);
            limit_cap = cap;
        }
    }
    let target = config.publish.caption_max_chars;
    let count_label = if draft.url.is_empty() {
        "caption + hashtags"
    } else {
        "caption + link + hashtags"
    };
    let mut parts = vec![count_label.to_string()];
    if limit_cap > 0 {
        if let Some(name) = limit_name {
            parts.push(format!("{} max", esc(&label_for(name))));
        }
    }
    if target > 0 {
        parts.push(format!("target {target}"));
    }
    let count_tail = if limit_cap > 0 {
        format!("/ {limit_cap} characters posted ({})", parts.join(" · "))
    } else {
        format!("characters posted ({})", parts.join(" · "))
    };
    let length = post_text.chars().count();
    let pills = if limit_cap > 0 && length > limit_cap {
        let name = limit_name.map_or_else(String::new, label_for);
        format!(
            "<span class=\"pill\"><span class=\"dot dot-danger\"></span>{} over {}'s {limit_cap} limit</span>",
            length - limit_cap,
            esc(&name)
        )
    } else if target > 0 && length > target {
        format!(
            "<span class=\"pill\"><span class=\"dot dot-warn\"></span>{} over the {target} target</span>",
            length - target
        )
    } else {
        String::new()
    };

    let form = format!(
        "<form id=\"publish-form\" class=\"form-block\" method=\"post\" action=\"{action}/publish\" data-private=\"{}\"><div class=\"field\"><label for=\"caption\">Caption · Vietnamese</label><textarea id=\"caption\" name=\"caption\" lang=\"vi\">{caption}</textarea><div class=\"countbar\"><span id=\"caption-count\" data-extra=\"{extra}\">{length}</span>{count_tail}{pills}</div>{link_hint}</div><div class=\"field\"><label for=\"hashtags\">Hashtags</label><input type=\"text\" id=\"hashtags\" name=\"hashtags\" value=\"{tags}\"><div class=\"field-hint\">Appended to the caption when posted. Space or comma separated.</div></div>{video_picker}{dest_picker}</form>",
        if options.private { "true" } else { "false" }
    );

    // The current image is a diagram, so the source post's own picture is
    // still available (stored on the draft, or read back from the source page).
    // Its own form: restoring the image must not save or post the caption edits.
    let restore_button = if options.image_generated && draft.video.is_empty() {
        format!(
            "<form id=\"restore-image-form\" method=\"post\" action=\"{action}/restore-image\"><button type=\"submit\" class=\"btn btn-quiet\">Restore source image</button></form>"
        )
    } else {
        String::new()
    };
    // Timed posting: a human approves here, the serve scheduler posts later.
    // The button submits the caption form too, so edits are saved with the
    // approval instead of being silently dropped. Only an ai_draft can approve.
    let when = if options.next_post.is_empty() {
        "the next slot".to_string()
    } else {
        format!("the next slot ({})", options.next_post)
    };
    let approve_button = if options.scheduling && draft.state == State::AiDraft {
        "<button type=\"submit\" form=\"publish-form\" name=\"approve\" value=\"1\" class=\"btn\">Approve &amp; schedule</button>".to_string()
    } else {
        String::new()
    };

    // Approval is reversible until the post goes out: a queued draft can be
    // pulled back to ai_draft, so the poster skips it while it stays on /review
    // for another pass. Its own form (like Reject): unapproving is a state
    // change, not a commit of the compose fields.
    let unapprove_button = if draft.state == State::Approved {
        format!(
            "<form id=\"unapprove-form\" method=\"post\" action=\"{action}/unapprove\"><button type=\"submit\" class=\"btn btn-quiet\">Unapprove</button></form>"
        )
    } else {
        String::new()
    };

    let tool_groups = if restore_button.is_empty() {
        String::new()
    } else {
        format!(
            "<div class=\"toolgroup\" role=\"group\" aria-label=\"Image tools\"><span class=\"toolgroup-label\">Image</span><div class=\"cmdbar\">{restore_button}</div></div>"
        )
    };

    let masthead = leading_masthead(&draft.caption);
    let masthead_pill = if masthead.is_empty() {
        "<span class=\"pill\"><span class=\"dot dot-warn\"></span>no masthead on line 1</span>"
            .to_string()
    } else {
        format!("<span class=\"pill\">{}</span>", esc(&masthead))
    };
    let compose = format!(
        "<section class=\"panel\"><div class=\"panel-head\"><span class=\"label\">Compose</span>{masthead_pill}</div><div class=\"composer\">{}{image_note}{form}{tool_groups}</div></section>",
        lint_notice(draft)
    );

    let preview_media = if !draft.video.is_empty() {
        format!(
            "<video class=\"media\" src=\"{}\" controls preload=\"metadata\"></video>",
            esc(&src(config, &draft.video))
        )
    } else if !draft.image.is_empty() {
        format!(
            "<img class=\"media\" src=\"{}\" alt=\"\" loading=\"lazy\">",
            esc(&src(config, &draft.image))
        )
    } else {
        String::new()
    };
    // One preview: exactly what posts. Both destinations receive the same text
    // and (when there is one) the same image, so no per-platform preview.
    let preview = format!(
        "<section class=\"panel\"><div class=\"panel-head\"><span class=\"label\">Preview</span><span class=\"pill\">exactly what posts</span></div><div class=\"panel-body\"><div class=\"post-preview\"><div class=\"head\"><span class=\"avatar\" aria-hidden=\"true\">A</span><span class=\"meta\"><span class=\"name\">{}</span><span class=\"when\">Just now · 🌐</span></span></div><div class=\"body\" id=\"preview-body\" lang=\"vi\">{caption}</div><div class=\"tags\" id=\"preview-tags\">{tags}</div>{preview_media}</div><p class=\"field-hint\">The feed shows roughly the first two lines before “See more”.</p></div></section>",
        esc(BRAND_EYEBROW)
    );

    // One button per platform still to receive this draft. A single send (the
    // only target, or the last gap left) keeps the plain Post publicly label;
    // with two pending the operator picks the platform, so each is its own send.
    let pending: Vec<String> = {
        let targets: Vec<String> = if draft.destinations.is_empty() {
            known
                .iter()
                .take(1)
                .map(|name| (*name).to_string())
                .collect()
        } else {
            draft.destinations.clone()
        };
        targets
            .into_iter()
            .filter(|name| !posted.iter().any(|posted| posted == name))
            .collect()
    };
    let several = pending.len() > 1;
    let post_buttons = if pending.is_empty() {
        "<span class=\"hint\">Already posted to every destination.</span>".to_string()
    } else {
        pending.iter().enumerate().fold(
            String::new(),
            |mut out, (index, name)| {
                let label = label_for(name);
                let text = if several {
                    format!("Post to {label}")
                } else if options.private {
                    "Publish privately".to_string()
                } else {
                    "Post publicly".to_string()
                };
                let class = if index == 0 { "btn-primary" } else { "btn" };
                let _ = write!(
                    out,
                    "<button type=\"submit\" form=\"publish-form\" class=\"{class}\" name=\"destination\" value=\"{}\" data-dest=\"{}\">{}</button>",
                    esc(name),
                    esc(&label),
                    esc(&text)
                );
                out
            },
        )
    };
    let pending_text = labels_for(&pending).join(", ");
    let target_text = if options.private {
        "Private mode: posted unpublished, visible to page admins only.".to_string()
    } else if several {
        format!("This publishes to {pending_text} — one platform per button.")
    } else {
        let target = if pending_text.is_empty() {
            dest_text.clone()
        } else {
            pending_text
        };
        format!("This publishes to {target}.")
    };
    // The bar carries only the terminal actions — post, approve, save, reject.
    // The compose-local tools (image) are grouped up in the Compose panel, under
    // the fields they act on.
    let action_bar = format!(
        "<div class=\"action-bar\">{post_buttons}{approve_button}{unapprove_button}<button type=\"submit\" form=\"publish-form\" formaction=\"{action}/save\" name=\"save\" value=\"1\" class=\"btn btn-quiet\">Save</button><span class=\"hint\">{}</span><span class=\"spacer\"></span><form id=\"reject-form\" method=\"post\" action=\"{action}/reject\"><button type=\"submit\" class=\"btn btn-danger\">Reject</button></form></div>",
        esc(&target_text)
    );

    let schedule_note = if options.scheduling && draft.state == State::Approved {
        let tail = "Use Post now to send it immediately; Unapprove pulls it from the queue.";
        if options.posting_paused {
            format!(
                "<p class=\"field-hint\">Approved — posting is paused, so it waits until you resume. {tail}</p>"
            )
        } else {
            format!(
                "<p class=\"field-hint\">Approved — waiting for {}. {tail}</p>",
                esc(&when)
            )
        }
    } else if options.scheduling && draft.state == State::AiDraft {
        if options.posting_paused {
            "<p class=\"field-hint\">Approve &amp; schedule queues this; posting is paused, so it sends when you resume. Post now sends it immediately.</p>".to_string()
        } else {
            format!(
                "<p class=\"field-hint\">Approve &amp; schedule queues this for {}; Post now sends it immediately.</p>",
                esc(&when)
            )
        }
    } else {
        String::new()
    };

    let mut posted_lines: Vec<String> = Vec::new();
    for (name, record) in &draft.posts {
        if record.private {
            continue;
        }
        if name == "linkedin" {
            // LinkedIn's URL is a read-back guess, not the post's link.
            posted_lines.push(format!("Already posted to {}.", esc(&label_for(name))));
            continue;
        }
        let link = if record.permalink.is_empty() {
            &record.post_id
        } else {
            &record.permalink
        };
        posted_lines.push(format!(
            "Already posted to {}: {}",
            esc(&label_for(name)),
            esc(link)
        ));
    }
    let posted_lines = if posted_lines.is_empty() {
        String::new()
    } else {
        format!("<p class=\"muted\">{}</p>", posted_lines.join("<br>"))
    };

    let mut rail_parts: Vec<String> = Vec::new();
    rail_parts
        .push("<div class=\"rail-block\"><span class=\"section-label\">Source</span>".to_string());
    if !draft.title.is_empty() {
        rail_parts.push(format!("<p>{}</p>", esc(&draft.title)));
    }
    if !draft.url.is_empty() {
        rail_parts.push(format!(
            "<p><a href=\"{}\">{}</a></p>",
            esc(&draft.url),
            esc(&draft.url)
        ));
    }
    if !draft.topic.is_empty() {
        // An original draft has no source page — only the system/theme the idea
        // was drawn from, so provenance reads "Original idea · <topic>".
        rail_parts.push(format!(
            "<p class=\"muted\">Original idea · {}</p>",
            esc(&draft.topic)
        ));
    }
    if !draft.published.is_empty() {
        rail_parts.push(format!(
            "<p class=\"muted\">Published {}</p>",
            esc(&ui::fmt_when(&draft.published))
        ));
    }
    if !draft.excerpt.is_empty() {
        rail_parts.push(format!("<p class=\"excerpt\">{}</p>", esc(&draft.excerpt)));
    }
    rail_parts.push("</div>".to_string());
    if !draft.commentary.is_empty() {
        rail_parts.push(format!(
            "<div class=\"rail-block\"><span class=\"section-label\">Notes</span><p class=\"notes\">{}</p></div>",
            esc(&draft.commentary)
        ));
    }
    if !draft.cta.is_empty() {
        rail_parts.push(format!(
            "<div class=\"rail-block\"><span class=\"section-label\">CTA · review only, not posted</span><p class=\"excerpt\">{}</p></div>",
            esc(&draft.cta)
        ));
    }
    let rail = format!("<aside class=\"panel\">{}</aside>", rail_parts.concat());

    let pipeline_panel = format!(
        "<section class=\"panel\"><div class=\"panel-head\"><span class=\"label\">Pipeline</span></div><div class=\"panel-body\">{}</div></section>",
        stepper(draft)
    );

    let tail = "<p class=\"muted\">Publishing is human-gated: only the buttons on this page send anything.</p>";

    let body = header
        + "<div class=\"detail\"><div class=\"stack\">"
        + &hero
        + &compose
        + &preview
        + "</div><div class=\"stack\">"
        + &pipeline_panel
        + &rail
        + "</div></div>"
        + &schedule_note
        + &posted_lines
        + &action_bar
        + tail
        + &DETAIL_SCRIPT.replace("__DEST__", &dest_text);
    let kind = if options.message_kind.is_empty() {
        "info"
    } else {
        &options.message_kind
    };
    ui::layout(
        &format!("Social Content Factory — {}", draft.id),
        &body,
        "review",
        &options.message,
        options.private,
        kind,
    )
}

/// A tiny standalone notice page (used for errors / not-found).
#[must_use]
pub fn render_message(title: &str, message: &str, back: &str, back_label: &str) -> String {
    let body = format!(
        "<h1>{}</h1>\n<p>{}</p>\n<p><a class=\"btn\" href=\"{}\">{}</a></p>",
        esc(title),
        esc(message),
        esc(back),
        esc(back_label)
    );
    ui::layout(title, &body, "", "", false, "info")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use social_bot_domain::drafts::{LintWarning, PostRecord, VideoMode};

    use super::*;

    /// A config with the soft writing target off, which is what the Python
    /// tests meant by passing no config at all.
    fn config() -> Config {
        let mut config = Config::default();
        config.publish.caption_max_chars = 0;
        config
    }

    fn list_options() -> DraftListOptions {
        DraftListOptions::default()
    }

    fn detail_options() -> DraftOptions {
        DraftOptions::default()
    }

    fn draft(id: &str) -> Draft {
        Draft {
            id: id.to_string(),
            ..Draft::default()
        }
    }

    fn record(post_id: &str, permalink: &str) -> PostRecord {
        PostRecord {
            post_id: post_id.to_string(),
            permalink: permalink.to_string(),
            posted_at: "now".to_string(),
            ..PostRecord::default()
        }
    }

    /// The pager metadata `draft_pipeline.paginate` returns.
    fn page_info(total: usize, page: usize, per_page: usize) -> Value {
        let pages = total.div_ceil(per_page).max(1);
        let current = page.max(1).min(pages);
        serde_json::json!({
            "page": current,
            "per_page": per_page,
            "total": total,
            "pages": pages,
            "has_prev": current > 1,
            "has_next": current < pages,
        })
    }

    fn window(total: usize, page: usize, per_page: usize) -> Vec<Draft> {
        let start = (page.max(1) - 1) * per_page;
        (start..(start + per_page).min(total))
            .map(|index| Draft {
                title: format!("T{index}"),
                ..draft(&format!("d{index}"))
            })
            .collect()
    }

    // --- TestRenderDraftsHtml -------------------------------------------------

    #[test]
    fn lists_drafts() {
        let draft = Draft {
            id: "post-one".to_string(),
            title: "Hello & <b>world</b>".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        assert!(out.contains("/review/post-one"));
        assert!(out.contains("Hello &amp; &lt;b&gt;world&lt;/b&gt;"));
        assert!(out.contains("1 open draft(s)"));
    }

    #[test]
    fn empty() {
        let out = render_drafts(&[], &config(), &list_options());
        assert!(out.contains("No open drafts"));
        assert!(out.trim_start().starts_with("<!doctype html>"));
    }

    #[test]
    fn row_is_titled_by_the_caption_hook() {
        let draft = Draft {
            id: "p".to_string(),
            title: "Source headline".to_string(),
            caption: "[Học cùng Atento]\n\nCâu hook mở bài\n\nPhần thân.".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        assert!(
            out.contains("class=\"qtitle\">Câu hook mở bài</span>"),
            "{out}"
        );
        assert!(!out.contains("Source headline"));
        assert!(out.contains("<span class=\"pill\">[Học cùng Atento]</span>"));
    }

    #[test]
    fn row_falls_back_to_the_source_title_when_unwritten() {
        let draft = Draft {
            id: "p".to_string(),
            title: "Source headline".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        assert!(out.contains("class=\"qtitle\">Source headline</span>"));
    }

    #[test]
    fn has_scan_button() {
        let out = render_drafts(&[], &config(), &list_options());
        assert!(out.contains("action=\"/scan\""));
        assert!(out.contains("Scan sources now"));
    }

    #[test]
    fn message_notice_is_escaped() {
        let options = DraftListOptions {
            message: "<b>Scan started</b>".to_string(),
            ..list_options()
        };
        let out = render_drafts(&[], &config(), &options);
        assert!(out.contains("&lt;b&gt;Scan started&lt;/b&gt;"));
    }

    #[test]
    fn private_mode_notice() {
        let options = DraftListOptions {
            private: true,
            ..list_options()
        };
        let out = render_drafts(&[], &config(), &options);
        assert!(out.contains("Private mode") && out.contains("unpublished"));
    }

    #[test]
    fn no_private_notice_by_default() {
        let out = render_drafts(&[], &config(), &list_options());
        assert!(!out.contains("Private mode"));
    }

    // --- TestReviewFilters ----------------------------------------------------

    #[test]
    fn card_shows_source_and_dates() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            source: "atento-blog".to_string(),
            created_at: "2026-09-10T07:28:25+00:00".to_string(),
            published: "2026-08-17T11:15:38Z".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        assert!(out.contains("atento-blog"));
        assert!(out.contains("<time") && out.contains("published 2026-08-17"));
    }

    #[test]
    fn card_falls_back_to_queue_time_when_undated() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            created_at: "2026-09-10T07:28:25+00:00".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        assert!(out.contains("queued 2026-09-10"));
        assert!(!out.contains("published"));
    }

    #[test]
    fn rfc822_source_date_is_formatted() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            published: "Sun, 16 Aug 2026 00:00:00 GMT".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        // Formatted locally, so only the month is stable across timezones.
        assert!(out.contains("published 2026-08-"));
        // The machine-readable attribute must be ISO 8601, never raw RFC 822.
        assert!(out.contains("datetime=\"2026-08-16T00:00:00+00:00\""));
        assert!(!out.contains("GMT"));
    }

    #[test]
    fn unparseable_date_uses_a_span_not_a_time() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            published: "sometime".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        assert!(out.contains("<span>published sometime</span>"));
    }

    #[test]
    fn unparseable_date_is_shown_verbatim() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            published: "sometime last week".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        assert!(out.contains("published sometime last week"));
    }

    #[test]
    fn filter_chips_show_counts_and_filtered_total() {
        let options = DraftListOptions {
            sources: vec![
                ("atento-blog".to_string(), 3),
                ("seangoedecke".to_string(), 9),
            ],
            statuses: vec![("extracted".to_string(), 4), ("ai_draft".to_string(), 8)],
            total: 12,
            ..list_options()
        };
        let draft = Draft {
            id: "p".to_string(),
            state: State::AiDraft,
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &options);
        assert!(out.contains("class=\"filter-row\""));
        assert!(out.contains("Extracted") && out.contains("AI draft"));
        assert!(out.contains("seangoedecke"));
        assert!(out.contains("1 of 12 open draft(s)"));
    }

    #[test]
    fn selected_filters_are_marked_and_linked() {
        let options = DraftListOptions {
            sources: vec![
                ("atento-blog".to_string(), 3),
                ("seangoedecke".to_string(), 9),
            ],
            statuses: vec![("extracted".to_string(), 4), ("ai_draft".to_string(), 8)],
            selected_source: "atento-blog".to_string(),
            selected_status: "ai_draft".to_string(),
            total: 12,
            ..list_options()
        };
        let draft = Draft {
            id: "p".to_string(),
            state: State::AiDraft,
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &options);
        assert!(out.contains("aria-current=\"true\""));
        assert!(out.contains("/review?source=atento-blog&amp;status=ai_draft"));
    }

    #[test]
    fn no_filter_bar_without_choices() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        assert!(!out.contains("class=\"filters\""));
    }

    #[test]
    fn active_chip_survives_a_zero_count() {
        let options = DraftListOptions {
            sources: vec![
                ("atento-blog".to_string(), 0),
                ("seangoedecke".to_string(), 12),
            ],
            statuses: vec![("extracted".to_string(), 0), ("ai_draft".to_string(), 12)],
            selected_source: "atento-blog".to_string(),
            selected_status: "extracted".to_string(),
            total: 12,
            source_total: Some(0),
            status_total: Some(12),
            ..list_options()
        };
        let out = render_drafts(&[], &config(), &options);
        assert!(out.contains("No drafts match this filter"));
        assert!(out.contains("/review?source=atento-blog&amp;status=extracted"));
    }

    #[test]
    fn filtered_empty_state_offers_a_clear_link() {
        let options = DraftListOptions {
            total: 5,
            sources: vec![("a".to_string(), 5)],
            selected_source: "zzz".to_string(),
            ..list_options()
        };
        let out = render_drafts(&[], &config(), &options);
        assert!(out.contains("No drafts match this filter"));
        assert!(out.contains("href=\"/review\""));
    }

    // --- TestReviewPagination -------------------------------------------------

    #[test]
    fn no_pager_on_a_single_page() {
        let drafts = window(3, 1, 10);
        let options = DraftListOptions {
            page: Some(page_info(3, 1, 10)),
            ..list_options()
        };
        let out = render_drafts(&drafts, &config(), &options);
        assert!(!out.contains("Page 1 /"));
    }

    #[test]
    fn first_page_links_forward_preserving_filters() {
        let drafts = window(5, 1, 2);
        let options = DraftListOptions {
            page: Some(page_info(5, 1, 2)),
            sources: vec![("a".to_string(), 5)],
            statuses: vec![("extracted".to_string(), 5)],
            selected_source: "a".to_string(),
            selected_status: "extracted".to_string(),
            total: 5,
            ..list_options()
        };
        let out = render_drafts(&drafts, &config(), &options);
        assert!(out.contains("Page 1 / 3"));
        assert!(out.contains("source=a&amp;status=extracted&amp;page=2&amp;per_page=2"));
        assert!(!out.contains("← Newer"));
    }

    #[test]
    fn later_page_links_back_and_not_forward() {
        let drafts = window(5, 3, 2);
        let options = DraftListOptions {
            page: Some(page_info(5, 3, 2)),
            total: 5,
            ..list_options()
        };
        let out = render_drafts(&drafts, &config(), &options);
        assert!(out.contains("Page 3 / 3"));
        assert!(out.contains("← Newer"));
        assert!(!out.contains("Older →"));
    }

    #[test]
    fn header_counts_matches_not_the_page_size() {
        let drafts = window(5, 1, 2);
        let options = DraftListOptions {
            page: Some(page_info(5, 1, 2)),
            total: 5,
            matched: 5,
            ..list_options()
        };
        let out = render_drafts(&drafts, &config(), &options);
        assert!(out.contains("5 open draft(s)"));
        assert!(!out.contains("2 of 5"));
    }

    #[test]
    fn header_shows_filtered_matches_with_paging() {
        let drafts = window(5, 1, 2);
        let options = DraftListOptions {
            page: Some(page_info(5, 1, 2)),
            total: 12,
            matched: 5,
            sources: vec![("a".to_string(), 5)],
            selected_source: "a".to_string(),
            ..list_options()
        };
        let out = render_drafts(&drafts, &config(), &options);
        assert!(out.contains("5 of 12 open draft(s)"));
    }

    // --- TestReviewSearch -----------------------------------------------------

    #[test]
    fn search_form_is_a_get_form() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        assert!(out.contains("method=\"get\" action=\"/review\""));
        assert!(out.contains("name=\"q\"") && out.contains("name=\"sort\""));
        assert!(out.contains("Newest first") && out.contains("Oldest first"));
    }

    #[test]
    fn search_form_preserves_the_active_filters() {
        let options = DraftListOptions {
            sources: vec![("a".to_string(), 5)],
            statuses: vec![("ai_draft".to_string(), 5)],
            selected_source: "a".to_string(),
            selected_status: "ai_draft".to_string(),
            q: "kafka".to_string(),
            ..list_options()
        };
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &options);
        assert!(out.contains("<input type=\"hidden\" name=\"source\" value=\"a\">"));
        assert!(out.contains("<input type=\"hidden\" name=\"status\" value=\"ai_draft\">"));
        assert!(out.contains("value=\"kafka\""));
    }

    #[test]
    fn search_term_is_escaped() {
        let options = DraftListOptions {
            q: "\"><script>".to_string(),
            ..list_options()
        };
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &options);
        assert!(!out.contains("<script>"));
    }

    #[test]
    fn search_narrows_the_header_count() {
        let options = DraftListOptions {
            total: 61,
            matched: 2,
            q: "kafka".to_string(),
            ..list_options()
        };
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &options);
        assert!(out.contains("2 of 61 open draft(s)"));
    }

    #[test]
    fn filter_links_keep_the_search() {
        let options = DraftListOptions {
            sources: vec![("a".to_string(), 5)],
            selected_source: "a".to_string(),
            q: "kafka".to_string(),
            ..list_options()
        };
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &options);
        assert!(out.contains("q=kafka"));
    }

    #[test]
    fn selected_sort_is_marked() {
        let options = DraftListOptions {
            sort: "oldest".to_string(),
            ..list_options()
        };
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &options);
        assert!(out.contains("<option value=\"oldest\" selected>"));
        assert!(out.contains("<option value=\"newest\">"));
    }

    // --- TestRenderDraftHtml --------------------------------------------------

    #[test]
    fn has_editable_caption_and_actions() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            url: "https://x/blog/p".to_string(),
            caption: "Body <x>".to_string(),
            state: State::AiDraft,
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("id=\"caption\"") && out.contains("name=\"caption\""));
        assert!(out.contains("lang=\"vi\""));
        assert!(out.contains(">Body &lt;x&gt;</textarea>"));
        assert!(out.contains("/review/p/publish"));
        assert!(out.contains("/review/p/reject"));
    }

    #[test]
    fn image_alt_is_the_title() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            image: "https://img/x.jpg".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("alt=\"T\""));
    }

    #[test]
    fn alt_falls_back_to_the_title_without_a_prompt() {
        let draft = Draft {
            id: "p".to_string(),
            title: "Title".to_string(),
            image: "https://img/x.jpg".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("alt=\"Title\""));
    }

    #[test]
    fn detail_titles_the_hook_and_keeps_the_source_title_in_the_rail() {
        let draft = Draft {
            id: "p".to_string(),
            title: "Source headline".to_string(),
            url: "https://x/blog/p".to_string(),
            caption: "[Học cùng Atento]\n\nCâu hook mở bài\n\nPhần thân.".to_string(),
            state: State::AiDraft,
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("<h1>Câu hook mở bài</h1>"));
        // The source's own title stays visible, as provenance.
        assert!(out.contains("<p>Source headline</p>"));
    }

    #[test]
    fn original_idea_shows_its_topic_in_the_rail() {
        // An original draft has no source URL — only the system/theme it came from.
        let draft = Draft {
            id: "p".to_string(),
            title: "B+ tree trong MySQL".to_string(),
            topic: "MySQL internals".to_string(),
            source: "atento-original".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("Original idea · MySQL internals"));
        assert!(!out.contains("href=\"https://")); // nothing to link
    }

    #[test]
    fn shows_the_composed_post_text() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hello".to_string(),
            hashtags: vec!["#Atento".to_string()],
            state: State::AiDraft,
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("id=\"preview-body\"") && out.contains("id=\"preview-tags\""));
        assert!(out.contains("id=\"caption-count\""));
        assert!(out.contains("#Atento"));
    }

    #[test]
    fn character_count_names_the_linkedin_cap() {
        // LinkedIn caps the posted text at 3000; the count must say so before the
        // send does.
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hello".to_string(),
            url: "https://atento.vn/blog/p".to_string(),
            destinations: vec!["facebook".to_string(), "linkedin".to_string()],
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("characters posted (caption + link + hashtags · LinkedIn max)"));
        assert!(!out.contains("over LinkedIn"));
        let extra = draft.post_text().chars().count() - "Hello".chars().count();
        assert!(out.contains(&format!("data-extra=\"{extra}\"")), "{out}");

        let facebook_only = Draft {
            destinations: vec!["facebook".to_string()],
            ..draft.clone()
        };
        assert!(
            !render_draft(&facebook_only, &config(), &detail_options()).contains("LinkedIn max")
        );
    }

    #[test]
    fn character_count_flags_an_over_limit_body() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "x".repeat(2990),
            url: "https://atento.vn/blog/p".to_string(),
            destinations: vec!["linkedin".to_string()],
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        let over = draft.post_text().chars().count() - 3000;
        assert!(over > 0);
        assert!(out.contains(&format!("{over} over LinkedIn's 3000 limit")));
        // Over the hard cap is a failure, not a nudge: danger, not warn.
        assert!(out.contains("<span class=\"dot dot-danger\"></span>"));
    }

    #[test]
    fn character_count_shows_the_writing_target() {
        // The soft budget from publish.caption_max_chars keeps captions clear of
        // the hard cap; over it is a warning, not a block.
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "x".repeat(1900),
            url: "https://atento.vn/blog/p".to_string(),
            destinations: vec!["linkedin".to_string()],
            ..Draft::default()
        };
        let out = render_draft(&draft, &Config::default(), &detail_options());
        assert!(out.contains("LinkedIn max · target 1800"));
        let over = draft.post_text().chars().count() - 1800;
        assert!(out.contains(&format!("{over} over the 1800 target")));
        assert!(!out.contains("over LinkedIn's 3000 limit"));

        let short = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Ngắn.".to_string(),
            destinations: vec!["linkedin".to_string()],
            url: "https://a/b".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&short, &Config::default(), &detail_options());
        assert!(out.contains("target 1800") && !out.contains("over the 1800 target"));
    }

    #[test]
    fn character_count_has_no_target_without_config() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hello".to_string(),
            destinations: vec!["linkedin".to_string()],
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("characters posted (caption + hashtags · LinkedIn max)"));
        assert!(!out.contains("· target"));
    }

    #[test]
    fn public_action_is_primary_and_labelled() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("class=\"btn-primary\""));
        assert!(out.contains("Post publicly"));
        assert!(out.contains("This publishes to Facebook."));
        assert!(out.contains("data-private=\"false\""));
    }

    #[test]
    fn public_action_lists_multiple_destinations() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            destinations: vec!["facebook".to_string(), "linkedin".to_string()],
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("This publishes to Facebook, LinkedIn — one platform per button."));
        // Each pending platform is its own send, so each gets its own button.
        assert!(out.contains("name=\"destination\" value=\"facebook\""));
        assert!(out.contains("name=\"destination\" value=\"linkedin\""));
        assert!(out.contains("Post to Facebook") && out.contains("Post to LinkedIn"));
    }

    #[test]
    fn destination_picker_checks_the_drafts_targets() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            destinations: vec!["linkedin".to_string()],
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("name=\"destinations\" value=\"linkedin\" checked"));
        assert!(out.contains("name=\"destinations\" value=\"facebook\">"));
        assert!(out.contains("name=\"destinations_field\" value=\"1\""));
    }

    #[test]
    fn a_single_destination_keeps_the_plain_post_button() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            destinations: vec!["facebook".to_string()],
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("name=\"destination\" value=\"facebook\""));
        assert!(out.contains("Post publicly"));
        assert!(!out.contains("Post to Facebook"));
    }

    #[test]
    fn only_the_unposted_destination_gets_a_button() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            destinations: vec!["facebook".to_string(), "linkedin".to_string()],
            posts: BTreeMap::from([("facebook".to_string(), record("1_2", "u"))]),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("name=\"destination\" value=\"linkedin\""));
        assert!(!out.contains("name=\"destination\" value=\"facebook\""));
        assert!(out.contains("This publishes to LinkedIn."));
    }

    #[test]
    fn posted_line_is_per_destination() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            state: State::Posted,
            destinations: vec!["facebook".to_string(), "linkedin".to_string()],
            posts: BTreeMap::from([
                ("facebook".to_string(), record("1_2", "https://x/fb")),
                ("linkedin".to_string(), record("li1", "https://x/li")),
            ]),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("Already posted to Facebook: https://x/fb"));
        assert!(out.contains("Already posted to LinkedIn."));
        assert!(!out.contains("https://x/li"));
        assert!(!out.contains("li1"));
    }

    #[test]
    fn private_action_is_labelled_private() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            ..Draft::default()
        };
        let options = DraftOptions {
            private: true,
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(out.contains("Publish privately"));
        assert!(out.contains("visible to page admins only."));
        assert!(out.contains("data-private=\"true\""));
    }

    #[test]
    fn save_button_saves_without_posting() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("formaction=\"/review/p/save\""));
        assert!(out.contains("name=\"save\""));
        assert!(out.contains(">Save</button>"));
    }

    #[test]
    fn no_dry_run_button() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("Dry run"));
    }

    #[test]
    fn next_draft_link() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let options = DraftOptions {
            next_id: Some("other".to_string()),
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(out.contains("href=\"/review/other\""));
    }

    #[test]
    fn source_date_is_formatted_not_raw() {
        // RSS pubDate is RFC 822; the header must not leak the raw string.
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            published: "Thu, 10 Sep 2026 00:00:00 GMT".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("GMT"));
        assert!(out.contains("published 2026-09-10"));
    }

    #[test]
    fn state_badge_is_colour_coded() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            state: State::AiDraft,
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("class=\"badge badge-ai-draft\""));
    }

    #[test]
    fn message_kind_is_applied() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let options = DraftOptions {
            message: "Posted".to_string(),
            message_kind: "success".to_string(),
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(out.contains("class=\"notice notice-ok\""));
    }

    #[test]
    fn escapes_image_src() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            image: "x\" onerror=\"alert(1)".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("onerror=\"alert(1)\""));
    }

    #[test]
    fn restore_button_for_a_generated_image() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            image: "https://gen/x.jpg".to_string(),
            ..Draft::default()
        };
        let options = DraftOptions {
            image_generated: true,
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        // Its own form: restoring the image must not save or post the caption.
        assert!(out.contains(
            "<form id=\"restore-image-form\" method=\"post\" action=\"/review/p/restore-image\">"
        ));
        assert!(out.contains("Restore source image"));
    }

    #[test]
    fn restore_button_is_offered_for_a_diagram() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            image: "https://gen/x.jpg".to_string(),
            ..Draft::default()
        };
        let options = DraftOptions {
            image_generated: true,
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(out.contains("Restore source image"));
        assert!(!out.contains("Render diagram"));
    }

    #[test]
    fn no_restore_button_without_a_generated_image() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            image: "https://img/x.jpg".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("/restore-image"));
        assert!(!out.contains("Restore source image"));
    }

    #[test]
    fn generated_image_is_flagged_in_the_composer() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            image: "https://gen/x.jpg".to_string(),
            ..Draft::default()
        };
        let options = DraftOptions {
            image_generated: true,
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(out.contains("A drawn plate, not the source post’s own"));
    }

    #[test]
    fn no_generated_flag_for_a_source_image() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            image: "https://img/x.jpg".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("A drawn plate, not the source post’s own"));
    }

    #[test]
    fn no_ai_image_endpoints_remain() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("/review/p/image"));
        assert!(!out.contains("request-image-prompt"));
        assert!(!out.contains("Regenerate image"));
        assert!(!out.contains("Generate image"));
    }

    #[test]
    fn image_note_when_not_started() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("No image yet"));
        assert!(!out.contains("Render diagram"));
    }

    #[test]
    fn no_image_note_when_image_ready() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            image: "https://img/x.jpg".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("No image yet"));
    }

    #[test]
    fn detail_private_mode_notice() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let options = DraftOptions {
            private: true,
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(out.contains("Private mode") && out.contains("unpublished"));
    }

    #[test]
    fn detail_no_private_notice_by_default() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("Private mode"));
    }

    #[test]
    fn approve_and_schedule_button_when_scheduling() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            state: State::AiDraft,
            ..Draft::default()
        };
        let options = DraftOptions {
            scheduling: true,
            next_post: "2026-09-11 09:00".to_string(),
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(out.contains("name=\"approve\""));
        assert!(out.contains("form=\"publish-form\"")); // carries the caption/hashtag edits
        assert!(out.contains("Approve &amp; schedule"));
        assert!(out.contains("2026-09-11 09:00"));
    }

    #[test]
    fn no_approve_button_without_scheduling() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            state: State::AiDraft,
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("name=\"approve\""));
        assert!(!out.contains("Approve &amp; schedule"));
    }

    #[test]
    fn no_approve_button_for_an_extracted_draft() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            ..Draft::default()
        };
        let options = DraftOptions {
            scheduling: true,
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(!out.contains("name=\"approve\""));
    }

    #[test]
    fn approved_draft_shows_waiting_note_without_button() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            state: State::Approved,
            ..Draft::default()
        };
        let options = DraftOptions {
            scheduling: true,
            next_post: "2026-09-11 09:00".to_string(),
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(!out.contains("name=\"approve\""));
        assert!(out.contains("waiting for"));
        assert!(out.contains("2026-09-11 09:00"));
    }

    #[test]
    fn approved_draft_notes_a_posting_pause() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            state: State::Approved,
            ..Draft::default()
        };
        let options = DraftOptions {
            scheduling: true,
            next_post: "2026-09-11 09:00".to_string(),
            posting_paused: true,
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(out.contains("posting is paused"));
    }

    #[test]
    fn approve_note_notes_a_posting_pause() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            state: State::AiDraft,
            ..Draft::default()
        };
        let options = DraftOptions {
            scheduling: true,
            next_post: "2026-09-11 09:00".to_string(),
            posting_paused: true,
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(out.contains("name=\"approve\""));
        assert!(out.contains("paused, so it sends when you resume"));
    }

    #[test]
    fn approved_draft_offers_unapprove() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            state: State::Approved,
            ..Draft::default()
        };
        let options = DraftOptions {
            scheduling: true,
            next_post: "2026-09-11 09:00".to_string(),
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(out.contains("action=\"/review/p/unapprove\""));
        assert!(out.contains("Unapprove"));
        assert!(out.contains("Unapprove pulls it from the queue"));
    }

    #[test]
    fn unapprove_is_offered_without_a_schedule_too() {
        // A draft left approved after the schedule was turned off still has to be
        // pullable, so the control does not depend on `scheduling`.
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            state: State::Approved,
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("action=\"/review/p/unapprove\""));
        assert!(out.contains("id=\"unapprove-form\""));
    }

    #[test]
    fn no_unapprove_before_approval() {
        for state in [State::Extracted, State::AiDraft] {
            let draft = Draft {
                id: "p".to_string(),
                title: "T".to_string(),
                caption: "Hi".to_string(),
                state,
                ..Draft::default()
            };
            let out = render_draft(&draft, &config(), &detail_options());
            assert!(!out.contains("/unapprove"), "{state}");
        }
    }

    #[test]
    fn unapprove_carries_no_compose_fields() {
        // A state change, not a commit of the caption: it must not submit the
        // publish form the way Approve & schedule does.
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            state: State::Approved,
            ..Draft::default()
        };
        let options = DraftOptions {
            scheduling: true,
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        let Some(target) = out.find("action=\"/review/p/unapprove\"") else {
            panic!("the unapprove action is missing: {out}");
        };
        let rest = &out[target..];
        let Some(start) = rest.find("<button") else {
            panic!("no button after the unapprove action: {rest}");
        };
        let Some(end) = rest.find("</button>") else {
            panic!("the unapprove button is unclosed: {rest}");
        };
        let button = &rest[start..end];
        assert!(!button.contains("form="), "{button}");
    }

    #[test]
    fn review_list_never_carries_post_approved_now() {
        // The drain control lives on the Post queue tab now.
        let out = render_drafts(&[], &config(), &list_options());
        assert!(!out.contains("action=\"/publish/run\""));
        assert!(!out.contains("Post approved now"));
    }

    // --- TestComposeToolGroups ------------------------------------------------

    /// The compose-tool fixture: a drawn plate on an `ai_draft` bound for Facebook.
    fn compose_draft() -> Draft {
        Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Body".to_string(),
            image: "https://gen/x.jpg".to_string(),
            state: State::AiDraft,
            destinations: vec!["facebook".to_string()],
            ..Draft::default()
        }
    }

    fn compose_out() -> String {
        let options = DraftOptions {
            image_generated: true,
            scheduling: true,
            ..detail_options()
        };
        render_draft(&compose_draft(), &config(), &options)
    }

    fn action_bar(out: &str) -> &str {
        let Some(start) = out.find("<div class=\"action-bar\">") else {
            panic!("no action bar: {out}");
        };
        let Some(end) = out.find("Publishing is human-gated") else {
            panic!("no human-gated footnote: {out}");
        };
        &out[start..end]
    }

    #[test]
    fn the_action_bar_holds_only_the_terminal_actions() {
        let out = compose_out();
        let bar = action_bar(&out);
        assert!(bar.contains("Post publicly"));
        assert!(bar.contains("Approve &amp; schedule"));
        assert!(bar.contains(">Save</button>"));
        assert!(bar.contains("Reject"));
        // None of the compose-local tools belong down here any more.
        assert!(!bar.contains("/review/p/restore-image"));
    }

    #[test]
    fn image_tools_are_grouped_in_the_composer() {
        let out = compose_out();
        let Some(start) = out.find("aria-label=\"Image tools\"") else {
            panic!("no image tools group: {out}");
        };
        let Some(end) = out.find("<div class=\"action-bar\">") else {
            panic!("no action bar: {out}");
        };
        let group = &out[start..end];
        assert!(group.contains("<span class=\"toolgroup-label\">Image</span>"));
        assert!(group.contains("action=\"/review/p/restore-image\""));
        // In the Compose panel, above the bar.
        assert!(start < end);
    }

    #[test]
    fn no_image_tools_without_a_diagram_to_restore() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            state: State::AiDraft,
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("aria-label=\"Image tools\""));
    }

    // --- TestDraftLint --------------------------------------------------------

    #[test]
    fn lint_renders_the_warnings() {
        let draft = Draft {
            id: "p".to_string(),
            caption: "[Học cùng Atento]\n\nMột caption.".to_string(),
            lint: vec![LintWarning {
                code: "hype".to_string(),
                message: "Tránh hype rỗng: “cách mạng”.".to_string(),
            }],
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("AI tells to check"));
        assert!(out.contains("Tránh hype rỗng"));
    }

    #[test]
    fn lint_no_panel_without_warnings() {
        let draft = Draft {
            id: "p".to_string(),
            caption: "Một caption.".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("AI tells to check"));
    }

    #[test]
    fn lint_message_is_escaped() {
        let draft = Draft {
            id: "p".to_string(),
            caption: "x".to_string(),
            lint: vec![LintWarning {
                code: "hype".to_string(),
                message: "<b>boom</b>".to_string(),
            }],
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("&lt;b&gt;boom&lt;/b&gt;"));
    }

    // --- TestNoQueueControlsOnReview -----------------------------------------

    #[test]
    fn a_review_row_is_a_plain_link() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            state: State::Approved,
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        assert!(out.contains("<a class=\"qrow\" href=\"/review/p\">"));
        assert!(!out.contains("class=\"qrow qrow-manage\""));
        assert!(!out.contains("class=\"qgrip\""));
        assert!(!out.contains("data-draft-id"));
        assert!(!out.contains("/queue/"));
        assert!(!out.contains("/review/p/move"));
        assert!(!out.contains("Drag a row"));
    }

    #[test]
    fn no_sort_option_for_the_posting_order() {
        let draft = Draft {
            id: "p".to_string(),
            state: State::Approved,
            ..Draft::default()
        };
        let out = render_drafts(&[draft], &config(), &list_options());
        assert!(!out.contains("Post queue order"));
        assert!(!out.contains("value=\"queue\""));
    }

    #[test]
    fn the_detail_page_has_no_post_queue_panel() {
        let draft = Draft {
            id: "a".to_string(),
            state: State::Approved,
            caption: "c".to_string(),
            destinations: vec!["facebook".to_string()],
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        // The nav carries the tab link, but the page itself has no queue panel.
        assert!(!out.contains("id=\"post-queue\""));
        assert!(!out.contains("class=\"qrow qrow-manage\""));
        assert!(!out.contains("Next to post"));
        assert!(!out.contains("/queue/"));
        assert!(!out.contains("/review/a/move"));
    }

    // --- TestPostConfirmation -------------------------------------------------

    #[test]
    fn only_the_forms_own_action_is_confirmed() {
        let draft = Draft {
            id: "p".to_string(),
            state: State::AiDraft,
            caption: "c".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        let Some(start) = out.find("<script>") else {
            panic!("no script: {out}");
        };
        let Some(end) = out.find("</script>") else {
            panic!("the script is unclosed: {out}");
        };
        let script = &out[start..end];
        assert!(script.contains("target === form.getAttribute('action')"));
        // Save overrides the compose form's action, so it is not read as a post.
        assert!(out.contains("formaction=\"/review/p/save\""));
    }

    #[test]
    fn pending_and_posted_destinations_are_labelled() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            destinations: vec!["facebook".to_string(), "linkedin".to_string()],
            posts: BTreeMap::from([("facebook".to_string(), record("1_2", "u"))]),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        // The picker reuses the shared checkbox-chip style — no one-off
        // classes, no status dot before the name.
        assert!(out.contains("<label class=\"chip\">"));
        assert!(out.contains("Facebook<span") && out.contains("LinkedIn<span"));
        assert!(out.contains("<span class=\"count\">· posted</span>"));
        assert!(out.contains("<span class=\"count\">· pending</span>"));
        assert!(!out.contains("dest-state") && !out.contains("dest-name"));
    }

    #[test]
    fn linkedin_selection_has_no_text_only_warning() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            destinations: vec!["facebook".to_string(), "linkedin".to_string()],
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("text-only"));
        assert!(!out.contains("stays on Facebook"));
    }

    #[test]
    fn no_text_only_warning_without_linkedin() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            destinations: vec!["facebook".to_string()],
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(!out.contains("text-only"));
    }

    #[test]
    fn private_mode_warns_linkedin_stays_public() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hi".to_string(),
            destinations: vec!["facebook".to_string(), "linkedin".to_string()],
            ..Draft::default()
        };
        let options = DraftOptions {
            private: true,
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(out.contains("Private mode does not apply to LinkedIn"));
    }

    #[test]
    fn single_facebook_preview_renders_the_caption() {
        let draft = Draft {
            id: "p".to_string(),
            title: "T".to_string(),
            caption: "Hello".to_string(),
            hashtags: vec!["#Atento".to_string()],
            image: "https://img/x.jpg".to_string(),
            ..Draft::default()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("Preview"));
        assert!(!out.contains("Preview · LinkedIn"));
        assert_eq!(out.matches("class=\"media\"").count(), 1);
    }

    // --- TestMessageHtml ------------------------------------------------------

    #[test]
    fn message_html_escapes() {
        let out = render_message(
            "Oops",
            "<script>alert(1)</script>",
            "/review",
            "Back to review",
        );
        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;script&gt;"));
    }

    // --- TestVideoDraft -------------------------------------------------------

    fn video_draft() -> Draft {
        Draft {
            id: "vid".to_string(),
            title: "Video".to_string(),
            caption: "[Học cùng Atento]\n\nHook line\n\nBody.".to_string(),
            state: State::AiDraft,
            destinations: vec!["facebook".to_string()],
            video: "/videos/vid.mp4".to_string(),
            ..Draft::default()
        }
    }

    #[test]
    fn the_hero_and_the_preview_play_the_video() {
        let out = render_draft(&video_draft(), &config(), &detail_options());
        assert!(out.contains("class=\"hero\""));
        assert!(
            out.contains("<video src=\"/videos/vid.mp4\" controls preload=\"metadata\"></video>")
        );
        assert!(out.contains(
            "<video class=\"media\" src=\"/videos/vid.mp4\" controls preload=\"metadata\">"
        ));
        assert!(!out.contains("<img class=\"media\""));
    }

    #[test]
    fn a_video_is_facebook_only_in_the_ui() {
        let out = render_draft(&video_draft(), &config(), &detail_options());
        assert!(!out.to_lowercase().contains("linkedin"));
        assert!(out.contains("Reel"));
    }

    #[test]
    fn the_placement_picker_defaults_to_a_feed_video() {
        let out = render_draft(&video_draft(), &config(), &detail_options());
        assert!(out.contains("<input type=\"radio\" name=\"video_mode\" value=\"post\" checked>"));
        assert!(out.contains("<input type=\"radio\" name=\"video_mode\" value=\"reel\">"));
        assert!(out.contains("publishes as a video post"));
    }

    #[test]
    fn a_reel_draft_reads_as_a_reel() {
        let draft = Draft {
            video_mode: VideoMode::Reel,
            ..video_draft()
        };
        let out = render_draft(&draft, &config(), &detail_options());
        assert!(out.contains("<input type=\"radio\" name=\"video_mode\" value=\"reel\" checked>"));
        assert!(out.contains("publishes as a Reel"));
    }

    #[test]
    fn a_video_row_has_a_play_thumb() {
        let out = render_drafts(&[video_draft()], &config(), &list_options());
        assert!(out.contains("class=\"qthumb video\""));
        assert!(out.contains("<video src=\"/videos/vid.mp4\" preload=\"metadata\""));
    }

    #[test]
    fn detaching_is_not_offered_by_a_video_draft() {
        // Restoring an image belongs to the image tools; a video draft hides them.
        let draft = Draft {
            image: "/images/x.jpg".to_string(),
            ..video_draft()
        };
        let options = DraftOptions {
            image_generated: true,
            ..detail_options()
        };
        let out = render_draft(&draft, &config(), &options);
        assert!(!out.contains("Restore source image"));
    }
}
