//! Rules for text that arrives from outside: stream titles, catalog names, client ids.

/// Control characters (including ESC) and invisible formatting that can reorder or hide text:
/// bidi overrides and isolates, zero-width characters, the byte order mark.
pub fn is_unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{61c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

/// Longest title, artist or album shown to a client.
pub const MAX_TITLE_CHARS: usize = 256;

/// Longest id a source may hand out.
pub const MAX_ID_BYTES: usize = 512;

/// An id that is safe to pass around: sized, and free of control and bidi characters.
pub fn is_valid_id(id: &str) -> bool {
    id.len() <= MAX_ID_BYTES && !id.chars().any(is_unsafe_char)
}

/// Marks that stay with the character before them: a cut must not separate them from it.
fn is_extender(c: char) -> bool {
    matches!(
        c,
        '\u{300}'..='\u{36f}'
            | '\u{1ab0}'..='\u{1aff}'
            | '\u{1dc0}'..='\u{1dff}'
            | '\u{20d0}'..='\u{20ff}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{fe20}'..='\u{fe2f}'
            | '\u{1f3fb}'..='\u{1f3ff}'
    )
}

/// Text from outside made safe to show and to hand to a model: control characters (newlines and
/// tabs become spaces) and bidi or zero-width characters are removed and the length is capped at
/// [`MAX_TITLE_CHARS`].
pub fn clean_text(text: &str) -> String {
    clean_text_max(text, MAX_TITLE_CHARS)
}

/// [`clean_text`] with another cap. The cut is made on a character boundary and never leaves a
/// combining mark, variation selector or emoji modifier cut off from the character it belongs to.
pub fn clean_text_max(text: &str, max: usize) -> String {
    // Leading spaces are dropped before the cap, so they cannot eat into it. A few characters
    // past the cap are kept to see what follows the cut.
    let mut chars: Vec<char> = text
        .chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if is_unsafe_char(c) => None,
            c => Some(c),
        })
        .skip_while(|c| c.is_whitespace())
        .take(max + 8)
        .collect();
    if chars.len() > max {
        let mut cut = max;
        while cut > 0 && is_extender(chars[cut]) {
            cut -= 1;
        }
        chars.truncate(cut);
    }
    chars.into_iter().collect::<String>().trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_lose_escape_bidi_and_control_characters_and_are_capped() {
        assert_eq!(
            clean_text("\u{1b}[31mRed\u{1b}[0m \u{202e}evil\u{200b}"),
            "[31mRed[0m evil"
        );
        assert_eq!(
            clean_text("line one\nline two\ttab"),
            "line one line two tab"
        );
        assert_eq!(clean_text("  plain  "), "plain");
        assert_eq!(
            clean_text("Sigur R\u{f3}s \u{2014} \u{30c6}\u{30b9}\u{30c8}"),
            "Sigur R\u{f3}s \u{2014} \u{30c6}\u{30b9}\u{30c8}"
        );
        assert_eq!(clean_text("\u{61c}Tag\u{e0041}\u{e007f}s \u{200d}"), "Tags");
        assert_eq!(clean_text(&format!("{}title", " ".repeat(300))), "title");
        // The cut does not strand a combining mark: the base character goes with it.
        let accented = format!(
            "{}e\u{301}{}",
            "a".repeat(MAX_TITLE_CHARS - 1),
            "b".repeat(20)
        );
        assert_eq!(clean_text(&accented), "a".repeat(MAX_TITLE_CHARS - 1));
        assert!(is_valid_id("radio:abc"));
        assert!(!is_valid_id("radio:\u{202e}"));
        assert!(!is_valid_id(&"x".repeat(MAX_ID_BYTES + 1)));
        let long = "a".repeat(5017);
        assert_eq!(clean_text(&long).chars().count(), MAX_TITLE_CHARS);
    }
}
