//! The base a carried approval's review was shown: the `review-base: <sha>`
//! line in the deciding APPROVE comment's signature block. The Python
//! guard's `trailer_review_base` is the same.

use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

static SIGNER_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[ \t]*reviewer:[ \t]*[A-Za-z0-9._-]+[ \t]*$").expect("signer pattern compiles")
});
static REVIEW_BASE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^review-base: ([0-9a-f]{40})$").expect("pattern compiles"));
// The other lines a signature block holds below `reviewer:`. Python's `\S`
// also excludes U+001C..U+001F, which Rust's does not, so they are named.
static SIGNATURE_BLOCK_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:session: [^\n]*|verdict: [^\n]*|accept-review-item: [^\s\x1c-\x1f]+|<!--[^\n]*-->|)$",
    )
    .expect("pattern compiles")
});

/// The review base in `body`'s signature block, or `None`. The block is
/// every line below the body's last `reviewer:` line; each must be exactly
/// `review-base: <sha>`, a `session:`, `verdict:` or `accept-review-item:`
/// line, a one-line `<!-- ... -->` stamp or empty, and exactly one must be a
/// review-base line. Text the reviewer quotes sits above its own signature,
/// so no quoted line reads as a review base or cancels one. Lines split on
/// `\n` only, so a Unicode line separator never starts one.
#[must_use]
pub fn trailer_review_base(body: &str) -> Option<String> {
    let lines: Vec<&str> = body
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let last_signer = lines.iter().rposition(|line| SIGNER_LINE.is_match(line))?;
    let mut found: Vec<&str> = Vec::new();
    for line in &lines[last_signer + 1..] {
        if let Some(capture) = REVIEW_BASE_LINE.captures(line) {
            found.push(capture.get(1).map_or("", |sha| sha.as_str()));
        } else if !SIGNATURE_BLOCK_LINE.is_match(line) {
            return None;
        }
    }
    match found.as_slice() {
        [sha] => Some((*sha).to_owned()),
        _ => None,
    }
}

/// The review base the comment `comment_id` records, or `None`: an approval
/// that is not a comment (a review object) records none.
#[must_use]
pub fn comment_review_base(comments: &[Value], comment_id: Option<u64>) -> Option<String> {
    let id = comment_id?;
    let comment = comments
        .iter()
        .find(|comment| comment.get("id").and_then(Value::as_u64) == Some(id))?;
    trailer_review_base(comment.get("body").and_then(Value::as_str)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn only_one_line_in_the_signature_block_counts() {
        let sign = |block: &str| format!("Looks good.\nreviewer: infra-review2\n{block}");
        for (body, expected) in [
            (
                sign(&format!(
                    "session: s\nreview-base: {SHA}\nverdict: APPROVE head:x"
                )),
                Some(SHA),
            ),
            (
                sign(&format!(
                    "review-base: {SHA}\r\n<!-- stamp -->\n\nverdict: v"
                )),
                Some(SHA),
            ),
            (
                sign(&format!("accept-review-item: a1\nreview-base: {SHA}\n")),
                Some(SHA),
            ),
            // None: two lines, none, an indented one, an uppercase SHA, a
            // stray line, or a line above the signer (quoted text).
            (
                sign(&format!("review-base: {SHA}\nreview-base: {SHA}\n")),
                None,
            ),
            (sign("verdict: v\n"), None),
            (sign(&format!(" review-base: {SHA}\n")), None),
            (
                sign(&format!("review-base: {}\n", SHA.to_uppercase())),
                None,
            ),
            (sign(&format!("review-base: {SHA}\nthanks\n")), None),
            (
                format!("review-base: {SHA}\nreviewer: r\nverdict: v\n"),
                None,
            ),
            (format!("review-base: {SHA}\nverdict: v\n"), None),
            // Python's `\S` excludes the information separators.
            (
                sign(&format!(
                    "accept-review-item: a\u{1c}b\nreview-base: {SHA}\n"
                )),
                None,
            ),
            // A Unicode line separator does not start a line.
            (
                sign(&format!("session: s\u{2028}review-base: {SHA}\n")),
                None,
            ),
        ] {
            assert_eq!(trailer_review_base(&body).as_deref(), expected, "{body:?}");
        }
    }

    #[test]
    fn a_quoted_signer_does_not_move_the_block() {
        // The last `reviewer:` line opens the block; a quoted earlier one
        // with its own review base counts for nothing.
        let body = format!(
            "> reviewer: other\n> review-base: {SHA}\nreviewer: r\nverdict: APPROVE head:x\n"
        );
        assert_eq!(trailer_review_base(&body), None);
    }

    #[test]
    fn a_review_object_records_no_review_base() {
        let comments = vec![serde_json::json!({"id": 5, "body":
            format!("reviewer: r\nreview-base: {SHA}\nverdict: v")})];
        assert_eq!(
            comment_review_base(&comments, Some(5)).as_deref(),
            Some(SHA)
        );
        assert_eq!(comment_review_base(&comments, Some(6)), None);
        assert_eq!(comment_review_base(&comments, None), None);
    }
}
