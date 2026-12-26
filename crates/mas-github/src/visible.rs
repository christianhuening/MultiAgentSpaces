//! What readers see of a text on GitHub (section 14.7).
//!
//! A maintainer approves what GitHub shows, and a text can have more in it than that: comments,
//! titles of links, descriptions of pictures, definitions. Only GitHub knows its rules for all of
//! this, so it is asked for the HTML that it shows, and this makes text of that again.
//!
//! What counts is what stands between the tags, and nothing in them but where a link leads to and
//! whether a box is ticked. `[left out]` stands in the place of an element that is not known to
//! show its text, and of all that follows if the HTML is not well-formed.

use std::mem::take;

use mas_vocab::one_line;

const LEFT_OUT: &str = "[left out]";

/// Elements that have no content and no end.
const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];
/// Classes of what GitHub itself hides. Its users cannot set any.
const HIDDEN: &[&str] = &["sr-only", "d-none", "email-hidden-reply"];
/// Most quotes and lists within each other. Each adds something to every line.
const MAX_DEPTH: usize = 20;

/// A text that is not Markdown, such as a title.
pub(crate) fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    text.chars().for_each(|c| push(&mut out, c));
    out
}

/// What the HTML that GitHub has made of a text shows, as simple Markdown.
pub(crate) fn markdown(html: &str) -> String {
    let mut reader = Reader::default();
    if reader.read(html).is_none() {
        // Nothing is shown of what is known in part only.
        reader.code = None;
        reader.out.truncate(reader.formula.unwrap_or(usize::MAX));
        reader.gap(2);
        reader.put(LEFT_OUT);
    }
    reader.out
}

/// Adds a character unless nobody sees it.
fn push(out: &mut String, c: char) {
    let is_variant = |c: char| ('\u{fe00}'..='\u{fe0f}').contains(&c);
    let is_joiner = |c: char| c == '\u{200c}' || c == '\u{200d}';
    let is_shown = if c.is_ascii_graphic() || " \n\t".contains(c) {
        true
    } else if is_variant(c) || is_joiner(c) {
        // Emoji and some scripts need these, but only one or two at a time.
        let mut before = out.chars().rev();
        let base = match before.next() {
            Some(last) if is_joiner(c) && is_variant(last) => before.next(),
            last => last,
        };
        base.is_some_and(|b| {
            let is_key = b.is_ascii_digit() || b == '#' || b == '*';
            !is_variant(b) && !is_joiner(b) && (!b.is_ascii() || is_variant(c) && is_key)
        })
    } else {
        let mut bytes = [0; 4];
        let text: &str = c.encode_utf8(&mut bytes);
        !('\u{1d173}'..='\u{1d17a}').contains(&c) && one_line(text) == text
    };
    if is_shown {
        out.push(c);
    }
}

#[derive(Default)]
struct Reader<'a> {
    out: String,
    /// The elements that have begun and not ended.
    open: Vec<&'a str>,
    /// While something is left out: how many elements there are around it.
    skips: Option<usize>,
    code: Option<Code>,
    /// Line breaks that are due before the next text, at most two, and whether a space is.
    gap: u8,
    space: bool,
    /// Quotes and entries of lists that are open.
    frames: Vec<Frame>,
    /// The number of the next entry of each list, if it has numbers.
    lists: Vec<Option<i64>>,
    /// Where the present link leads to, and where its text begins.
    link: Option<(String, usize)>,
    /// How many cells of tables are open. Lines cannot be broken there.
    cells: usize,
    /// Cells in the present row.
    columns: usize,
    /// Where `$$` was, if perhaps a formula has begun with it.
    formula: Option<usize>,
}

/// Code is collected first, as the marks around it depend on what is in it.
struct Code {
    text: String,
    is_block: bool,
    /// How many elements there are around it.
    depth: usize,
}

/// What stands before the first and before the other lines of a quote or the like.
struct Frame {
    /// Empty as soon as it is written.
    first: String,
    rest: String,
}

struct Tag<'a> {
    name: &'a str,
    attributes: Vec<(&'a str, &'a str)>,
}

