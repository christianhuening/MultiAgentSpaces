//! Making text by agents safe to publish under the account of the bridge (section 14.7).
//!
//! Whoever steers an agent must not be able to notify people, close or link issues, give orders
//! to other bots or hide something in the name of that account, nor to swallow what the bridge
//! writes around the text.
//!
//! The text is not searched for what is known to be harmful. It is written anew: fenced blocks,
//! code within a line, web addresses, list markers, headings, quotes and emphasis keep their
//! meaning, everything else is escaped and shows as it was written. No code is copied into the
//! line it stands in as Markdown, since in a table a `|` would end it and set free what follows.

use std::fmt::Write;

use mas_vocab::one_line;

/// Most characters in the text of an issue or comment.
pub const MAX_BODY: usize = 65_536;
/// Most characters in the title of an issue.
const MAX_TITLE: usize = 256;

/// Invisible, and what follows it is no name or number of what stands before.
const BREAK: &str = "&#8203;";
const LEFT_OUT: &str = "\n\n*(The rest is left out.)*";

/// Length as GitHub counts it, or more: characters outside of Unicode's first plane count twice.
pub fn size(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The beginning of a text that has at most `max` characters by [`size`].
fn clip(text: &str, max: usize) -> &str {
    let mut left = max;
    let end = text.char_indices().find(|(_, c)| {
        let fits = c.len_utf16() <= left;
        left = left.saturating_sub(c.len_utf16());
        !fits
    });
    end.map_or(text, |(at, _)| &text[..at])
}

/// A text of many lines, as Markdown with at most `max` characters. It has to stand between
/// empty lines.
pub fn block(text: &str, max: usize) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = mas_vocab::block(&text);
    let mut taken = text.as_str();
    loop {
        let mut out = render(taken.trim_end());
        if taken.len() < text.len() {
            out.push_str(LEFT_OUT);
        }
        if size(&out) <= max || taken.is_empty() {
            return out;
        }
        // Escapes take more room than what they stand for, so how much fits has to be tried.
        let fewer = size(taken).min(max) * 3 / 4;
        taken = clip(taken, fewer);
    }
}

/// A text to stand within a line of the bridge's own, as Markdown without any formatting but
/// code. At most `max` characters of the text are taken.
pub fn line(text: &str, max: usize) -> String {
    let mut out = String::new();
    inline(&short(text, max), "", true, &mut out);
    out
}

/// A text as title of an issue, which is not Markdown.
pub fn title(text: &str) -> String {
    let mut out = String::new();
    let text = one_line(&words(text));
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        let next = chars.peek().copied().unwrap_or(' ');
        if c == '@' && names(next) || c == '#' && next.is_ascii_digit() {
            out.push('\u{200b}');
        }
    }
    if out.is_empty() {
        out.push_str("(no title)");
    }
    shortened(&out, MAX_TITLE)
}

fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn short(text: &str, max: usize) -> String {
    one_line(&shortened(&words(text), max))
}

fn shortened(text: &str, max: usize) -> String {
    if size(text) <= max {
        return text.to_owned();
    }
    format!("{}…", clip(text, max.saturating_sub(1)))
}

/// Whether an account or team can begin with the character.
fn names(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

fn render(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    let mut rest = text;
    while !rest.is_empty() {
        let (line, after) = rest.split_once('\n').unwrap_or((rest, ""));
        rest = after;
        match fence(line) {
            Some((mark, length)) => rest = fenced(line, mark, length, rest, &mut out),
            None => prose(line, rest, &mut out),
        }
        out.push('\n');
    }
    out.truncate(out.trim_end().len());
    out
}

/// The character and length of a fence, if the line opens a fenced block.
fn fence(line: &str) -> Option<(char, usize)> {
    let line = line.trim_start();
    let mark = line.chars().next().filter(|c| "`~".contains(*c))?;
    let info = line.trim_start_matches(mark);
    let length = line.len() - info.len();
    (length >= 3 && !(mark == '`' && info.contains('`'))).then_some((mark, length))
}

/// Writes a fenced block in a fence of its own that nothing in it can close, and that is closed
/// even if the text forgot to. What the opening line says about the language is dropped, as some
/// make GitHub draw or embed the content. Returns what comes after the block.
fn fenced<'a>(open: &str, mark: char, length: usize, rest: &'a str, out: &mut String) -> &'a str {
    let closes = |line: &str| {
        let line = line.trim();
        line.len() >= length && line.chars().all(|c| c == mark)
    };
    let mut after = rest;
    let mut lines = Vec::new();
    while !after.is_empty() {
        let (line, next) = after.split_once('\n').unwrap_or((after, ""));
        after = next;
        if closes(line) {
            break;
        }
        lines.push(line);
    }
    let longest = lines.iter().map(|line| longest_run(line)).max();
    let own = "`".repeat(longest.unwrap_or(0).max(2) + 1);
    let indent = open.len() - open.trim_start().len();
    out.push_str(&own);
    out.push('\n');
    for line in lines {
        let white = line.len() - line.trim_start().len();
        let line = line.get(indent.min(white)..).unwrap_or(line);
        if is_order(line) {
            out.push(' ');
        }
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&own);
    after
}

