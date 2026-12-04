//! Idea seeds: the systems/themes original posts are drawn from (pure).
//!
//! A source is a feed to repost; an idea is a system to write about. Nothing is
//! fetched and nothing is reposted.

use unicode_normalization::UnicodeNormalization;

/// Characters a leading bullet may use.
const BULLETS: [char; 4] = ['-', '*', '•', '+'];

/// One theme from the topics file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Topic {
    /// The system/theme name.
    pub name: String,
    /// Optional reference-docs URL.
    pub url: String,
}

/// Parse a topics file: one theme per line, `#` comments, optional `| <url>`.
///
/// Duplicate names are dropped keeping the first, compared case-insensitively.
#[must_use]
pub fn parse_topics(text: &str) -> Vec<Topic> {
    let mut topics: Vec<Topic> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.trim_start_matches(BULLETS).trim();
        if line.is_empty() {
            continue;
        }
        let (name, url) = match line.split_once('|') {
            Some((name, url)) => (name, url),
            None => (line, ""),
        };
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if name.is_empty() {
            continue;
        }
        let key = name.to_lowercase();
        if topics.iter().any(|topic| topic.name.to_lowercase() == key) {
            continue;
        }
        topics.push(Topic {
            name,
            url: url.trim().to_string(),
        });
    }
    topics
}

/// A URL-safe, stable draft id from an idea title, Vietnamese folded to ASCII.
///
/// `đ`/`Đ` map to `d`/`D` before compatibility decomposition drops the
/// diacritics, so *"Vì sao MySQL chọn B+ tree?"* becomes
/// `vi-sao-mysql-chon-b-tree`.
#[must_use]
pub fn slugify(text: &str, max_length: usize) -> String {
    let with_strokes = text.replace('đ', "d").replace('Đ', "D");
    let folded: String = with_strokes
        .nfkd()
        .filter(char::is_ascii)
        .map(|character| character.to_ascii_lowercase())
        .collect();
    let slug = substitute_non_slug(&folded);
    let slug = slug.trim_matches('-');
    let truncated: String = slug.chars().take(max_length).collect();
    truncated.trim_matches('-').to_string()
}

/// Replace every run of non-`[a-z0-9]` with one `-`, like `re.sub`.
fn substitute_non_slug(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_dash = false;
    for character in text.chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(character);
        } else {
            pending_dash = true;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> Vec<String> {
        parse_topics(text)
            .into_iter()
            .map(|topic| topic.name)
            .collect()
    }

    #[test]
    fn vietnamese_is_folded_to_ascii() {
        assert_eq!(
            slugify("Vì sao MySQL chọn B+ tree?", 80),
            "vi-sao-mysql-chon-b-tree"
        );
    }

    #[test]
    fn name_and_optional_url() {
        let text = "ClickHouse architecture | https://clickhouse.com/docs\nMySQL internals\n";
        assert_eq!(
            parse_topics(text),
            vec![
                Topic {
                    name: "ClickHouse architecture".to_string(),
                    url: "https://clickhouse.com/docs".to_string(),
                },
                Topic {
                    name: "MySQL internals".to_string(),
                    url: String::new()
                },
            ]
        );
    }

    #[test]
    fn ignores_blanks_and_comments() {
        let text = "# a comment\n\n   \nLoki architecture\n";
        assert_eq!(
            parse_topics(text),
            vec![Topic {
                name: "Loki architecture".to_string(),
                url: String::new()
            }]
        );
    }

    #[test]
    fn strips_bullets() {
        let text = "- Elasticsearch architecture\n*   Grafana architecture\n";
        assert_eq!(
            names(text),
            vec!["Elasticsearch architecture", "Grafana architecture"]
        );
    }

    #[test]
    fn collapses_whitespace_in_names() {
        assert_eq!(
            parse_topics("  MySQL   internals  \n")[0].name,
            "MySQL internals"
        );
    }

    #[test]
    fn drops_duplicate_names_keeping_the_first() {
        let text = "MySQL internals | https://a\nmysql internals | https://b\n";
        assert_eq!(
            parse_topics(text),
            vec![Topic {
                name: "MySQL internals".to_string(),
                url: "https://a".to_string()
            }]
        );
    }

    #[test]
    fn empty_input() {
        assert_eq!(parse_topics(""), Vec::new());
    }

    #[test]
    fn basic() {
        assert_eq!(
            slugify("Vì sao MySQL chọn B+ tree?", 80),
            "vi-sao-mysql-chon-b-tree"
        );
    }

    #[test]
    fn folds_d_stroke() {
        assert_eq!(
            slugify("Đánh index trong database", 80),
            "danh-index-trong-database"
        );
    }

    #[test]
    fn collapses_punctuation_and_strips_edges() {
        assert_eq!(
            slugify("  Kafka: khi nào KHÔNG nên dùng!  ", 80),
            "kafka-khi-nao-khong-nen-dung"
        );
    }

    #[test]
    fn empty_for_text_with_no_letters() {
        assert_eq!(slugify("!!!", 80), "");
        assert_eq!(slugify("", 80), "");
    }

    #[test]
    fn capped_length() {
        assert_eq!(slugify(&"a".repeat(200), 10).chars().count(), 10);
    }
}
