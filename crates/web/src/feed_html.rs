//! The cached page feed rendered for the dashboard.
//!
//! Each post renders as a row in the review queue's own idiom — the shared
//! `.qrow` / `.qthumb` / `.qbody` / `.qtitle` / `.qmeta` / `.qpreview` classes —
//! so the dashboard reads the same whether it shows drafts or what is already
//! live. Every row carries a title, so posts stay consistent whatever their
//! provenance: the hook under the leading series masthead, or the caption's own
//! first line when there is no masthead (see [`split_title`]). The masthead
//! itself rides along as a pill, so the series cue stays visible.

use std::path::PathBuf;

use chrono::{DateTime, Local, Utc};
use social_bot_domain::caption::{TITLE_MAX, leading_masthead, split_title};
use social_bot_domain::config::Config;
use social_bot_domain::feed::FeedItem;
use social_bot_store::Paths;
use social_bot_store::media;

use crate::ui::esc;

/// The feed items as an HTML fragment for the dashboard.
#[must_use]
pub fn render_feed_section(items: &[FeedItem], config: &Config) -> String {
    if items.is_empty() {
        return r#"<p class="empty">No posts on the feed.</p>"#.to_string();
    }
    // A served media URL is versioned by its file's mtime and size, so a plate
    // or clip replaced in place is not served from the browser cache. Remote
    // images (a source's own cover) are returned untouched.
    let paths = Paths::new(project_root());
    let mut rows = String::new();
    for item in items {
        rows.push_str(&render_row(item, &paths, config));
    }
    rows
}

/// The project root served media URLs resolve against.
///
/// [`render_feed_section`] takes a [`Config`], not [`Paths`], because every
/// caller already holds the config and the version is presentation-only. The
/// hosted binary sets `SOCIAL_BOT_HOME` exactly the way `social-bot-serve` does;
/// when it is unset the process's working directory is the root.
fn project_root() -> PathBuf {
    std::env::var_os("SOCIAL_BOT_HOME").map_or_else(
        || std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        PathBuf::from,
    )
}