/// Length of the longest run of backticks.
fn longest_run(line: &str) -> usize {
    let runs = line.split(|c| c != '`').map(str::len);
    runs.max().unwrap_or(0)
}

/// Whether a line looks like `/approve`, which bots obey that go by who wrote a comment.
fn is_order(line: &str) -> bool {
    let name = line.strip_prefix('/');
    name.is_some_and(|name| name.starts_with(|c: char| c.is_ascii_alphabetic()))
}

/// One line that is not in a fenced block.
fn prose(line: &str, following: &str, out: &mut String) {
    let mut text = line.trim_start();
    // With four columns it would be a block of code, which shows escapes as they are.
    let indent = line.chars().count() - text.chars().count();
    out.push_str(&"   "[..indent.min(3)]);
    while let Some(quoted) = text.strip_prefix('>') {
        out.push_str("> ");
        text = quoted.trim_start();
    }
    let text = match list_marker(text) {
        Some(length) => {
            let (marker, item) = text.split_at(length);
            out.push_str(marker);
            out.push(' ');
            item.trim_start()
        }
        None => text,
    };
    if is_order(text) {
        out.push('\\');
    }
    inline(text, following, false, out);
}

/// Length of the marker with which an item of a list begins.
fn list_marker(line: &str) -> Option<usize> {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let marks: &[char] = if digits == 0 {
        &['-', '*', '+']
    } else {
        &['.', ')']
    };
    let rest = line.get(digits..)?.strip_prefix(marks)?;
    (digits <= 9 && rest.starts_with([' ', '\t'])).then_some(digits + 1)
}

/// Writes text within a line. With `strict` it keeps no formatting and no links, so that it can
/// stand in the text of a link. `following` are the lines after it.
fn inline(text: &str, following: &str, strict: bool, out: &mut String) {
    let mut rest = text;
    let mut before = ' ';
    while let Some(c) = rest.chars().next() {
        let whole = rest;
        rest = &rest[c.len_utf8()..];
        let next = rest.chars().next().unwrap_or(' ');
        if c.is_alphanumeric() {
            if !strict && !before.is_alphanumeric() {
                if let Some(url) = web_address(whole) {
                    // Between these marks it ends where it is to end.
                    let _ = write!(out, "<{url}>");
                    rest = &whole[url.len()..];
                    before = '>';
                    continue;
                }
            }
            let word = whole.split(|c: char| !c.is_alphanumeric()).next();
            let word = word.unwrap_or_default();
            rest = &whole[word.len()..];
            before = 'x';
            if closes_issues(word) && leads_to_address(rest, following) {
                let (first, others) = word.split_at(c.len_utf8());
                let _ = write!(out, "{first}{BREAK}{others}");
            } else {
                out.push_str(word);
            }
            let number = |rest: &str| rest.starts_with(|c: char| c.is_ascii_digit());
            if word.eq_ignore_ascii_case("gh") && rest.strip_prefix('-').is_some_and(number) {
                rest = &rest[1..];
                let _ = write!(out, "-{BREAK}");
                before = '-';
            }
            continue;
        }
        before = c;
        match c {
            '`' => match code(whole) {
                Some((content, length)) => {
                    out.push_str("<code>");
                    encoded(content, out);
                    out.push_str("</code>");
                    rest = &whole[length..];
                }
                None => {
                    let run = whole.len() - whole.trim_start_matches('`').len();
                    out.push_str(&"\\`".repeat(run));
                    rest = &whole[run..];
                }
            },
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '\\' | '[' | ']' | '|' | '~' | '$' => {
                out.push('\\');
                out.push(c);
            }
            '*' | '_' | '>' | '!' if strict => {
                out.push('\\');
                out.push(c);
            }
            '@' if names(next) => {
                let _ = write!(out, "@{BREAK}");
            }
            '#' if next.is_ascii_digit() => {
                let _ = write!(out, "#{BREAK}");
            }
            // GitHub makes links of these by itself, and of all that stands directly behind.
            ':' if rest.starts_with("//") => {
                let _ = write!(out, ":{BREAK}");
            }
            '.' if ends_with_www(out) => {
                let _ = write!(out, "{BREAK}.");
            }
            _ => out.push(c),
        }
    }
}

