//! Text that is safe to hand to rusty_ytdl's search.
//!
//! 🪤 rusty_ytdl builds its search request by pasting the query into a JSON
//! string with `format!` and then `unwrap`s the parse (`search/youtube.rs`).
//! A `"`, a `\` or any control character in the query (a pasted line break is
//! the usual one) makes that parse fail, and the `unwrap` panics the task: a
//! `/play` dies with its reply stuck on "loading…", and autocomplete panics on
//! every keystroke. Every query that reaches `YouTube::search`,
//! `YouTube::search_one` or `YouTube::suggestion` goes through here first.

/// `text` with every `"`, `\` and control character turned into a space, runs
/// of whitespace collapsed to one space, and the ends trimmed.
#[must_use]
pub fn search_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let c = if c == '"' || c == '\\' || c.is_control() || c.is_whitespace() {
            ' '
        } else {
            c
        };
        if c == ' ' && (out.is_empty() || out.ends_with(' ')) {
            continue;
        }
        out.push(c);
    }
    out.truncate(out.trim_end().len());
    out
}

#[cfg(test)]
mod tests {
    use super::search_text;

    #[test]
    fn a_pasted_line_break_becomes_a_space() {
        assert_eq!(
            search_text("My Likes\nhttps://music.amazon.com/user-playlists/abc"),
            "My Likes https://music.amazon.com/user-playlists/abc"
        );
    }

    #[test]
    fn quotes_backslashes_and_control_characters_are_removed() {
        assert_eq!(
            search_text("say \"hi\"\\now\t\r\n\u{0}\u{1f}!"),
            "say hi now !"
        );
    }

    #[test]
    fn the_result_is_always_a_valid_json_string_body() {
        for raw in [
            "a\nb",
            "\"",
            "\\",
            "tab\there",
            "\u{7f}del",
            "  spaced   out  ",
            "",
        ] {
            let body = format!(r#"{{"query": "{}"}}"#, search_text(raw));
            assert!(
                serde_json::from_str::<serde::de::IgnoredAny>(&body).is_ok(),
                "{raw:?} -> {body}"
            );
        }
    }

    /// The cause, pinned: pasted raw, a line break is not a valid JSON string.
    #[test]
    fn the_raw_text_is_what_broke_the_request_body() {
        let body = format!(
            r#"{{"query": "{}"}}"#,
            "My Likes\nhttps://example.com".replace("\\n", "\n")
        );
        assert!(serde_json::from_str::<serde::de::IgnoredAny>(&body).is_err());
    }

    #[test]
    fn ordinary_text_is_untouched() {
        assert_eq!(
            search_text("Sophie Hunter – Cups 2 (é ü 日本)"),
            "Sophie Hunter – Cups 2 (é ü 日本)"
        );
    }
}
