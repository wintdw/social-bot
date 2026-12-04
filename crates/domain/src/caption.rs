//! Caption conventions shared by the feed and the review queue.
//!
//! A Facebook post has no title field, so a post's title is the leading line of
//! its caption — the hook under the series masthead. The masthead is a standing
//! label, not this post's title.

use regex::Regex;
use std::sync::LazyLock;

/// A whole line consisting of one bracketed label, e.g. `[Học cùng Atento]`.
#[expect(
    clippy::expect_used,
    reason = "a literal regex is checked by the test suite"
)]
static MASTHEAD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[[^\]\n]{1,60}\]$").expect("static masthead regex"));

#[expect(
    clippy::expect_used,
    reason = "a literal regex is checked by the test suite"
)]
static COMMENT_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bcomments?\b").expect("static comment regex"));

#[expect(
    clippy::expect_used,
    reason = "a literal regex is checked by the test suite"
)]
static LINK_POINTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)bài gốc|bài viết|bài đầy đủ|link|đường dẫn").expect("static link regex")
});

/// The label a rewritten closing CTA becomes: `Bài gốc: <url>`.
pub const LINK_LABEL: &str = "Bài gốc";

/// A derived title is one caption line; keep it short enough to read at a glance.
pub const TITLE_MAX: usize = 80;

const ELLIPSIS: &str = "…";

/// Split off the first non-blank line and everything after it.
fn split_first_line(text: &str) -> (String, String) {
    let lines: Vec<&str> = text.lines().collect();
    let Some(start) = lines.iter().position(|line| !line.trim().is_empty()) else {
        return (String::new(), String::new());
    };
    let rest = lines[start + 1..].join("\n");
    (
        lines[start].trim().to_string(),
        rest.trim_matches('\n').to_string(),
    )
}

fn first_line_index(lines: &[&str], start: usize) -> Option<usize> {
    (start..lines.len()).find(|&i| !lines[i].trim().is_empty())
}

/// The series masthead on the caption's first non-empty line, or `""`.
#[must_use]
pub fn leading_masthead(caption: &str) -> String {
    let (first, _) = split_first_line(caption);
    if MASTHEAD_RE.is_match(&first) {
        first
    } else {
        String::new()
    }
}

fn title_and_body(caption: &str) -> (String, String) {
    let lines: Vec<&str> = caption.lines().collect();
    let Some(first) = first_line_index(&lines, 0) else {
        return (String::new(), String::new());
    };
    let first_line = lines[first].trim();
    if !MASTHEAD_RE.is_match(first_line) {
        return (
            first_line.to_string(),
            lines[first + 1..].join("\n").trim_matches('\n').to_string(),
        );
    }
    let Some(hook) = first_line_index(&lines, first + 1) else {
        return (first_line.to_string(), String::new());
    };
    (
        lines[hook].trim().to_string(),
        lines[hook + 1..].join("\n").trim_matches('\n').to_string(),
    )
}

/// `(title, body)` for a caption: its hook, truncated to `max_len` chars.
#[must_use]
pub fn split_title(caption: &str, max_len: usize) -> (String, String) {
    let (mut title, body) = title_and_body(caption);
    if title.chars().count() > max_len {
        let keep: String = title.chars().take(max_len.saturating_sub(1)).collect();
        title = format!("{}{ELLIPSIS}", keep.trim_end());
    }
    (title, body)
}

/// A row title: the caption's hook, else `fallback` (the source title).
#[must_use]
pub fn display_title(caption: &str, fallback: &str) -> String {
    let (title, _) = split_title(caption, TITLE_MAX);
    if title.is_empty() {
        fallback.to_string()
    } else {
        title
    }
}