fn ends_with_www(out: &str) -> bool {
    let end = out.len().checked_sub(3).and_then(|at| out.get(at..));
    end.is_some_and(|end| end.eq_ignore_ascii_case("www"))
}

/// Code between backticks at the beginning of a text, and the length of all of it.
fn code(text: &str) -> Option<(&str, usize)> {
    let run = text.len() - text.trim_start_matches('`').len();
    let mut at = run;
    loop {
        at += text.get(at..)?.find('`')?;
        let rest = text.get(at..)?;
        let end = rest.len() - rest.trim_start_matches('`').len();
        if end == run {
            let content = &text[run..at];
            return (!content.trim().is_empty()).then_some((content, at + end));
        }
        at += end;
    }
}

/// Writes text of which no character has a meaning in Markdown.
fn encoded(text: &str, out: &mut String) {
    for c in text.chars() {
        if c.is_ascii_punctuation() {
            let _ = write!(out, "&#{};", u32::from(c));
        } else {
            out.push(c);
        }
    }
}

/// The address with which a text begins.
fn web_address(text: &str) -> Option<&str> {
    let lower = |scheme: &str| {
        let start = text.get(..scheme.len());
        start.is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    };
    let scheme = ["https://", "http://"].into_iter().find(|s| lower(s))?;
    let ends = |c: char| c.is_whitespace() || c.is_control() || "<>\"`'[]{}|\\^".contains(c);
    let mut address = text.split(ends).next()?;
    // What ends a sentence or a bracket around the address is not part of it.
    loop {
        let closed = address.matches('(').count() >= address.matches(')').count();
        let shorter = match address.chars().last()? {
            '.' | ',' | ':' | ';' | '!' | '?' | '*' | '_' | '~' => address.len() - 1,
            ')' if !closed => address.len() - 1,
            _ => break,
        };
        address = &address[..shorter];
    }
    let host = address.get(scheme.len()..)?;
    host.starts_with(|c: char| c.is_alphanumeric())
        .then_some(address)
}

/// The words with which GitHub closes the issue named after them, or marks one as a duplicate of
/// it, which takes the last two.
fn closes_issues(word: &str) -> bool {
    const WORDS: [&str; 11] = [
        "close",
        "closes",
        "closed",
        "fix",
        "fixes",
        "fixed",
        "resolve",
        "resolves",
        "resolved",
        "duplicate",
        "of",
    ];
    WORDS.iter().any(|w| w.eq_ignore_ascii_case(word))
}