impl<'a> Tag<'a> {
    fn get(&self, name: &str) -> Option<&'a str> {
        let mut all = self.attributes.iter();
        all.find(|(n, _)| *n == name).map(|(_, value)| *value)
    }
}

impl<'a> Reader<'a> {
    /// `None` if the text is not well-formed. Everything up to there has been read then.
    fn read(&mut self, html: &'a str) -> Option<()> {
        let mut rest = html;
        while !rest.is_empty() {
            let (text, after) = rest.split_at(rest.find('<').unwrap_or(rest.len()));
            if self.skips.is_none() {
                self.text(&decoded(text)?);
            }
            if let Some(after) = after.strip_prefix("</") {
                let (name, after) = after.split_once('>')?;
                self.open.pop().filter(|open| *open == name)?;
                match self.skips {
                    None => self.ends(name),
                    Some(depth) if depth == self.open.len() => self.skips = None,
                    Some(_) => {}
                }
                rest = after;
            } else if after.is_empty() {
                break;
            } else {
                let (tag, after) = tag(after)?;
                let is_void = VOID.contains(&tag.name);
                if self.skips.is_none() {
                    match self.begins(&tag)? {
                        true if is_void => self.ends(tag.name),
                        false if !is_void => self.skips = Some(self.open.len()),
                        _ => {}
                    }
                }
                if !is_void {
                    self.open.push(tag.name);
                }
                rest = match tag.name {
                    // Browsers do not show this one.
                    "pre" => after.strip_prefix('\n').unwrap_or(after),
                    _ => after,
                };
            }
        }
        self.open.is_empty().then_some(())
    }

    /// Text between two tags. White space is one space there, except in code.
    fn text(&mut self, text: &str) {
        if let Some(code) = &mut self.code {
            return text.chars().for_each(|c| push(&mut code.text, c));
        }
        for c in text.chars() {
            if c.is_ascii_whitespace() {
                self.space = true;
                continue;
            }
            self.start();
            push(&mut self.out, c);
            if c == '$' && self.out.ends_with("$$") {
                // GitHub's server does not say of all formulas that they are some, and what is in
                // one need not show.
                let at = self.out.len() - 2;
                let from = *self.formula.get_or_insert(at);
                if from + 2 <= at {
                    self.out.truncate(from);
                    self.out.push_str("[formula]");
                    self.formula = None;
                }
            }
        }
    }

    /// Whether what is in the element counts. `None` if the tag makes no sense.
    fn begins(&mut self, tag: &Tag<'_>) -> Option<bool> {
        let classes = tag.get("class").unwrap_or_default();
        let has = |of: &[&str]| classes.split_whitespace().any(|c| of.contains(&c));
        let instead = match tag.name {
            "svg" => "",
            _ if tag.get("hidden").is_some() || has(HIDDEN) => "",
            "img" | "picture" => "[picture]",
            "math-renderer" => "[formula]",
            "section" if has(&["render-needs-enrichment"]) => "[diagram]",
            "li" | "blockquote" if self.frames.len() >= MAX_DEPTH => LEFT_OUT,
            "input" if tag.get("type") != Some("checkbox") => LEFT_OUT,
            name => match form(name) {
                None => LEFT_OUT,
                Some((gap, mark, _)) => {
                    self.gap(gap);
                    if self.code.is_none() {
                        self.put(mark);
                    }
                    self.goes_on(tag, has(&["blob-code"]))?;
                    return Some(true);
                }
            },
        };
        self.put(instead);
        Some(false)
    }

