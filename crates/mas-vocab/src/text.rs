//! Making text from the space safe to show to people.

/// Whether a character can change how the text around it is displayed: control characters,
/// line and paragraph separators, marks that reorder text and characters without a glyph.
fn misleads(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
            | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{feff}' | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}')
}

/// Text that somebody else wrote, safe within a line of output: it cannot end the line,
/// colour or move anything, or reorder what stands next to it. Whatever could is written as an
/// escape, so that it shows.
pub fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if misleads(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Like [`one_line`], but keeps line breaks and tabs. Only for text that is set apart from
/// the program's own lines, for example by indentation: anybody can write a line that looks
/// like one of those.
pub fn block(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if misleads(c) && !matches!(c, '\n' | '\t') {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_leaves_its_line_or_reorders_it() {
        let nasty = "a\nb\tc\r\u{1b}[2J\u{202e}d\u{2066}\u{200b}\u{85}\u{2028}";
        let line = one_line(nasty);
        assert_eq!(
            line,
            "a\\nb\\tc\\r\\u{1b}[2J\\u{202e}d\\u{2066}\\u{200b}\\u{85}\\u{2028}"
        );
        assert_eq!(block("a\n\tb\u{1b}\r"), "a\n\tb\\u{1b}\\r");
        for same in ["", "plain text", "ünï çødé 日本", "עברית"] {
            assert_eq!(one_line(same), same);
        }
    }
}
