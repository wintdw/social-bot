//! Advisory lint for the AI-writing tells a caption should avoid (pure).
//!
//! Warnings never block a save or a post; they name what a reviewer should fix.

use std::sync::LazyLock;

use regex::Regex;

use crate::caption::leading_masthead;
use crate::drafts::LintWarning;

/// Similarity at/above which two hooks (or closers) count as "the same move".
const SIMILARITY: f64 = 0.72;
/// Shortest normalized line worth comparing — below this, matches are noise.
const MIN_LINE: usize = 12;
/// A caption needs at least this many sentences before "flat rhythm" means much.
const MIN_SENTENCES: usize = 5;
/// Longest a list item may be (words) to still read as a tricolon rather than prose.
const TRICOLON_MAX_WORDS: usize = 3;

/// Openers that recur across posts and read as a formula rather than a scene.
const STOCK_OPENERS: [&str; 12] = [
    "ai cũng biết",
    "ai cũng nói",
    "ai cũng nghĩ",
    "chúng ta đều biết",
    "chúng ta đều nghĩ",
    "bạn có biết",
    "bạn có bao giờ",
    "đã bao giờ bạn",
    "hãy tưởng tượng",
    "trong thế giới",
    "có một sự thật",
    "sự thật là",
];

/// Empty hype a caption should never carry.
const HYPE: [&str; 6] = [
    "cách mạng",
    "đột phá",
    "thay đổi mọi thứ",
    "tốt nhất việt nam",
    "vô song",
    "số một",
];

/// Empty transition phrases that pad an idea instead of advancing it.
const CLICHE: [&str; 5] = [
    "về cơ bản",
    "trong bối cảnh hiện nay",
    "có thể nói rằng",
    "không thể phủ nhận rằng",
    "một cách tổng quát",
];

/// The compiled static patterns; `None` only if a static pattern is invalid.
struct Patterns {
    /// The antithesis engine: fine once, a tell when a post leans on it.
    antithesis: [Regex; 3],
    /// An ordinal is a real enumeration, not the rule of three.
    ordinal: Regex,
    /// A leading conjunction belongs to the previous clause.
    leading_conjunction: Regex,
    /// A "but/tuy nhiên" clause is prose, not a list item.
    adversative: Regex,
    /// Required boilerplate that is not the post's own closing move.
    boilerplate: Regex,
}

static PATTERNS: LazyLock<Option<Patterns>> = LazyLock::new(|| -> Option<Patterns> {
    Some(Patterns {
        antithesis: [
            Regex::new(r"(?i)\bmà là\b").ok()?,
            Regex::new(r"(?i)\bkhông nằm ở\b").ok()?,
            Regex::new(r"(?i)\bkhông phải (?:là |hẳn )?[^.\n!?]{0,40}?mà\b").ok()?,
        ],
        ordinal: Regex::new(r"(?i)^\s*(?:thứ\b|một là|hai là|ba là|bốn là|năm là|\d+\s*[.)])")
            .ok()?,
        leading_conjunction: Regex::new(r"(?i)^\s*(?:và|hoặc|hay|and)\s+").ok()?,
        adversative: Regex::new(r"(?i)^\s*(?:nhưng|song|tuy nhiên)\b").ok()?,
        boilerplate: Regex::new(r"(?i)comment|^\s*nguồn\s*:").ok()?,
    })
});

fn warning(code: &str, message: String) -> LintWarning {
    LintWarning {
        code: code.to_string(),
        message,
    }
}

/// Lowercase and strip punctuation/whitespace, for fuzzy comparison.
fn norm(text: &str) -> String {
    let lowered = text.to_lowercase();
    let mut out = String::with_capacity(lowered.len());
    let mut pending_space = false;
    for character in lowered.chars() {
        if character.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(character);
        } else {
            pending_space = true;
        }
    }
    out
}