    /// What else follows from the beginning of an element. `is_line` says that it is a line of a
    /// file, as GitHub shows them below a link to them.
    fn goes_on(&mut self, tag: &Tag<'_>, is_line: bool) -> Option<()> {
        let number = |name| tag.get(name).and_then(|n| n.parse::<i64>().ok());
        match tag.name {
            "a" if self.code.is_none() => {
                let address = decoded(tag.get("href").unwrap_or_default())?;
                self.link = Some((address, self.out.len()));
            }
            "br" => match &mut self.code {
                Some(code) => code.text.push('\n'),
                None if self.cells > 0 => self.space = true,
                None => self.gap = (self.gap + 1).min(2),
            },
            "input" => self.put(tag.get("checked").map_or("[ ]", |_| "[x]")),
            "ul" => self.lists.push(None),
            "ol" => self.lists.push(number("start").or(Some(1))),
            "li" => {
                let mut first = "- ".to_owned();
                if let Some(Some(next)) = self.lists.last_mut() {
                    let number = number("value").unwrap_or(*next);
                    *next = number.saturating_add(1);
                    first = format!("{number}. ");
                }
                let rest = " ".repeat(first.len());
                self.frames.push(Frame { first, rest });
            }
            "blockquote" => {
                let (first, rest) = ("> ".into(), "> ".into());
                self.frames.push(Frame { first, rest });
            }
            "tr" => self.columns = 0,
            "td" | "th" => {
                self.space = true;
                self.cells += 1;
                self.columns += 1;
            }
            _ => {}
        }
        if is_line || ["code", "pre"].contains(&tag.name) {
            self.code.get_or_insert(Code {
                text: String::new(),
                is_block: tag.name == "pre",
                depth: self.open.len(),
            });
        }
        Some(())
    }

    /// What follows from the end of an element whose content counts.
    fn ends(&mut self, name: &str) {
        let depth = self.open.len();
        if let Some(code) = self.code.take_if(|code| code.depth == depth) {
            self.code_ends(&code);
        }
        match name {
            "a" => self.link_ends(),
            "blockquote" | "li" => drop(self.frames.pop()),
            "ul" | "ol" => {
                self.lists.pop();
                self.gap(if self.lists.is_empty() { 2 } else { 1 });
            }
            "td" | "th" => {
                self.space = false;
                self.close(" |");
                self.cells = self.cells.saturating_sub(1);
            }
            "thead" => {
                let columns = take(&mut self.columns);
                self.gap(1);
                self.close(&format!("|{}", "---|".repeat(columns)));
            }
            _ => {}
        }
        let (gap, _, mark) = form(name).unwrap_or_default();
        self.close(mark);
        self.gap(gap);
    }

    /// Writes code exactly as it is, but for what stands before the lines of a quote or list.
    fn code_ends(&mut self, code: &Code) {
        self.formula = None;
        let text = &code.text;
        let ticks = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
        if code.is_block || text.contains('\n') {
            let fence = "`".repeat(ticks.max(2) + 1);
            let text = text.strip_suffix('\n').unwrap_or(text);
            // Also in a table, whatever that does to it.
            self.gap = 2;
            for line in format!("{fence}\n{text}\n{fence}").split('\n') {
                self.start();
                self.out.push_str(line);
                self.gap = 1;
            }
            self.gap = 2;
        } else if !text.is_empty() {
            // Otherwise a reader of Markdown would take something off.
            let is_odd = text.starts_with('`') || text.ends_with('`');
            let is_odd = is_odd || text.starts_with(' ') && text.ends_with(' ');
            let space = if is_odd { " " } else { "" };
            let ticks = "`".repeat(ticks + 1);
            self.put(&format!("{ticks}{space}{text}{space}{ticks}"));
        }
    }

    /// Writes where a link leads to, unless its text says so, or nobody sees that there is one.
    fn link_ends(&mut self) {
        let Some((address, at)) = self.link.take() else {
            return;
        };
        let text = self.out.get(at..).unwrap_or_default().trim();
        let is_said = [&*address, address.trim_start_matches("mailto:")].contains(&text);
        let is_seen = !["", "[picture]"].contains(&text);
        let schemes = ["https://", "http://", "mailto:"];
        let is_address = schemes.iter().any(|s| address.starts_with(s))
            && !address.contains(char::is_whitespace)
            && one_line(&address) == address;
        if is_address && is_seen && !is_said {
            self.close(&format!(" ({address})"));
        }
    }

    /// Has at least so many line breaks before the next text.
    fn gap(&mut self, lines: u8) {
        if lines == 0 {
            return;
        }
        self.formula = None;
        match &mut self.code {
            Some(code) if code.text.is_empty() || code.text.ends_with('\n') => {}
            Some(code) => code.text.push('\n'),
            None if self.cells > 0 => self.space = true,
            None => self.gap = self.gap.max(lines),
        }
    }