/// Whether the next word is a web address. Those written `#12` or `GH-12` are broken anyway.
fn leads_to_address(rest: &str, following: &str) -> bool {
    let mut chars = rest.chars().chain(['\n']).chain(following.chars());
    let first = chars.find(|c| c.is_alphanumeric());
    let word: String = first.into_iter().chain(chars.take(3)).collect();
    word.eq_ignore_ascii_case("http")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: usize = MAX_BODY;

    #[test]
    fn what_is_harmless_stays_readable() {
        let text = "# What I found\n\nThe price is **wrong** in `cart.rs`:\n\n- one\n  - two\n\
                    1. three\n\n> quoted, see https://docs.rs/x_y/?a=1&b=2#z.\n";
        assert_eq!(
            block(text, ALL),
            "# What I found\n\nThe price is **wrong** in <code>cart&#46;rs</code>:\n\n- one\n  - \
             two\n1. three\n\n> quoted, see <https://docs.rs/x_y/?a=1&b=2#z>."
        );
        let code = "before\n```rust\nfn f(v: Vec<T>) { /* `x` */ }\n```\nafter";
        assert_eq!(
            block(code, ALL),
            "before\n```\nfn f(v: Vec<T>) { /* `x` */ }\n```\nafter"
        );
    }

    #[test]
    fn nobody_is_called_and_nothing_is_closed() {
        for (text, safe) in [
            ("@bob, @acme/team", "@&#8203;bob, @&#8203;acme/team"),
            ("a@b.example @ home", "a@&#8203;b.example @ home"),
            // Written differently, it would be the same to GitHub.
            (
                "&#64;bob &commat;bob",
                "&amp;#&#8203;64;bob &amp;commat;bob",
            ),
            ("\\@bob", "\\\\@&#8203;bob"),
            ("Fixes #12", "Fixes #&#8203;12"),
            ("closes: acme/shop#12", "closes: acme/shop#&#8203;12"),
            ("fix gh-12", "fix gh-&#8203;12"),
            (
                "Resolves\nhttps://h.example/a/b/issues/1",
                "R&#8203;esolves\n<https://h.example/a/b/issues/1>",
            ),
            (
                "Duplicate of **https://h.example/a/b/issues/1**",
                "Duplicate o&#8203;f **<https://h.example/a/b/issues/1>**",
            ),
            ("ftp://a.b/@c", "ftp:&#8203;//a.b/@&#8203;c"),
            ("www.a.b/`c", "www&#8203;.a.b/\\`c"),
            ("/approve", "\\/approve"),
            ("```\n/approve\n```", "```\n /approve\n```"),
            ("```\n/usr/bin\n```", "```\n /usr/bin\n```"),
        ] {
            assert_eq!(block(text, ALL), safe, "{text}");
        }
    }

    #[test]
    fn nothing_is_hidden_and_nothing_swallows_what_follows() {
        for (text, safe) in [
            ("<!-- mas:status x -->", "&lt;!-- mas:status x --&gt;"),
            ("<details><pre>", "&lt;details>&lt;pre>"),
            (
                "[good](https://bad.example)",
                "\\[good\\](<https://bad.example>)",
            ),
            (
                "![](https://bad.example/x.png)",
                "!\\[\\](<https://bad.example/x.png>)",
            ),
            ("[ref]: x", "\\[ref\\]: x"),
            ("$$ \\href", "\\$\\$ \\\\href"),
            // Not closed, or closed by something else.
            ("```\ncode", "```\ncode\n```"),
            ("~~~~\n~~~\n```", "````\n~~~\n```\n````"),
            ("````\n```\n````\nx", "````\n```\n````\nx"),
            ("```mermaid\ngraph", "```\ngraph\n```"),
            // In other places than at the beginning of a line.
            ("> ```\n> x", "> \\`\\`\\`\n> x"),
            ("- ~~~", "- \\~\\~\\~"),
            ("`a", "\\`a"),
            // A table would cut the code in two.
            ("`@bob | x`", "<code>&#64;bob &#124; x</code>"),
            ("| a |", "\\| a \\|"),
            // Four columns would show the escapes.
            ("\t    @bob", "   @&#8203;bob"),
            (">     @bob", "> @&#8203;bob"),
            (
                "\u{1b}[31m\u{202e}\u{200b}\r\nx\0",
                "\\\\u{1b}\\[31m\\\\u{202e}\\\\u{200b}\nx\\\\u{0}",
            ),
        ] {
            let safe = safe.replace("--&gt;", "-->");
            assert_eq!(block(text, ALL), safe, "{text}");
        }
    }

    #[test]
    fn a_line_stays_in_its_line() {
        for (text, safe) in [
            ("a\n\n# b\t`c d`", "a # b <code>c d</code>"),
            ("*x* _y_ > ![z]", "\\*x\\* \\_y\\_ \\> \\!\\[z\\]"),
            // It may stand in the text of a link.
            (
                "https://a.example www.b.example",
                "https:&#8203;//a.example www&#8203;.b.example",
            ),
        ] {
            assert_eq!(line(text, 100), safe);
        }
        assert_eq!(line(&"\u{1f600}".repeat(9), 9), "\u{1f600}".repeat(4) + "…");
        assert_eq!(title(" a\n@bob\0 #1 "), "a @\u{200b}bob\\u{0} #\u{200b}1");
        assert_eq!(title("\n"), "(no title)");
        assert_eq!(size(&title(&"@a".repeat(300))), MAX_TITLE);
    }

    #[test]
    fn what_is_too_long_is_cut_and_still_closed() {
        for text in ["@a ", "`|` ", "\u{1f600}", "x", "```\n", "\n"] {
            let long = text.repeat(MAX_BODY + 1);
            for max in [200, 1_000, MAX_BODY] {
                let out = block(&long, max);
                assert!(size(&out) <= max, "{text:?}: {} > {max}", size(&out));
                if !long.trim().is_empty() {
                    assert!(size(&out) > max / 4, "{text:?}: {} of {max}", size(&out));
                    assert!(out.ends_with(LEFT_OUT), "{text:?}");
                }
            }
        }
        let code = block(&format!("```\n{}", "x\n".repeat(MAX_BODY)), 1_000);
        assert!(code.ends_with(&format!("x\n```{LEFT_OUT}")), "{code}");
    }
}