/// The stripped, non-empty lines of a text.
fn lines_of(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// The caption's opening line (under the masthead) — its first real move.
fn hook_of(caption: &str) -> String {
    lines_of(&without_masthead(caption))
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// The caption's last line that is not required boilerplate — its closing move.
fn closer_of(caption: &str, patterns: &Patterns) -> String {
    lines_of(&without_masthead(caption))
        .into_iter()
        .rfind(|line| !patterns.boilerplate.is_match(line))
        .unwrap_or_default()
}

/// The text's sentences, split on `.`, `!`, `?`, `…` and newlines.
fn sentences(text: &str) -> Vec<String> {
    text.split(['.', '!', '?', '…', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// True when a sentence lists 3+ short same-shape items (the rule of three).
fn is_tricolon(patterns: &Patterns, sentence: &str) -> bool {
    let parts: Vec<String> = sentence
        .split(',')
        .map(|part| {
            patterns
                .leading_conjunction
                .replace(part, "")
                .trim()
                .to_string()
        })
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() < 3 {
        return false;
    }
    if parts
        .iter()
        .any(|part| patterns.ordinal.is_match(part) || patterns.adversative.is_match(part))
    {
        return false;
    }
    parts
        .iter()
        .all(|part| norm(part).split_whitespace().count() <= TRICOLON_MAX_WORDS)
}

/// True when two lines read as the same move (exact or close).
fn similar(left: &str, right: &str) -> bool {
    let left = norm(left);
    let right = norm(right);
    if left.chars().count().min(right.chars().count()) < MIN_LINE {
        return false;
    }
    left == right || similarity(&left, &right) >= SIMILARITY
}

/// A `SequenceMatcher`-style ratio, computed from the longest common subsequence.
fn similarity(left: &str, right: &str) -> f64 {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let total = left.len() + right.len();
    if total == 0 {
        return 1.0;
    }
    let mut previous = vec![0_usize; right.len() + 1];
    let mut current = vec![0_usize; right.len() + 1];
    for character in &left {
        for (index, other) in right.iter().enumerate() {
            current[index + 1] = if character == other {
                previous[index] + 1
            } else {
                previous[index + 1].max(current[index])
            };
        }
        std::mem::swap(&mut previous, &mut current);
        current.fill(0);
    }
    let matched = previous[right.len()];
    2.0 * matched as f64 / total as f64
}

/// Advisory warnings for the AI tells in `caption` (empty when it reads clean).
#[must_use]
pub fn lint_caption(caption: &str, recent: &[String]) -> Vec<LintWarning> {
    let mut warnings: Vec<LintWarning> = Vec::new();
    let text = caption;
    if text.trim().is_empty() {
        return warnings;
    }
    let Some(patterns) = PATTERNS.as_ref() else {
        return warnings;
    };
    let recent: Vec<&str> = recent
        .iter()
        .map(String::as_str)
        .filter(|other| !other.trim().is_empty())
        .collect();

    let hook = hook_of(text);
    let closer = closer_of(text, patterns);

    if !hook.is_empty() && recent.iter().any(|other| similar(&hook, &hook_of(other))) {
        warnings.push(warning(
            "repeated-hook",
            format!("Mở bài trùng với một caption gần đây: “{hook}”. Đổi cách vào bài."),
        ));
    }
    if !closer.is_empty()
        && recent
            .iter()
            .any(|other| similar(&closer, &closer_of(other, patterns)))
    {
        warnings.push(warning(
            "repeated-closer",
            format!("Câu chốt trùng với một caption gần đây: “{closer}”. Đổi câu kết."),
        ));
    }

    let lowered = norm(&hook);
    if let Some(opener) = STOCK_OPENERS
        .iter()
        .find(|opener| lowered.starts_with(**opener))
    {
        warnings.push(warning(
            "stock-opener",
            format!("Mở bài bằng công thức quen: “{opener}…”. Vào thẳng một khoảnh khắc cụ thể."),
        ));
    }

    if patterns
        .antithesis
        .iter()
        .filter(|pattern| pattern.is_match(text))
        .count()
        >= 2
    {
        warnings.push(warning(
            "antithesis",
            "Câu đối lập “không phải X mà là Y” xuất hiện nhiều lần — giữ lại một lần cho đắt."
                .to_string(),
        ));
    }

    let body = without_masthead(text);
    let lengths: Vec<usize> = sentences(&body)
        .iter()
        .map(|sentence| norm(sentence).split_whitespace().count())
        .filter(|length| *length > 0)
        .collect();
    if lengths.len() >= MIN_SENTENCES {
        let shortest = lengths.iter().copied().min().unwrap_or(0);
        let longest = lengths.iter().copied().max().unwrap_or(0);
        if longest - shortest <= 3 {
            warnings.push(warning(
                "flat-rhythm",
                "Các câu dài gần bằng nhau — thử một câu ngắn, một câu dài, hoặc một câu cụt."
                    .to_string(),
            ));
        }
    }

    if sentences(&body)
        .iter()
        .any(|sentence| is_tricolon(patterns, sentence))
    {
        warnings.push(warning(
            "rule-of-three",
            "Ba vế liệt kê cùng hình dạng (“nhanh, gọn, chính xác”) — rút còn hai vế, hoặc chọn vế đắt nhất."
                .to_string(),
        ));
    }

    let normalized = norm(text);
    if let Some(phrase) = CLICHE.iter().find(|phrase| normalized.contains(**phrase)) {
        warnings.push(warning(
            "cliche",
            format!("Cụm chuyển ý vô nghĩa: “{phrase}”. Cắt thẳng vào ý."),
        ));
    }
    if let Some(word) = HYPE.iter().find(|word| normalized.contains(**word)) {
        warnings.push(warning("hype", format!("Tránh hype rỗng: “{word}”.")));
    }

    warnings
}

/// The caption past its leading masthead line, unchanged when it has none.
#[must_use]
pub fn without_masthead(caption: &str) -> String {
    let masthead = leading_masthead(caption);
    if masthead.is_empty() {
        return caption.to_string();
    }
    caption.find(&masthead).map_or_else(
        || caption.to_string(),
        |index| caption[index + masthead.len()..].to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAN: &str = "[Học cùng Atento]\n\nCuộc họp vừa bắt đầu.\n\nĐối tác hỏi một câu đơn giản về chi phí vận hành, và cả phòng im lặng. Không ai muốn nhận phần đó.\n\nKiến trúc không nằm ở chỗ vẽ ra bao nhiêu service. Nó nằm ở chỗ biết ai phải chịu trách nhiệm khi mọi thứ đổ vỡ, và điều đó thì không có bảng vẽ nào trả lời thay bạn được.";

    fn codes(caption: &str, recent: &[&str]) -> Vec<String> {
        let recent: Vec<String> = recent.iter().map(|other| (*other).to_string()).collect();
        lint_caption(caption, &recent)
            .into_iter()
            .map(|warning| warning.code)
            .collect()
    }

    #[test]
    fn empty_caption_has_no_warnings() {
        assert_eq!(lint_caption("", &[]), Vec::new());
        assert_eq!(lint_caption("   ", &[]), Vec::new());
    }

    #[test]
    fn a_varied_caption_has_no_warnings() {
        assert_eq!(lint_caption(CLEAN, &[]), Vec::new());
    }

    #[test]
    fn every_warning_carries_a_code_and_message() {
        let warnings = lint_caption("Ai cũng biết điều này rồi.\n\nThân bài.", &[]);
        let Some(first) = warnings.first() else {
            panic!("expected at least one warning");
        };
        assert!(!first.code.is_empty() && !first.message.is_empty());
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.code.is_empty() && !warning.message.is_empty())
        );
    }

    #[test]
    fn flags_a_stock_opener() {
        assert!(
            codes("Ai cũng biết điều này rồi.\n\nThân bài.", &[])
                .contains(&"stock-opener".to_string())
        );
    }

    #[test]
    fn flags_the_antithesis_engine() {
        let caption =
            "Đó không phải là vấn đề tốc độ, mà là vấn đề niềm tin.\n\nCái khó không nằm ở code.";
        assert!(codes(caption, &[]).contains(&"antithesis".to_string()));
    }

    #[test]
    fn one_antithesis_is_not_enough() {
        let caption = "Cái khó không nằm ở code.\n\nThân bài dài hơn hẳn.";
        assert!(!codes(caption, &[]).contains(&"antithesis".to_string()));
    }

    #[test]
    fn flags_a_flat_rhythm() {
        let caption = ["Một câu dài đúng bốn từ."; 5].join("\n");
        assert!(codes(&caption, &[]).contains(&"flat-rhythm".to_string()));
    }

    #[test]
    fn flags_empty_hype() {
        let caption =
            "Đây là một cuộc cách mạng.\n\nMột câu dài hơn hẳn để nhịp không đều chút nào.";
        assert!(codes(caption, &[]).contains(&"hype".to_string()));
    }

    #[test]
    fn flags_the_rule_of_three() {
        assert!(codes("Nó nhanh, gọn, chính xác.", &[]).contains(&"rule-of-three".to_string()));
    }

    #[test]
    fn an_ordinal_list_is_not_a_tricolon() {
        let caption = "Thứ nhất, thứ hai, thứ ba — ba điều mình học được sau nhiều năm.";
        assert!(!codes(caption, &[]).contains(&"rule-of-three".to_string()));
    }

    #[test]
    fn prose_with_commas_is_not_a_tricolon() {
        let caption = "Đối tác hỏi về chi phí, rồi im lặng, và cả phòng nhìn nhau.";
        assert!(!codes(caption, &[]).contains(&"rule-of-three".to_string()));
    }

    #[test]
    fn a_but_clause_is_not_a_tricolon() {
        let caption = "Nghe hiển nhiên, nhưng thú thật, mình thấy đúng.";
        assert!(!codes(caption, &[]).contains(&"rule-of-three".to_string()));
    }

    #[test]
    fn flags_a_cliche_transition() {
        let caption = "Về cơ bản, vấn đề nằm ở chỗ khác hẳn điều mình tưởng.";
        assert!(codes(caption, &[]).contains(&"cliche".to_string()));
    }

    #[test]
    fn flags_a_repeated_hook() {
        let recent = ["[Học cùng Atento]\n\nCuộc họp vừa bắt đầu.\n\nThân bài hoàn toàn khác."];
        let caption = "[Học cùng Atento]\n\nCuộc họp vừa bắt đầu.\n\nMột thân bài khác nữa.";
        assert!(codes(caption, &recent).contains(&"repeated-hook".to_string()));
    }

    #[test]
    fn flags_a_repeated_closer() {
        let recent = ["Mở bài một.\n\nCái khó không nằm ở tốc độ."];
        let caption = "Mở bài khác hẳn.\n\nCái khó không nằm ở tốc độ.";
        assert!(codes(caption, &recent).contains(&"repeated-closer".to_string()));
    }

    #[test]
    fn the_required_cta_is_not_a_closer() {
        let cta = "\n\nĐọc bài gốc đầy đủ tại comment.";
        let recent = [format!("Mở bài một.\n\nChuyện con số thì để sau.{cta}")];
        let caption = format!("Mở bài hai.\n\nNên mình vẫn giữ nền tảng mở.{cta}");
        let recent: Vec<&str> = recent.iter().map(String::as_str).collect();
        assert!(!codes(&caption, &recent).contains(&"repeated-closer".to_string()));
    }

    #[test]
    fn the_source_credit_is_not_a_closer() {
        let credit = "\n\nNguồn: Sean Goedecke — \"Some post\".";
        let recent = [format!("Mở bài một.\n\nChuyện con số thì để sau.{credit}")];
        let caption = format!("Mở bài hai.\n\nNên mình vẫn giữ nền tảng mở.{credit}");
        let recent: Vec<&str> = recent.iter().map(String::as_str).collect();
        assert!(!codes(&caption, &recent).contains(&"repeated-closer".to_string()));
    }

    #[test]
    fn a_real_closer_still_flags_above_the_credit_line() {
        let credit = "\n\nNguồn: Sean Goedecke — \"Some post\".";
        let recent = [format!(
            "Mở bài một.\n\nCái khó không nằm ở tốc độ.{credit}"
        )];
        let caption = format!("Mở bài hai.\n\nCái khó không nằm ở tốc độ.{credit}");
        let recent: Vec<&str> = recent.iter().map(String::as_str).collect();
        assert!(codes(&caption, &recent).contains(&"repeated-closer".to_string()));
    }

    #[test]
    fn short_lines_are_not_compared() {
        let recent = ["Ok."];
        assert!(
            !codes("Ok.\n\nMột thân bài dài hơn hẳn ở đây.", &recent)
                .contains(&"repeated-hook".to_string())
        );
    }
}