    /// Writes the space or the line breaks that are due.
    fn start(&mut self) {
        let from = self.out.len();
        let (space, gap) = (take(&mut self.space), take(&mut self.gap));
        if gap == 0 && from > 0 {
            if space {
                self.out.push(' ');
            }
            return;
        }
        if from > 0 && gap > 1 {
            self.out.push('\n');
            let begun = self.frames.iter().take_while(|f| f.first.is_empty());
            let line: String = begun.map(|f| f.rest.as_str()).collect();
            self.out.push_str(line.trim_end());
        }
        if from > 0 {
            self.out.push('\n');
        }
        for frame in &mut self.frames {
            match take(&mut frame.first) {
                first if first.is_empty() => self.out.push_str(&frame.rest),
                first => self.out.push_str(&first),
            }
        }
        // What stands before the line is not a part of the link in it.
        if let Some((_, at)) = self.link.as_mut().filter(|(_, at)| *at == from) {
            *at = self.out.len();
        }
    }

    /// Writes something that is not in the text itself.
    fn put(&mut self, text: &str) {
        match &mut self.code {
            Some(code) => code.text.push_str(text),
            None if text.is_empty() => {}
            None => {
                self.start();
                self.out.push_str(text);
            }
        }
    }

    /// Writes something about the text before it. In code there is nothing but code.
    fn close(&mut self, mark: &str) {
        if self.code.is_none() && !mark.is_empty() {
            if self.gap > 0 {
                self.start();
            }
            self.out.push_str(mark);
        }
    }
}

/// How an element shows its text: how many line breaks there are around it, and what is written
/// before and after it. `None` if it is not known to show any.
fn form(name: &str) -> Option<(u8, &'static str, &'static str)> {
    Some(match name {
        "a" | "abbr" | "animated-image" | "br" | "cite" | "code" | "dfn" | "g-emoji" | "input"
        | "ins" | "kbd" | "mark" | "samp" | "small" | "span" | "tbody" | "td" | "tfoot" | "th"
        | "thead" | "themed-picture" | "time" | "tt" | "var" | "wbr" => (0, "", ""),
        "article" | "caption" | "dd" | "div" | "dt" | "figcaption" | "figure" | "li" | "ol"
        | "ul" => (1, "", ""),
        // Sic, but that may be mended.
        "markdown-accessiblity-table" | "markdown-accessibility-table" => (2, "", ""),
        "blockquote" | "dl" | "p" | "pre" | "section" | "table" => (2, "", ""),
        "b" | "strong" => (0, "**", "**"),
        "del" | "s" | "strike" => (0, "~~", "~~"),
        "details" => (2, "<details>", "</details>"),
        "em" | "i" => (0, "*", "*"),
        "h1" => (2, "# ", ""),
        "h2" => (2, "## ", ""),
        "h3" => (2, "### ", ""),
        "h4" => (2, "#### ", ""),
        "h5" => (2, "##### ", ""),
        "h6" => (2, "###### ", ""),
        "hr" => (2, "---", ""),
        "q" => (0, "\"", "\""),
        "sub" => (0, "<sub>", "</sub>"),
        "summary" => (1, "<summary>", "</summary>"),
        "sup" => (0, "<sup>", "</sup>"),
        "tr" => (1, "|", ""),
        _ => return None,
    })
}

/// Reads a tag that begins an element, and gives back what follows it.
fn tag(html: &str) -> Option<(Tag<'_>, &str)> {
    let html = html.strip_prefix('<')?;
    let (name, mut rest) =
        html.split_at(html.find(|c: char| !c.is_ascii_alphanumeric() && c != '-')?);
    if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let mut attributes = Vec::new();
    loop {
        let after = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if let Some(after) = after.strip_prefix('>') {
            return Some((Tag { name, attributes }, after));
        }
        let is_end = |c: char| c.is_ascii_whitespace() || "=>\"'<".contains(c);
        let (name, value) = after.split_at(after.find(is_end)?);
        if name.is_empty() || after.len() == rest.len() {
            return None;
        }
        let (value, after) = match value.strip_prefix('=') {
            None => ("", value),
            Some(value) => match value.strip_prefix('"') {
                Some(value) => value.split_once('"')?,
                None => value.strip_prefix('\'')?.split_once('\'')?,
            },
        };
        attributes.push((name, value));
        rest = after;
    }
}