/// One post as a review-queue row.
fn render_row(item: &FeedItem, paths: &Paths, config: &Config) -> String {
    let image = media::served_url(paths, config, &item.image);
    // A photo post carries the image Graph resolved from its attachment; the
    // placeholder matches the queue's empty thumbnail.
    let thumb = if image.is_empty() {
        r#"<span class="qthumb empty" aria-hidden="true"></span>"#.to_string()
    } else {
        format!(
            r#"<span class="qthumb"><img src="{src}" alt="" loading="lazy"></span>"#,
            src = esc(&image)
        )
    };

    // The hook under the masthead, or the first line when there is no masthead.
    // A post with no text at all (a bare photo) still fills the slot, so no row
    // reads as truncated.
    let (mut title, rest) = split_title(item.text(), TITLE_MAX);
    if title.is_empty() {
        let kind = if item.status_type.is_empty() {
            "media"
        } else {
            item.status_type.as_str()
        };
        title = format!("(no text — {kind} post)");
    }

    let mut meta: Vec<String> = Vec::new();
    let masthead = leading_masthead(item.text());
    if !masthead.is_empty() {
        meta.push(format!(r#"<span class="pill">{}</span>"#, esc(&masthead)));
    }
    match item.created.as_ref() {
        Some(created) => meta.push(format!(
            r#"<time datetime="{machine}">{label}</time>"#,
            machine = esc(&created.to_rfc3339()),
            label = esc(&render_created(Some(created))),
        )),
        None => meta.push(esc(&render_created(None))),
    }
    let meta = meta.join("");

    let mut body = vec![
        format!(
            r#"<span class="qtitle">{title}</span>"#,
            title = esc(&title)
        ),
        format!(r#"<span class="qmeta">{meta}</span>"#),
    ];
    if !rest.is_empty() {
        body.push(format!(r#"<span class="qpreview">{}</span>"#, esc(&rest)));
    }
    let body = body.join("");

    let content = format!(r#"{thumb}<span class="qbody">{body}</span>"#);
    if item.permalink_url.is_empty() {
        format!(r#"<div class="qrow">{content}</div>"#)
    } else {
        format!(
            r#"<a class="qrow" href="{url}">{content}<span class="qgo" aria-hidden="true">›</span></a>"#,
            url = esc(&item.permalink_url)
        )
    }
}

/// The human stamp for a post's creation time, in local time.
///
/// Uses the crate's shared stamp formatter so the feed's `<time>` label reads
/// exactly like every other page's timestamp.
fn render_created(created: Option<&DateTime<Utc>>) -> String {
    match created {
        Some(created) => crate::stamp(created.with_timezone(&Local)),
        None => "(no timestamp)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// The feed the Python tests feed through Graph's `parse_feed_response`.
    fn sample() -> Vec<FeedItem> {
        vec![
            FeedItem {
                id: "123_1".into(),
                created: Some("2026-09-08T07:12:34Z".parse().expect("sample date")),
                message: "Hello page fans!".into(),
                status_type: "mobile_status_update".into(),
                permalink_url: "https://www.facebook.com/123/posts/1".into(),
                from_name: "Example Page".into(),
                image: "https://scontent.example.com/hero.jpg".into(),
                ..FeedItem::default()
            },
            FeedItem {
                id: "123_2".into(),
                status_type: "added_photos".into(),
                ..FeedItem::default()
            },
        ]
    }

    fn item(message: &str) -> FeedItem {
        FeedItem {
            message: message.into(),
            ..FeedItem::default()
        }
    }

    /// The fragment composed into the shared document the dashboard wraps it in.
    fn document(items: &[FeedItem]) -> String {
        let fragment = render_feed_section(items, &Config::default());
        crate::ui::layout(
            "Social Content Factory — 123",
            &fragment,
            "dashboard",
            "",
            false,
            "info",
        )
    }

    #[test]
    fn renders_posts() {
        let out = document(&sample());
        assert!(out.contains("Hello page fans!"), "{out}");
        assert!(
            out.contains("https://www.facebook.com/123/posts/1"),
            "{out}"
        );
        assert!(out.contains("(no text — added_photos post)"), "{out}");
        assert!(
            out.contains(r#"<img src="https://scontent.example.com/hero.jpg""#),
            "{out}"
        );
    }

    #[test]
    fn document_shape() {
        let out = document(&[]);
        assert!(out.trim_start().starts_with("<!doctype html>"), "{out}");
        assert!(out.trim_end().ends_with("</html>"), "{out}");
    }

    #[test]
    fn escapes_user_content() {
        let item = FeedItem {
            message: "<script>alert(1)</script>".into(),
            permalink_url: "https://example.com/?a=1&b=2".into(),
            ..FeedItem::default()
        };
        let out = document(&[item]);
        assert!(!out.contains("<script>"), "{out}");
        assert!(out.contains("&lt;script&gt;"), "{out}");
        assert!(out.contains("?a=1&amp;b=2"), "{out}");
    }

    #[test]
    fn escapes_image_url() {
        let item = FeedItem {
            image: r#"https://example.com/x.jpg"><script>alert(1)</script>"#.into(),
            ..FeedItem::default()
        };
        let out = render_feed_section(&[item], &Config::default());
        assert!(!out.contains("<script>"), "{out}");
        assert!(
            out.contains(r#"src="https://example.com/x.jpg&quot;&gt;&lt;script&gt;"#),
            "{out}"
        );
    }

    #[test]
    fn empty_feed() {
        assert!(document(&[]).contains("No posts on the feed."));
    }

    #[test]
    fn has_navigation() {
        let out = document(&[]);
        assert!(out.contains(r#"href="/review""#), "{out}");
        assert!(out.contains(r#"href="/status""#), "{out}");
    }

    #[test]
    fn fragment_has_queue_rows_but_no_document() {
        let out = render_feed_section(&sample(), &Config::default());
        assert!(out.contains(r#"class="qrow""#), "{out}");
        assert!(out.contains(r#"class="qthumb""#), "{out}");
        assert!(out.contains("Hello page fans!"), "{out}");
        assert!(!out.contains("<!doctype html>"), "{out}");
    }

    #[test]
    fn post_without_image_gets_the_empty_placeholder() {
        let out = render_feed_section(&[item("text only")], &Config::default());
        assert!(out.contains(r#"class="qthumb empty""#), "{out}");
        assert!(!out.contains("<img"), "{out}");
    }

    #[test]
    fn post_with_a_masthead_titles_the_row_with_the_hook() {
        let out = render_feed_section(&[item("[Học cùng Atento]\n\nNội dung")], &Config::default());
        assert!(out.contains(r#"class="qtitle">Nội dung</span>"#), "{out}");
        assert!(
            out.contains(r#"<span class="pill">[Học cùng Atento]</span>"#),
            "{out}"
        );
        assert!(!out.contains(r#"class="qpreview""#), "{out}");
    }

    #[test]
    fn the_masthead_rides_along_in_the_meta_not_as_the_title() {
        let out = render_feed_section(
            &[item("[Học cùng Atento]\n\nCâu hook\n\nPhần thân.")],
            &Config::default(),
        );
        assert!(out.contains(r#"class="qtitle">Câu hook</span>"#), "{out}");
        assert!(
            out.contains(r#"class="qpreview">Phần thân.</span>"#),
            "{out}"
        );
        assert!(
            out.contains(r#"<span class="pill">[Học cùng Atento]</span>"#),
            "{out}"
        );
    }

    #[test]
    fn post_without_a_masthead_takes_its_first_line_as_the_title() {
        let out = render_feed_section(
            &[item("Câu hook\n\nPhần thân còn lại.")],
            &Config::default(),
        );
        assert!(out.contains(r#"class="qtitle">Câu hook</span>"#), "{out}");
        assert!(
            out.contains(r#"class="qpreview">Phần thân còn lại.</span>"#),
            "{out}"
        );
    }

    #[test]
    fn a_single_line_post_still_gets_a_title_and_no_preview() {
        let out = render_feed_section(&[item("Chỉ một dòng")], &Config::default());
        assert!(
            out.contains(r#"class="qtitle">Chỉ một dòng</span>"#),
            "{out}"
        );
        assert!(!out.contains(r#"class="qpreview""#), "{out}");
    }

    #[test]
    fn photo_post_without_text_gets_a_neutral_title() {
        let item = FeedItem {
            status_type: "added_photos".into(),
            ..FeedItem::default()
        };
        let out = render_feed_section(&[item], &Config::default());
        assert!(
            out.contains(r#"class="qtitle">(no text — added_photos post)</span>"#),
            "{out}"
        );
        assert!(!out.contains(r#"class="qpreview""#), "{out}");
    }

    #[test]
    fn a_long_first_line_is_truncated_for_the_title() {
        let out = render_feed_section(&[item(&"x".repeat(120))], &Config::default());
        assert!(out.contains(&format!("{}…", "x".repeat(79))), "{out}");
    }

    #[test]
    fn post_with_a_permalink_is_a_row_link() {
        let item = FeedItem {
            message: "Hi".into(),
            permalink_url: "https://fb/1".into(),
            ..FeedItem::default()
        };
        let out = render_feed_section(&[item], &Config::default());
        assert!(
            out.contains(r#"<a class="qrow" href="https://fb/1">"#),
            "{out}"
        );
        assert!(out.contains(r#"class="qgo""#), "{out}");
    }

    #[test]
    fn post_without_a_permalink_is_not_a_link() {
        let out = render_feed_section(&[item("Hi")], &Config::default());
        assert!(out.contains(r#"<div class="qrow">"#), "{out}");
        assert!(!out.contains("qgo"), "{out}");
    }

    #[test]
    fn empty_fragment() {
        assert!(render_feed_section(&[], &Config::default()).contains("No posts on the feed."));
    }

    #[test]
    fn a_remote_image_url_is_left_alone() {
        // Only a locally served `/images/…` file is versioned; a source's own
        // remote cover passes through byte for byte.
        let item = FeedItem {
            image: "https://scontent.example.com/hero.jpg".into(),
            ..FeedItem::default()
        };
        let out = render_feed_section(&[item], &Config::default());
        assert!(
            out.contains(r#"src="https://scontent.example.com/hero.jpg""#),
            "{out}"
        );
        assert!(!out.contains("?v="), "{out}");
    }
}