/// Close a caption with the source link in the post body, not in a comment.
///
/// A closing line that points at the link *and* mentions the comment is
/// replaced by it; any other closing line, including an engagement ask, is kept
/// and the link line follows. Empty text is just the link, and no URL leaves the
/// text untouched.
#[must_use]
pub fn link_in_post(text: &str, url: &str, label: &str) -> String {
    let url = url.trim();
    let body = text.trim();
    if url.is_empty() {
        return body.to_string();
    }
    let link_line = if label.is_empty() {
        url.to_string()
    } else {
        format!("{label}: {url}")
    };
    let mut lines: Vec<String> = body.lines().map(str::to_string).collect();
    if let Some(closing) = lines.iter().rposition(|line| !line.trim().is_empty()) {
        let line = lines[closing].trim();
        if COMMENT_WORD_RE.is_match(line) && LINK_POINTER_RE.is_match(line) {
            lines[closing] = link_line;
            return lines.join("\n");
        }
    }
    if body.is_empty() {
        link_line
    } else {
        format!("{body}\n\n{link_line}")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn masthead_is_the_first_bracketed_line() {
        assert_eq!(
            leading_masthead("[Học cùng Atento]\nHook"),
            "[Học cùng Atento]"
        );
        assert_eq!(
            leading_masthead("\n\n[Học cùng Atento]\nHook"),
            "[Học cùng Atento]"
        );
        assert_eq!(leading_masthead("Hook\n[Học cùng Atento]"), "");
        assert_eq!(leading_masthead(""), "");
    }

    #[test]
    fn title_is_the_hook_under_the_masthead() {
        let caption = "[Học cùng Atento]\nMySQL chọn B+ tree vì sao?\n\nThân bài.";
        let (title, body) = split_title(caption, TITLE_MAX);
        assert_eq!(title, "MySQL chọn B+ tree vì sao?");
        assert_eq!(body, "Thân bài.");
    }

    #[test]
    fn title_falls_back_to_the_first_line_without_a_masthead() {
        let (title, body) = split_title("Dòng đầu\nDòng hai", TITLE_MAX);
        assert_eq!(title, "Dòng đầu");
        assert_eq!(body, "Dòng hai");
    }

    #[test]
    fn a_caption_that_is_only_a_masthead_keeps_the_label() {
        let (title, body) = split_title("[Đọc báo cùng Atento]", TITLE_MAX);
        assert_eq!(title, "[Đọc báo cùng Atento]");
        assert_eq!(body, "");
    }

    #[test]
    fn title_is_truncated_with_an_ellipsis() {
        let caption = "a".repeat(200);
        let (title, _) = split_title(&caption, 10);
        assert_eq!(title.chars().count(), 10);
        assert!(title.ends_with('…'));
    }

    #[test]
    fn display_title_falls_back_to_the_source_title() {
        assert_eq!(display_title("", "Nguồn"), "Nguồn");
        assert_eq!(display_title("[Học cùng Atento]\nHook", "Nguồn"), "Hook");
    }

    #[test]
    fn link_replaces_a_comment_pointer_closing_line() {
        let text = "Thân bài.\n\nĐọc bài gốc đầy đủ tại comment.";
        assert_eq!(
            link_in_post(text, "https://x.test/p", LINK_LABEL),
            "Thân bài.\n\nBài gốc: https://x.test/p"
        );
    }

    #[test]
    fn link_keeps_an_engagement_ask() {
        let text = "Thân bài.\n\nĐể lại comment nhé.";
        assert_eq!(
            link_in_post(text, "https://x.test/p", LINK_LABEL),
            "Thân bài.\n\nĐể lại comment nhé.\n\nBài gốc: https://x.test/p"
        );
    }

    #[test]
    fn link_is_untouched_without_a_url() {
        assert_eq!(link_in_post("Thân bài.", "", LINK_LABEL), "Thân bài.");
    }

    #[test]
    fn empty_text_is_just_the_link() {
        assert_eq!(
            link_in_post("", "https://x.test/p", LINK_LABEL),
            "Bài gốc: https://x.test/p"
        );
    }
}