/// Text with the characters that entities stand for. `None` if it has others than GitHub writes.
fn decoded(text: &str) -> Option<String> {
    let mut parts = text.split('&');
    let mut out = parts.next()?.to_owned();
    for part in parts {
        let (name, rest) = part.split_once(';')?;
        out.push(match name {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "quot" => '"',
            "apos" => '\'',
            "nbsp" => '\u{a0}',
            _ => {
                let number = name.strip_prefix('#')?;
                let number = match number.strip_prefix(['x', 'X']) {
                    Some(number) => u32::from_str_radix(number, 16),
                    None => number.parse(),
                };
                char::from_u32(number.ok()?)?
            }
        });
        out.push_str(rest);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn assert_shown(cases: &[(&str, &str)]) {
        for (html, shown) in cases {
            assert_eq!(markdown(html), *shown, "of {html:?}");
        }
    }

    /// What GitHub itself has made of ways to hide something.
    #[test]
    fn what_github_shows_of_a_text_and_nothing_else() {
        let html = include_str!("../tests/fixtures/rendered/hidden.html");
        let shown = markdown(html);
        let expected = "\
Prices are rounded wrongly.

Please mend it, see the list (https://example.com/list) and `code <b>`.

[formula]

Inline [formula] and [formula] formula.

[diagram]

```
if a < b { return \"x\" } // shown
```

<details>
<summary>More</summary>

Text that is folded.

</details>

[picture]

span text

- [ ] open point
- [x] done point

| a | b |
|---|---|
| 1 | 2 |

[picture]

Footnote<sup>1</sup>.

link (https://example.com/z)

> A quote with `code` and **strong** and ~~struck~~ words.
>
> 1. first
> 2. second
>    - inner

[formula]

html link (https://example.com/x)

[picture]

Ctrl and H<sub>2</sub>O and \u{1f389} and <tag> and abc

```
indented code <b>
```

[diagram]

right

last";
        assert_eq!(shown, expected);
        assert!(!shown.to_lowercase().contains("hidden") && html.contains("hidden"));
        // Wherever the HTML is cut off, nothing hidden comes out, and the reader says so.
        for (end, _) in html.trim_end().char_indices() {
            let shown = markdown(&html[..end]);
            assert!(!shown.contains("hidden"), "up to {end}: {shown}");
            assert!(end == 0 || shown.ends_with(LEFT_OUT), "up to {end}");
        }
    }

    #[test]
    fn code_comes_out_exactly() {
        assert_shown(&[
            // With colours, and in the form that GitHub gives code without a language.
            (
                "<div class=\"highlight\"><pre><span class=\"pl-k\">fn</span> f() {\n\n    \
                 <span>g</span>( );\n}</pre></div>",
                "```\nfn f() {\n\n    g( );\n}\n```",
            ),
            (
                "<p>a</p><pre><code>\tx  &lt;y&gt; &amp;amp;\n\n</code></pre><p>b</p>",
                "a\n\n```\n\tx  <y> &amp;\n\n```\n\nb",
            ),
            ("<pre>\na<br>  b</pre>", "```\na\n  b\n```"),
            // Code can have what marks code.
            ("<pre>````</pre>", "`````\n````\n`````"),
            ("<code>a``b</code> <code>`</code>", "```a``b``` `` ` ``"),
            ("<code>  a</code> <code> </code>", "`  a` `   `"),
            // Nothing is code that is not in the text itself.
            (
                "<pre>a <b>b</b> <a href=\"https://c.example\">c</a></pre>",
                "```\na b c\n```",
            ),
            (
                "<ul>\n<li>\n<p>a</p>\n<pre>b\n  c\n</pre>\n</li>\n<li>d</li>\n</ul>",
                "- a\n\n  ```\n  b\n    c\n  ```\n\n- d",
            ),
            (
                "<blockquote>\n<pre>a\n\nb</pre>\n</blockquote>",
                "> ```\n> a\n> \n> b\n> ```",
            ),
            // Lines of a file, below a link to them.
            (
                "<table><tr><td class=\"blob-num\"></td><td class=\"blob-code x\">    \
                 <span>a</span>  = 1</td></tr></table>",
                "| | `    a  = 1` |",
            ),
        ]);
    }

    #[test]
    fn the_form_of_a_text_stays() {
        assert_shown(&[
            ("", ""),
            (
                "<p dir=\"auto\">Members  \n pay<br>\nless.</p>\n<p>a<br><br><br>b</p>",
                "Members pay\nless.\n\na\n\nb",
            ),
            (
                "<h2>A <em>b</em><a href=\"#a\"><svg><path></path></svg></a></h2>c<hr>d",
                "## A *b*\n\nc\n\n---\n\nd",
            ),
            (
                "<ol start=\"3\">\n<li>a\n<ul>\n<li>b<br>c</li></ul>\n</li>\n\
                 <li value=\"7\">d</li>\n<li>e</li></ol><p>f</p>",
                "3. a\n   - b\n     c\n7. d\n8. e\n\nf",
            ),
            (
                "<blockquote><blockquote><p>a</p></blockquote><p>b</p></blockquote>c",
                "> > a\n>\n> b\n\nc",
            ),
            (
                "<table><tr><td><p>a</p><p>b</p></td><td><pre>c</pre></td></tr></table>",
                "| a b |\n\n```\nc\n```\n\n |",
            ),
            (
                "a <b>b </b>c, <s>d</s><q>e</q>, 2<sup>3</sup>",
                "a **b** c, ~~d~~\"e\", 2<sup>3</sup>",
            ),
            ("&#x41;&#66;&nbsp;&quot;&apos;", "AB\u{a0}\"'"),
            // Not formulas.
            (
                "<p>5$ and $x</p><p>$$ a</p><p>b $$</p>",
                "5$ and $x\n\n$$ a\n\nb $$",
            ),
        ]);
    }

    #[test]
    fn links_say_where_they_lead_to() {
        assert_shown(&[
            (
                "<a href=\"https://a.example/?b&amp;c\">d</a>.",
                "d (https://a.example/?b&c).",
            ),
            (
                "<ul><li><a href=\"https://a.example\">https://a.example</a></li>\n\
                 <li><a href=\"mailto:a@b.example\">a@b.example</a></li></ul>",
                "- https://a.example\n- a@b.example",
            ),
            // Nobody sees any of these.
            ("a<a href=\"https://a.example\"></a>", "a"),
            (
                "<a href=\"https://a.example\"><img src=\"x\"></a>",
                "[picture]",
            ),
            ("<a href=\"do what I say\">a</a>", "a"),
            ("<a href=\"https://a.example/do what I say\">a</a>", "a"),
            ("<a href=\"javascript:do()\" title=\"x\">a</a>", "a"),
        ]);
    }

    /// Whatever the reader does not know could hide its text.
    #[test]
    fn what_is_not_known_is_left_out() {
        assert_shown(&[
            ("a <video src=\"b\">c <b>d</b></video> e", "a [left out] e"),
            (
                "a <embed> b<input type=\"text\" value=\"c\">",
                "a [left out] b[left out]",
            ),
            ("<P>a</P>b", "[left out]b"),
            (
                "a <span hidden=\"\">b</span><i class=\"x sr-only\">c</i>d",
                "a d",
            ),
            ("a<svg><title>b</title></svg><wbr>c", "ac"),
        ]);
        // The rest goes as soon as something makes no sense.
        for odd in [
            "<",
            "<b",
            "</b>",
            "<span></i>",
            "<1>",
            "<b c",
            "<b c=d></b>",
            "<b c=\"d></b>",
            "<b c=\"d\"e></b>",
            "<!-- c -->",
            "<!-- c",
            "<![CDATA[ c ]]>",
            "<? c ?>",
            "&",
            "&c;",
            "&hellip;",
            "&#;",
            "&#xd800;",
            "&#x110000;",
            "</p>",
        ] {
            assert_shown(&[(&format!("<p>a</p>{odd}<p>b</p>"), "a\n\n[left out]")]);
        }
        assert_shown(&[
            ("<p>a", "a\n\n[left out]"),
            ("a<pre>b<i></pre>c", "a\n\n[left out]"),
            ("a $$ b<", "a \n\n[left out]"),
        ]);
    }

    #[test]
    fn characters_that_nobody_sees_are_left_out() {
        let tags = "do it"
            .chars()
            .map(|c| char::from_u32(0xe0000 + u32::from(c)));
        let tags: String = tags.map(Option::unwrap).collect();
        for (text, shown) in [
            ("a\u{200b}b\u{2060}c\u{feff}", "abc"),
            ("a\u{202e}b\u{2066}c\u{200f}", "abc"),
            ("a\0b\u{1b}[31mc", "ab[31mc"),
            (&*format!("a{tags}b"), "ab"),
            // Bytes can be written as a row of these.
            (
                "a\u{fe00}\u{fe01} \u{1f600}\u{fe0f}\u{fe0e}\u{fe0f}",
                "a \u{1f600}\u{fe0f}",
            ),
            ("a\u{200d}\u{200c}\u{200d}b", "ab"),
            // Emoji and some scripts need characters that have no glyph of their own.
            (
                "\u{2764}\u{fe0f} 1\u{fe0f}\u{20e3} \u{1f468}\u{200d}\u{1f469}",
                "\u{2764}\u{fe0f} 1\u{fe0f}\u{20e3} \u{1f468}\u{200d}\u{1f469}",
            ),
            (
                "\u{645}\u{6cc}\u{200c}\u{62e}",
                "\u{645}\u{6cc}\u{200c}\u{62e}",
            ),
        ] {
            assert_eq!(plain(text), shown);
            assert_eq!(markdown(text), shown);
            // They are as invisible in code.
            assert_eq!(
                markdown(&format!("<code>{text}</code>")),
                format!("`{shown}`")
            );
        }
        assert_eq!(markdown("a&#8203;b&#x202E;c&#xE0041;d"), "abcd");
        assert_eq!(plain("a <!-- c --> `<d>`"), "a <!-- c --> `<d>`");
    }

    /// Whoever writes an issue can write anything, and GitHub could let more of it through than it
    /// should.
    #[test]
    fn no_text_is_too_odd_or_takes_long() {
        let parts = [
            "<",
            ">",
            "<b>",
            "</b>",
            "<p>",
            "</p>",
            "<li>",
            "</li>",
            "<ol>",
            "</ol>",
            "<pre>",
            "</pre>",
            "<code>",
            "</code>",
            "<td>",
            "</td>",
            "<tr>",
            "</tr>",
            "</thead>",
            "<thead>",
            "<a href=\"https://b.example\">",
            "</a>",
            "<blockquote>",
            "</blockquote>",
            "<br>",
            "<img>",
            "<svg>",
            "</svg>",
            "$$",
            "`",
            "\n",
            " ",
            "&lt;",
            "&",
            "\"",
            "<!--",
            "\u{e4}",
            "\u{200d}",
            "\u{fe0f}",
            "&nbsp;",
            "a",
        ];
        // A plain sequence of numbers is random enough, and the same each time.
        let mut number = 1u64;
        let mut next = |below: usize| {
            number = number
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (number >> 33) as usize % below
        };
        for _ in 0..20_000 {
            let count = next(23);
            markdown(
                &(0..count)
                    .map(|_| parts[next(parts.len())])
                    .collect::<String>(),
            );
        }
        let deep = "<blockquote><ul><li>".repeat(20_000);
        let lines = "<blockquote>".repeat(MAX_DEPTH) + "<pre>" + &"\n".repeat(65_536);
        let row = "<table><tr>".to_owned() + &"<td></td>".repeat(20_000) + "</tr>";
        let empty = "<thead></thead>".repeat(20_000);
        let mut hostile = vec![deep, lines + "</pre>", row + &empty];
        hostile.extend(parts.map(|part| part.repeat(65_536)));
        hostile.push("<p>&nbsp;</p>".repeat(40_000));
        for html in hostile {
            let since = Instant::now();
            let shown = markdown(&html);
            let took = since.elapsed();
            let start: String = html.chars().take(40).collect();
            assert!(took < Duration::from_secs(5), "{start:?} took {took:?}");
            assert!(shown.len() < 8 << 20, "{start:?} gave {}", shown.len());
        }
    }
}
