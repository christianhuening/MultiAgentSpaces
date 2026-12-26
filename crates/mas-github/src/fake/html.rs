//! What the simulated GitHub shows of a text: a small part of what GitHub does with Markdown.
//!
//! It knows paragraphs with line breaks, lists, fenced code, code in a line, HTML comments and
//! definitions. The last two do not show. Everything else is shown as it was written.

/// The text of an issue or comment as HTML, in the form that GitHub gives it.
pub(super) fn html(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let mut lines = text.lines().peekable();
    let mut html = String::new();
    while let Some(line) = lines.next() {
        let ticks = line.len() - line.trim_start_matches('`').len();
        if line.trim().is_empty() || is_definition(line) {
            continue;
        } else if line.starts_with("<!--") {
            // It ends with the line that has its end, or never.
            let mut line = Some(line);
            while line.is_some_and(|l| !l.contains("-->")) {
                line = lines.next();
            }
        } else if ticks >= 3 {
            let is_end = |l: &str| l.len() >= ticks && l.bytes().all(|b| b == b'`');
            let code = lines.by_ref().take_while(|l| !is_end(l));
            let code: String = code.map(|l| format!("{}\n", escaped(l))).collect();
            html +=
                "<div class=\"snippet-clipboard-content notranslate\"><pre class=\"notranslate\">";
            html += &format!("<code class=\"notranslate\">{code}</code></pre></div>\n");
        } else if let Some((list, first)) = entry(line) {
            html += &format!("<{list} dir=\"auto\">\n<li>{}</li>\n", inline(first));
            while let Some((_, next)) = lines.peek().and_then(|l| entry(l)) {
                html += &format!("<li>{}</li>\n", inline(next));
                lines.next();
            }
            html += &format!("</{list}>\n");
        } else {
            let mut part = vec![inline(line)];
            let ends =
                |l: &str| l.trim().is_empty() || ["<!--", "```"].iter().any(|s| l.starts_with(s));
            while let Some(next) = lines.next_if(|l| !ends(l) && entry(l).is_none()) {
                part.push(inline(next));
            }
            html += &format!("<p dir=\"auto\">{}</p>\n", part.join("<br>\n"));
        }
    }
    html
}

/// Whether the line only says where links lead to: `[a]: https://example.org "title"`.
fn is_definition(line: &str) -> bool {
    let end = line.strip_prefix('[').and_then(|l| l.split_once("]: "));
    end.is_some_and(|(name, _)| !name.contains(']'))
}

/// The kind of list and the text, if the line is an entry of one.
fn entry(line: &str) -> Option<(&'static str, &str)> {
    if let Some(text) = line.strip_prefix("- ").or(line.strip_prefix("* ")) {
        return Some(("ul", text));
    }
    let (number, text) = line.split_once(". ")?;
    let is_number = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    is_number.then_some(("ol", text))
}

/// A line of text with code and comments in it.
fn inline(line: &str) -> String {
    let mut html = String::new();
    let mut rest = line;
    while let Some(at) = rest.find(['`', '<']) {
        let (before, from) = rest.split_at(at);
        html += &escaped(before);
        let code = from[1..].split_once('`').filter(|_| from.starts_with('`'));
        let comment = from.strip_prefix("<!--").and_then(|c| c.split_once("-->"));
        if let Some((code, after)) = code {
            html += &format!("<code class=\"notranslate\">{}</code>", escaped(code));
            rest = after;
        } else if let Some((_, after)) = comment {
            rest = after;
        } else {
            html += &escaped(&from[..1]);
            rest = &from[1..];
        }
    }
    html + &escaped(rest)
}

fn escaped(text: &str) -> String {
    let text = text.replace('&', "&amp;").replace('<', "&lt;");
    text.replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visible::markdown;

    #[test]
    fn a_text_comes_back_without_what_does_not_show() {
        for same in [
            "",
            "Members\npay `less` & <more>.\n\n- a\n- `b`\n\n1. c\n2. d",
            "It fails:\n\n```\n<!-- a -->\n\n    [b]: `c`\n```\n\nSee `<!--`.",
            "```\nwithout an end\n```",
        ] {
            assert_eq!(markdown(&html(same)), same);
        }
        for (text, shown) in [
            ("a <!-- b --> c <!-- d", "a c <!-- d"),
            ("<!-- a -->\nb\n<!-- c\n\nd", "b"),
            ("[//]: # (a)\nb\r\nc", "b\nc"),
            ("```rust\na\n", "```\na\n```"),
        ] {
            assert_eq!(markdown(&html(text)), shown);
        }
    }
}
