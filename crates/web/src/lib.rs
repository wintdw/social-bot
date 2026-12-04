//! Pure HTML rendering for the operator UI.
//!
//! Page modules render fragments only: all styling lives in [`ui`], and every
//! page returns through [`ui::layout`].

pub mod dashboard_html;
pub mod draft_html;
pub mod feed_html;
pub mod ui;

use chrono::{DateTime, Local};
use social_bot_domain::config::Config;
use social_bot_domain::drafts::Draft;
use social_bot_domain::feed::FeedItem;

pub use dashboard_html::{render_dashboard, render_publish, render_queue, render_status};
pub use draft_html::{render_draft, render_drafts, render_message};
pub use feed_html::render_feed_section;

/// The timestamp shown in a page footer, with Python's `%Z` shape (`+07`, `UTC`).
#[must_use]
pub fn stamp(now: DateTime<Local>) -> String {
    use chrono::Offset as _;
    let offset = now.offset().fix().local_minus_utc();
    let zone = if offset == 0 {
        "UTC".to_string()
    } else {
        let sign = if offset < 0 { '-' } else { '+' };
        let absolute = offset.abs();
        let hours = absolute / 3600;
        let minutes = (absolute % 3600) / 60;
        if minutes == 0 {
            format!("{sign}{hours:02}")
        } else {
            format!("{sign}{hours:02}:{minutes:02}")
        }
    };
    format!("{} {zone}", now.format("%Y-%m-%d %H:%M"))
}

/// Filters and paging for the review list.
#[derive(Debug, Clone, Default)]
pub struct DraftListOptions {
    /// A notice to show at the top.
    pub message: String,
    /// Whether private mode is on (the notice says so).
    pub private: bool,
    /// Total drafts before filtering.
    pub total: usize,
    /// Drafts matching the filters.
    pub matched: usize,
    /// Source counts for the filter chips.
    pub sources: Vec<(String, usize)>,
    /// State counts for the filter chips.
    pub statuses: Vec<(String, usize)>,
    /// The selected source.
    pub selected_source: String,
    /// The selected state.
    pub selected_status: String,
    /// The source-total label count.
    pub source_total: Option<usize>,
    /// The status-total label count.
    pub status_total: Option<usize>,
    /// Current page metadata (`page`, `pages`, `per_page`, ...).
    pub page: Option<serde_json::Value>,
    /// The search query.
    pub q: String,
    /// The sort order.
    pub sort: String,
}

/// Extra state for one draft's detail page.
#[derive(Debug, Clone, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent presentation flags copied from the page options in Python"
)]
pub struct DraftOptions {
    /// A notice to show.
    pub message: String,
    /// The notice kind.
    pub message_kind: String,
    /// Whether private mode is on.
    pub private: bool,
    /// Whether the image was replaced by a drawn plate.
    pub image_generated: bool,
    /// The next draft in the queue.
    pub next_id: Option<String>,
    /// Whether timed posting is on.
    pub scheduling: bool,
    /// The next post time, as text.
    pub next_post: String,
    /// Whether posting is paused.
    pub posting_paused: bool,
}

/// Render the review queue list.
#[must_use]
pub fn render_drafts_html(drafts: &[Draft], config: &Config, options: &DraftListOptions) -> String {
    draft_html::render_drafts(drafts, config, options)
}

/// Render one draft.
#[must_use]
pub fn render_draft_html(draft: &Draft, config: &Config, options: &DraftOptions) -> String {
    draft_html::render_draft(draft, config, options)
}

/// Render a feed fragment.
#[must_use]
pub fn render_feed_html(items: &[FeedItem], config: &Config) -> String {
    feed_html::render_feed_section(items, config)
}
