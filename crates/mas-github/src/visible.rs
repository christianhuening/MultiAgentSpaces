//! What readers see of a text on GitHub (section 14.7).
//!
//! A maintainer approves what GitHub shows. The page does not show everything that is in the text
//! of an issue, and a stranger who wrote it could address agents where no maintainer looks: in
//! HTML comments, in tags and their attributes, in the titles of links and the descriptions of
//! images, in definitions, or in characters without a glyph. All this is left out.
//!
//! This does not read Markdown as GitHub does; that would take all of its rules. Instead, whatever
//! GitHub might hide is left out, even if it might also show it. This matters most for code, where
//! GitHub shows everything: a block of code is only believed to be one if there is no other way to
//! read the lines before it and in it. Once there is doubt, there is until the end.

use std::collections::{BTreeMap, BTreeSet};

use mas_vocab::one_line;

/// A text as GitHub shows it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Visible {
    pub text: String,
    /// Whether something is missing.
    pub is_cut: bool,
}

/// A text that is not Markdown, such as a title.
pub(crate) fn plain(text: &str) -> Visible {
    let mut out = Output::default();
    out.put(text);
    out.into()
}

/// A text in GitHub's Markdown. It stays Markdown.
pub(crate) fn markdown(text: &str) -> Visible {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut reader = Reader::new(&text, BTreeMap::new());
    reader.read();
    if !reader.found.is_empty() {
        // Links can come before the definition of where they lead to.
        reader = Reader::new(&text, reader.found);
        reader.read();
    }
    reader.out.into()
}

/// Languages of blocks that GitHub draws, so that nobody sees their text.
const DRAWN: &[&str] = &["mermaid", "geojson", "topojson", "stl"];

/// Tags that GitHub shows the effect of. It drops all others, but not what stands between them.
const TAGS: &str = "a abbr audio b bdo blockquote br caption cite code dd del details dfn div dl dt em figcaption figure h1 h2 h3 h4 h5 h6 hr i img ins kbd li mark ol p picture pre q rp rt ruby s samp small source span strike strong sub summary sup table tbody td tfoot th thead time tr tt ul var video wbr";

/// Tags of which browsers do not show the content, or only if they do not know the tag.
const HIDING: &[&str] = &["rp", "video", "audio"];

/// Tags that GitHub shows as text, unless it takes them for a part of a comment. Then browsers
/// hide what follows.
const SHOWN_AS_TEXT: &[&str] = &[
    "title",
    "textarea",
    "style",
    "xmp",
    "iframe",
    "noembed",
    "noframes",
    "script",
    "plaintext",
];

/// Tags whose content GitHub does not read as Markdown, up to the closing tag of any of them.
const UNREAD: &[&str] = &["pre", "script", "style", "textarea"];

/// So often can something in a paragraph look like an image or a link and be none, before the rest
/// of it is left out. Nobody writes that, and each takes time.
const MAX_TRIES: u32 = 100;

/// Collects what is shown.
#[derive(Default)]
struct Output {
    text: String,
    is_cut: bool,
}

impl From<Output> for Visible {
    fn from(out: Output) -> Self {
        let Output { mut text, is_cut } = out;
        if is_cut {
            text = text.trim_matches('\n').trim_end().to_owned();
        }
        Visible { text, is_cut }
    }
}

impl Output {
    /// Writes text without the characters that nobody sees.
    fn put(&mut self, text: &str) {
        for c in text.chars() {
            if c.is_ascii_graphic() || c == ' ' || c == '\n' || c == '\t' || self.shows(c) {
                self.text.push(c);
            } else {
                self.is_cut = true;
            }
        }
    }

    /// Whether anything can be seen of a character that comes next.
    fn shows(&self, c: char) -> bool {
        let is_variant = |c: char| ('\u{fe00}'..='\u{fe0f}').contains(&c);
        let is_joiner = |c: char| c == '\u{200c}' || c == '\u{200d}';
        if !is_variant(c) && !is_joiner(c) {
            return !is_invisible(c);
        }
        // Emoji and some scripts need these, but only one or two at a time.
        let mut before = self.text.chars().rev();
        let base = match before.next() {
            Some(last) if is_joiner(c) && is_variant(last) => before.next(),
            last => last,
        };
        base.is_some_and(|b| {
            let is_key = b.is_ascii_digit() || b == '#' || b == '*';
            !is_variant(b) && !is_joiner(b) && (!b.is_ascii() || is_variant(c) && is_key)
        })
    }
}

/// Whether a character has no glyph or changes how others are shown.
fn is_invisible(c: char) -> bool {
    ('\u{1d173}'..='\u{1d17a}').contains(&c) || {
        let mut bytes = [0; 4];
        let text: &str = c.encode_utf8(&mut bytes);
        one_line(text) != text
    }
}

struct Reader<'a> {
    text: &'a str,
    /// Up to where it is read.
    at: usize,
    out: Output,
    /// Where definitions say that links lead to.
    links: BTreeMap<String, String>,
    /// The definitions there are.
    found: BTreeMap<String, String>,
    /// Those that a link needs.
    used: BTreeSet<String>,

    // --- about all that follows ---
    /// GitHub could take text for code, or code for text.
    is_lost: bool,
    /// There was no list and no quote yet, so nothing is indented for being in one.
    is_flat: bool,
    /// Within `<pre>` or the like. What was before that was HTML as well if this says so.
    unread: Option<bool>,

    // --- about the paragraph ---
    /// It could be HTML, in which Markdown means nothing.
    is_html: bool,
    /// It has a comment. In what follows, GitHub could take more for a part of it.
    has_comment: bool,
    /// It has a backtick of which it is not clear what it belongs to.
    has_odd_tick: bool,
    starts_at: usize,
    /// Where it ends, if that is known already.
    ends_at: usize,
    /// The number of columns, if it is a table.
    table: Option<usize>,
    /// How often something took time, such as what looks like a link and is none.
    tries: u32,

    // --- about the line ---
    /// If a block of HTML begins here, how far the lines in it have to be indented.
    block_at: Option<usize>,
    /// The rest of it is HTML.
    is_html_line: bool,
    /// The one before was empty, or there was none.
    after_empty: bool,
    /// The one before was text for certain.
    after_text: bool,
    /// The one before was a definition.
    after_definition: bool,
    /// The one before was code because of its indentation.
    after_code: bool,
}

/// Beginning of a fenced block.
struct Fence<'a> {
    mark: char,
    length: usize,
    /// What stands behind it.
    info: &'a str,
}

/// A tag, as far as anything of it is kept.
struct Tag<'a> {
    name: &'a str,
    is_closing: bool,
    attributes: Vec<(&'a str, &'a str)>,
    length: usize,
}

impl<'a> Reader<'a> {
    fn new(text: &'a str, links: BTreeMap<String, String>) -> Self {
        Reader {
            text,
            at: 0,
            out: Output::default(),
            links,
            found: BTreeMap::new(),
            used: BTreeSet::new(),
            is_lost: false,
            is_flat: true,
            unread: None,
            is_html: false,
            has_comment: false,
            has_odd_tick: false,
            starts_at: 0,
            ends_at: 0,
            table: None,
            tries: 0,
            block_at: None,
            is_html_line: false,
            after_empty: true,
            after_text: false,
            after_definition: false,
            after_code: false,
        }
    }

    /// What is still to be read.
    fn rest(&self) -> &'a str {
        self.text.get(self.at..).unwrap_or_default()
    }

    /// The rest of the line.
    fn line(&self) -> &'a str {
        let rest = self.rest();
        rest.split_once('\n').map_or(rest, |(line, _)| line)
    }

    /// The rest of the paragraph, which ends before an empty line.
    fn paragraph(&mut self) -> &'a str {
        let rest = self.rest();
        if let Some(rest) = self
            .ends_at
            .checked_sub(self.at)
            .and_then(|l| rest.get(..l))
        {
            if !rest.is_empty() {
                return rest;
            }
        }
        let mut end = 0;
        for line in rest.split_inclusive('\n') {
            if end > 0 && is_empty(line) {
                break;
            }
            end += line.len();
        }
        self.ends_at = self.at + end;
        rest.get(..end).unwrap_or(rest)
    }

    /// Writes the next `length` bytes as they are.
    fn keep(&mut self, length: usize) {
        let part = self.rest().get(..length).unwrap_or_default();
        self.out.put(part);
        self.at += length;
    }

    /// Goes on after the next `length` bytes, of which the reader has understood what they are.
    fn skip(&mut self, length: usize) {
        let part = self.rest().get(..length).unwrap_or_default();
        self.at += length;
        self.has_odd_tick |= part.contains(['`', '\n']);
        // To GitHub, blocks come first, and each of these lines could begin or end one.
        for line in part.split('\n').skip(1) {
            let (marks, body) = line.split_at(markers(line));
            self.is_flat &= marks.trim().is_empty() && !body.starts_with("[^");
            self.is_lost |= fence(body).is_some();
            self.is_html |= begins_html(body);
        }
    }

    /// The same for parts of a link that do not show. If it is none, HTML can begin in them.
    fn skip_link(&mut self, length: usize) {
        let part = self.rest().get(..length).unwrap_or_default();
        let hides = part.match_indices('<').any(|(at, _)| {
            tag(&part[at..]).is_some_and(|tag| {
                let name = tag.name.to_ascii_lowercase();
                HIDING.contains(&name.as_str())
            })
        });
        let is_odd =
            self.may_be_html() && part.contains('<') || self.table.is_some() && part.contains('\n');
        match hides || is_odd {
            true => self.cut(self.rest().len()),
            false => self.skip(length),
        }
    }

    /// Leaves out the next `length` bytes.
    fn cut(&mut self, length: usize) {
        self.out.is_cut = true;
        self.skip(length);
    }

    /// Leaves out all up to and with this, and everything if it does not come.
    fn cut_until(&mut self, after: usize, end: &str) {
        let rest = self.rest();
        let found = rest.get(after..).and_then(|rest| rest.find(end));
        let part = found.and_then(|at| rest.get(..after + at + end.len()));
        // The block that it is in can end before. Then what looks like its end could be shown as
        // text, and hide nothing any more.
        let is_whole = part.is_some_and(|part| {
            let mut lines = part.split('\n').skip(1);
            match self.block_at {
                Some(at) => lines.all(|line| is_empty(line) || columns(line) >= at),
                None if !self.may_be_html() => {
                    let is_one = is_whole(part) && !lines.any(is_empty);
                    is_one || !part[1..].contains('<')
                }
                None if self.is_html_line || self.unread.is_some() => !part.contains('\n'),
                None => is_whole(part) && lines.all(|line| self.is_flat && !is_empty(line)),
            }
        });
        // To browsers, some of these end sooner, and more could begin in what follows.
        let ends_sooner = part.is_some_and(|part| match end {
            "-->" => {
                let inner = &part[after..part.len() - end.len()];
                let is_odd = inner.starts_with('-')
                    || inner.ends_with('-')
                    || inner.contains("--!>")
                    || inner.contains("--") && self.block_at.is_none();
                let is_empty = [">", "->"].iter().any(|end| part[after..].starts_with(end));
                is_empty || is_odd && inner.contains('<')
            }
            _ => part[1..].contains('<'),
        });
        let is_whole = is_whole && !ends_sooner;
        let part = part.filter(|_| is_whole).unwrap_or(rest);
        self.has_comment = true;
        self.cut(part.len());
    }

    /// Whether Markdown may mean nothing here.
    fn may_be_html(&self) -> bool {
        self.is_html || self.is_html_line || self.unread.is_some()
    }

    // --- line by line ---

    fn read(&mut self) {
        while self.at < self.text.len() {
            self.is_html_line = false;
            let line = self.line();
            if is_empty(line) {
                self.is_html = false;
                self.has_comment = false;
                self.has_odd_tick = false;
                self.table = None;
                self.tries = 0;
                self.after_empty = true;
                self.after_text = false;
                self.next_line(line);
                self.starts_at = self.at;
                continue;
            }
            let was_unread = self.unread.is_some();
            if !self.code(line) {
                self.after_code = false;
                self.prose(line);
            }
            if let Some(was_html) = self.unread {
                let lower = line.to_ascii_lowercase();
                let mut ends = UNREAD.iter().map(|name| format!("</{name}>"));
                if ends.any(|end| lower.contains(&end)) {
                    self.unread = None;
                    // Unless it has ended before, with a list or quote.
                    self.is_html = was_html || !self.is_flat;
                }
            }
            self.after_text &= !was_unread;
            self.after_empty = false;
        }
        // What a link needed has a place there. Without one, nobody has seen the definition.
        self.out.is_cut |= self.found.keys().any(|name| !self.used.contains(name));
    }

    /// Writes a line as it is, with its end.
    fn next_line(&mut self, line: &str) {
        let end = usize::from(self.rest().len() > line.len());
        self.keep(line.len() + end);
    }

    /// Reads code, if the line is or begins some for certain.
    fn code(&mut self, line: &str) -> bool {
        let indent = columns(line);
        if self.is_flat
            && indent >= 4
            && (self.after_empty || self.after_code)
            && !self.is_lost
            && !self.may_be_html()
        {
            self.after_code = true;
            self.after_text = false;
            self.next_line(line);
            return true;
        }
        let Some(fence) = fence(line.trim_start_matches([' ', '\t'])) else {
            return false;
        };
        // Behind a paragraph it could also go on with that, if it is indented by much.
        let is_one = (self.after_empty || indent <= 3)
            && !line
                .split(['`', '~'])
                .next()
                .is_some_and(|white| white.contains('\t'))
            && !self.is_lost
            && !self.may_be_html();
        if !is_one {
            self.is_lost = true;
            return false;
        }
        self.fenced(line, &fence, indent);
        true
    }

    /// Reads a fenced block.
    fn fenced(&mut self, line: &str, fence: &Fence<'_>, indent: usize) {
        self.after_code = false;
        self.after_text = false;
        self.has_odd_tick = false;
        self.keep(line.len() - fence.info.len());
        let language = self.language(fence.info);
        let is_drawn = DRAWN.iter().any(|d| d.eq_ignore_ascii_case(language));
        let mut is_first = true;
        while self.at < self.text.len() {
            let line = self.line();
            let columns = columns(line);
            let inner = line.trim();
            let closes = inner.len() >= fence.length && inner.chars().all(|c| c == fence.mark);
            if self.is_flat {
                if closes && columns <= 3 {
                    self.next_line(line);
                    return;
                }
            } else if closes && columns == indent {
                self.next_line(line);
                return;
            } else if !is_empty(line) && (closes || columns < indent) {
                // The list or quote that it is in may end here, and the block with it.
                self.is_lost = true;
                return;
            }
            if is_drawn {
                self.out.is_cut = true;
                if is_first {
                    self.out.put("(GitHub shows a drawing here.)\n");
                }
                self.at += (line.len() + 1).min(self.rest().len());
            } else {
                self.next_line(line);
            }
            is_first = false;
        }
    }

    /// Reads what stands behind a fence, up to the next line. Only its beginning means anything,
    /// the language, and nobody sees it.
    fn language<'b>(&mut self, info: &'b str) -> &'b str {
        let language = info.split_whitespace().next().unwrap_or_default();
        let is_plain = |c: char| c.is_ascii_alphanumeric() || "+#-_.".contains(c);
        let is_one = language.len() <= 20 && language.chars().all(is_plain);
        let shown = if is_one { language } else { "" };
        self.out.is_cut |= shown.len() < info.trim().len();
        self.out.put(shown);
        self.at += info.len();
        self.next_line("");
        language
    }

    /// Reads a line that is not code for certain, and more if something in it does not end there.
    fn prose(&mut self, line: &str) {
        let (marks, body) = line.split_at(markers(line));
        let is_marked = !marks.trim().is_empty();
        self.is_flat &= !is_marked;
        let is_text = body.starts_with(|c: char| c.is_alphabetic())
            && !line.contains('<')
            && !self.is_lost
            && !self.may_be_html()
            && columns(line) <= 3
            && !marks.contains("    ")
            && !marks.contains('\t');
        self.is_lost |= fence(body).is_some();
        self.keep(marks.len());
        if let Some(fence) = fence(body) {
            // GitHub may see one here.
            self.after_text = false;
            self.keep(body.len() - fence.info.len());
            match fence.info.contains('<') {
                true => self.cut(self.rest().len()),
                false => drop(self.language(fence.info)),
            }
            return;
        }
        self.after_text &= !is_marked;
        if body.starts_with('[') && self.definition() {
            self.after_text = false;
            return;
        }
        self.after_definition = false;
        let end = self.at + body.len();
        if body.starts_with("<!") || body.starts_with("<?") {
            let before = (
                self.is_flat,
                self.is_html,
                self.has_odd_tick,
                self.has_comment,
            );
            let is_new = !self.may_be_html();
            let is_certain = is_new && self.is_flat && !self.is_lost && columns(line) <= 3;
            if is_new {
                // Each line of a quote has a mark of its own.
                let at = if marks.contains('>') {
                    usize::MAX
                } else {
                    marks.len()
                };
                self.block_at = Some(if is_certain { 0 } else { at.max(columns(line)) });
            }
            self.is_html_line = is_new;
            self.inline();
            self.block_at = None;
            self.is_html_line = true;
            if is_certain {
                // Nothing in it was Markdown.
                self.is_lost = false;
                (
                    self.is_flat,
                    self.is_html,
                    self.has_odd_tick,
                    self.has_comment,
                ) = before;
            }
        } else if begins_html(body) {
            let name = body.get(1..).unwrap_or_default();
            let mut unread = UNREAD
                .iter()
                .map(|tag| name.get(..tag.len()).map(|n| (n, tag)));
            if unread.any(|n| n.is_some_and(|(name, tag)| name.eq_ignore_ascii_case(tag))) {
                self.unread.get_or_insert(self.is_html);
            }
            self.is_html = true;
        }
        // Cells for which the table has no column do not show.
        let row_end = self.table.and_then(|count| cells(body, count));
        let row_end = row_end.map_or(usize::MAX, |length| end - body.len() + length);
        self.table = self.table.or_else(|| table_columns(body));
        while self.at < self.text.len() {
            if self.rest().starts_with('\n') {
                self.keep(1);
                break;
            }
            match self.at < row_end {
                true => self.inline(),
                false => self.cut(self.line().len()),
            }
        }
        self.after_text = is_text && self.at <= end + 1;
    }

    // --- within a line ---

    /// Reads what comes next. That is no line break.
    fn inline(&mut self) {
        let rest = self.rest();
        let mut chars = rest.chars();
        let (Some(c), next) = (chars.next(), chars.next().unwrap_or('\n')) else {
            return;
        };
        match c {
            '\\' if next == '`' => {
                self.has_odd_tick = true;
                self.keep(2);
            }
            // In HTML it means nothing.
            '\\' if next == '<' && (self.is_lost || self.has_comment || self.may_be_html()) => {
                self.keep(1);
            }
            '\\' if next.is_ascii_punctuation() => self.keep(2),
            '`' => self.ticks(),
            '<' => self.angle(next),
            '!' if next == '[' => self.image(),
            '[' => self.bracket(),
            ']' => self.link_end(),
            '&' => match entity(rest) {
                Some(length) => self.cut(length),
                None => self.keep(1),
            },
            _ => self.keep(c.len_utf8()),
        }
    }

    /// Code within a line. Only believed if it ends there and no backtick before could belong to
    /// one of its own. In a table, `|` ends it.
    fn ticks(&mut self) {
        let line = self.line();
        let run = line.len() - line.trim_start_matches('`').len();
        // GitHub makes a link of an address by itself, up to the next white space.
        let mut before = self.text[..self.at].chars().rev().take(1_000);
        let word: String = before.by_ref().take_while(|c| !c.is_whitespace()).collect();
        let is_address = word.contains("//:") || word.to_ascii_lowercase().contains(".www");
        let is_long = word.len() >= 1_000;
        let is_clear = !self.has_odd_tick && !self.has_comment && !is_address && !is_long;
        if is_clear && !self.is_lost && !self.may_be_html() {
            let mut at = run;
            while let Some(found) = line.get(at..).and_then(|rest| rest.find('`')) {
                at += found;
                let after = line[at..].trim_start_matches('`').len();
                let length = line.len() - at - after;
                if length == run && !line[run..at].contains('|') {
                    self.keep(at + run);
                    return;
                }
                if length == run {
                    break;
                }
                at += length;
            }
        }
        self.has_odd_tick = true;
        self.keep(run);
    }

    /// What begins with `<`.
    fn angle(&mut self, next: char) {
        let rest = self.rest();
        if rest.starts_with("<!--") {
            return self.cut_until("<!--".len(), "-->");
        }
        if rest.starts_with("<![CDATA[") {
            return self.cut_until(2, "]]>");
        }
        match next {
            '?' => return self.cut_until(2, "?>"),
            '!' if self.may_be_html()
                || self.has_comment
                || rest[2..].starts_with(|c: char| c.is_alphabetic()) =>
            {
                return self.cut_until(2, ">");
            }
            '/' => {}
            c if c.is_ascii_alphabetic() => {}
            _ => return self.keep(1),
        }
        let paragraph = self.paragraph();
        if let Some(tag) = tag(paragraph) {
            let part = &paragraph[..tag.length];
            // The list, the quote or the row of a table could end within it.
            let is_certain = self.is_flat && !self.is_html_line && self.unread.is_none();
            let is_one =
                self.table.is_none() && is_whole(part) && (is_certain || !self.may_be_html());
            return match is_one || !part.contains('\n') {
                true => self.tag(&tag),
                false => self.cut(rest.len()),
            };
        }
        let end = paragraph.find('>').map(|end| end + 1);
        let is_simple = |part: &&str| !part.contains(['"', '\'']) && !part[1..].contains('<');
        let part = end.and_then(|end| paragraph.get(..end)).filter(is_simple);
        match part {
            // Everything shows as it is, also an address between these.
            _ if !self.may_be_html() && !self.has_comment => {
                match part.filter(|part| is_address(part)) {
                    Some(part) => {
                        self.out.put(part);
                        self.skip(part.len());
                    }
                    None => self.keep(1),
                }
            }
            Some(part) if part.contains('\n') => self.cut(rest.len()),
            Some(part) => self.cut(part.len()),
            // Nobody knows where browsers find the end of that.
            None => self.cut(rest.len()),
        }
    }

    /// Writes the tag without what does not show.
    fn tag(&mut self, tag: &Tag<'_>) {
        let name = tag.name.to_ascii_lowercase();
        if !tag.is_closing && self.has_comment && SHOWN_AS_TEXT.contains(&name.as_str()) {
            return self.cut(self.rest().len());
        }
        if !tag.is_closing && HIDING.contains(&name.as_str()) {
            if self.gives_up() {
                return;
            }
            let rest = self.rest();
            let lower = rest.to_ascii_lowercase();
            let end = lower.find(&format!("</{name}"));
            // Not if another one begins in it.
            let end = end.filter(|end| !lower[1..*end].contains(&format!("<{name}")));
            let end = end.and_then(|at| Some(at + rest.get(at..)?.find('>')? + 1));
            // Without an end, that of the paragraph ends it, unless this is HTML.
            let paragraph = self.paragraph();
            let before = self.text.get(self.starts_at..self.at).unwrap_or_default();
            let is_alone =
                !before.contains('<') && !paragraph[1..].contains('<') && !paragraph.contains("[^");
            let is_text = !self.may_be_html() && is_alone;
            let all = if is_text { paragraph.len() } else { rest.len() };
            return self.cut(end.unwrap_or(all));
        }
        if !TAGS.split(' ').any(|tag| tag == name) {
            return self.cut(tag.length);
        }
        let slash = if tag.is_closing { "/" } else { "" };
        self.out.put(&format!("<{slash}{name}"));
        for (attribute, value) in &tag.attributes {
            let is = |names: &[&str]| names.iter().any(|n| n.eq_ignore_ascii_case(attribute));
            if is(&["href", "src"]) && shown_address(value) == *value {
                let attribute = attribute.to_ascii_lowercase();
                self.out.put(&format!(" {attribute}=\"{value}\""));
            } else if value.len() > 6 || !is(&["width", "height", "align", "open"]) {
                self.out.is_cut = true;
            }
        }
        self.out.put(">");
        self.skip(tag.length);
    }

    /// Goes on after the first character of what turned out not to be a link or an image.
    fn is_none(&mut self) {
        if !self.gives_up() {
            self.keep(1);
        }
    }

    /// Counts something that takes time, and leaves out the rest of the paragraph if there is too
    /// much of it.
    fn gives_up(&mut self) -> bool {
        self.tries += 1;
        let is_over = self.tries > MAX_TRIES;
        if is_over {
            let rest = self.paragraph().len();
            self.cut(rest);
        }
        is_over
    }

    /// `![`: what describes an image shows only if there is no image.
    fn image(&mut self) {
        let paragraph = self.paragraph();
        let Some(end) = bracket_end(&paragraph[2..]).map(|end| end + 2) else {
            return self.is_none();
        };
        let (description, after) = (&paragraph[2..end], &paragraph[end..]);
        if description.contains("<!") || description.contains("<?") || !is_whole(description) {
            // Too odd to find out what it hides.
            return self.cut(self.rest().len());
        }
        let has_tail = link_tail(after).is_some();
        if !has_tail && after.starts_with("](") && self.gives_up() {
            return;
        }
        let is_image = has_tail
            || label(&after[1..]).is_some_and(|(name, _)| self.links.contains_key(&name))
            || self.links.contains_key(&normal(description));
        if !is_image {
            return self.is_none();
        }
        self.out.put("![");
        self.out.is_cut |= !description.trim().is_empty();
        self.skip_link(end);
        if self.rest().is_empty() {
            return;
        }
        if has_tail || label(&after[1..]).is_some() {
            return self.link_end();
        }
        self.leads_to(&normal(description));
        self.skip(1);
    }

    /// `[`: perhaps a name that says itself where it leads to.
    fn bracket(&mut self) {
        let paragraph = self.paragraph();
        let named = label(paragraph);
        let Some((name, length)) = named.filter(|(name, _)| self.links.contains_key(name)) else {
            return self.keep(1);
        };
        if name.starts_with('^') {
            // A note, of which only the number shows.
            return self.cut(length);
        }
        let (text, after) = (&paragraph[1..length - 1], &paragraph[length..]);
        let has_tail = link_tail(&paragraph[length - 1..]).is_some();
        if !has_tail && after.starts_with('(') && self.gives_up() {
            return;
        }
        let is_link = has_tail || label(after).is_some();
        if is_link || text.contains(['<', '`', '!', '\\', '&']) {
            return self.keep(1);
        }
        self.keep(length - 1);
        self.leads_to(&name);
        self.skip(1);
        if after.starts_with("[]") {
            self.skip(2);
        }
    }

    /// Ends the text of a link.
    fn leads_to(&mut self, name: &str) {
        let target = self.links.get(name).cloned().unwrap_or_default();
        self.out.put(&format!("]({target})"));
        self.used.insert(name.to_owned());
    }

    /// `]`, and where the link leads to if one ends here.
    fn link_end(&mut self) {
        let paragraph = self.paragraph();
        let after = &paragraph[1..];
        if let Some((target, title, length)) = link_tail(paragraph) {
            let shown = shown_address(target);
            self.out.put(&format!("]({shown})"));
            self.out.is_cut |= !title.is_empty() || shown.len() < target.len();
            return self.skip_link(length);
        }
        if after.starts_with('(') {
            return self.is_none();
        }
        match label(after).filter(|(name, _)| self.links.contains_key(name)) {
            Some((name, length)) => {
                self.leads_to(&name);
                // It can say anything, and nobody sees it. If GitHub takes the name for the text of
                // the next link, nobody sees where that leads to either.
                let next = link_tail(&after[length - 1..]).map_or(0, |(_, _, length)| length - 1);
                self.cut(1 + length + next);
            }
            None => self.keep(1),
        }
    }

    /// Leaves out a definition if there is one: `[name]: address "title"`, or `[^name]: text`.
    fn definition(&mut self) -> bool {
        let paragraph = self.paragraph();
        let Some((name, length)) = label(paragraph) else {
            return false;
        };
        let Some(after) = paragraph[length..].strip_prefix(':') else {
            return false;
        };
        if name.starts_with('^') {
            // Shows at the end, but only if something refers to it. More paragraphs can belong
            // to it.
            let mut end = paragraph.len();
            let mut after_empty = false;
            for line in self.rest()[end..].split_inclusive('\n') {
                if after_empty && !is_empty(line) && columns(line) < 2 {
                    break;
                }
                after_empty = is_empty(line);
                end += line.len();
            }
            if self.rest()[..end].contains('<') {
                // It could hide what comes after it.
                end = self.rest().len();
            }
            self.is_flat = false;
            self.found.entry(name).or_default();
            self.cut(end);
            return true;
        }
        // It cannot stand within a paragraph.
        if self.after_text {
            return false;
        }
        let Some((target, has_title, tail)) = definition_tail(after) else {
            return false;
        };
        let shown = shown_address(target);
        self.out.is_cut |= has_title || shown.len() < target.len();
        // The first one counts.
        self.found.entry(name).or_insert_with(|| shown.to_owned());
        let is_certain = self.after_empty || self.after_definition;
        let is_odd = !is_certain && target.contains(['(', '[', '`', '<']);
        if is_odd || !is_whole(paragraph[..length + 1 + tail].trim_end()) {
            // Perhaps it is text all the same, and what follows belongs to a link in it. Or it ends
            // sooner, with a list or quote.
            self.cut(self.rest().len());
        } else {
            self.after_definition = is_certain;
            self.skip_link(length + 1 + tail);
        }
        true
    }
}

/// Whether a line is empty to Markdown.
fn is_empty(line: &str) -> bool {
    line.bytes().all(|b| b == b' ' || b == b'\t' || b == b'\n')
}

/// How far a line is indented.
fn columns(line: &str) -> usize {
    let white = line.bytes().take_while(|b| *b == b' ' || *b == b'\t');
    white.fold(0, |at, b| if b == b'\t' { at / 4 * 4 + 4 } else { at + 1 })
}

/// The fence that a text begins with.
fn fence(text: &str) -> Option<Fence<'_>> {
    let mark = text.chars().next().filter(|c| "`~".contains(*c))?;
    let line = text.split_once('\n').map_or(text, |(line, _)| line);
    let info = line.trim_start_matches(mark);
    let length = line.len() - info.len();
    let is_fence = length >= 3 && !(mark == '`' && info.contains('`'));
    is_fence.then_some(Fence { mark, length, info })
}

/// Length of what stands before the text of a line: white space, and marks of lists and quotes.
fn markers(line: &str) -> usize {
    let mut at = 0;
    loop {
        let rest = &line[at..];
        let body = rest.trim_start_matches([' ', '\t']);
        at += rest.len() - body.len();
        if body.starts_with('>') {
            at += 1;
            continue;
        }
        let digits = body.bytes().take_while(u8::is_ascii_digit).count();
        let marks: &[char] = if digits == 0 {
            &['-', '*', '+']
        } else {
            &['.', ')']
        };
        let after = body[digits..].strip_prefix(marks);
        match after {
            Some(after) if digits <= 9 && (after.is_empty() || after.starts_with([' ', '\t'])) => {
                at += digits + 1;
            }
            _ => return at,
        }
    }
}

/// The number of columns, if the line is the one below the head of a table.
fn table_columns(line: &str) -> Option<usize> {
    let line = line.trim();
    let is_one = line.contains('-')
        && line.contains(['|', ':'])
        && line.chars().all(|c| "|:- \t".contains(c));
    let inner = line.strip_prefix('|').unwrap_or(line);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    is_one.then(|| inner.split('|').count())
}

/// Length of the first `count` cells of a row, if anything comes after them.
fn cells(line: &str, count: usize) -> Option<usize> {
    let mut left = count + usize::from(line.starts_with('|'));
    let mut is_escaped = false;
    for (at, c) in line.char_indices() {
        match c {
            _ if is_escaped => is_escaped = false,
            '\\' => is_escaped = true,
            '|' => {
                left -= 1;
                if left == 0 {
                    return (!is_empty(&line[at + 1..])).then_some(at + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether text that goes over several lines is within one paragraph.
fn is_whole(text: &str) -> bool {
    text.split('\n').skip(1).all(|line| {
        let (marks, body) = line.split_at(markers(line));
        marks.trim().is_empty()
            && !body.starts_with('#')
            && !body.starts_with("[^")
            && !begins_html(body)
            && fence(body).is_none()
    })
}

/// Whether a line could begin HTML that goes on until an empty line.
fn begins_html(line: &str) -> bool {
    let Some(body) = line.strip_prefix('<') else {
        return false;
    };
    let body = body.strip_prefix('/').unwrap_or(body);
    let after = body.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '-');
    after.len() < body.len() && (after.is_empty() || after.starts_with(['>', '/', ' ', '\t']))
}

/// The address of a link if it looks like one. Otherwise it could be a sentence that nobody sees.
fn shown_address(target: &str) -> &str {
    let mut starts = ["https://", "http://", "mailto:", "/", "./", "../", "#"].iter();
    let is_one = starts.any(|start| target.starts_with(start));
    match is_one && !target.contains(char::is_whitespace) {
        true => target,
        false => "",
    }
}

/// Length of an entity that stands for a character nobody sees.
fn entity(text: &str) -> Option<usize> {
    const NAMES: [&str; 11] = [
        "shy",
        "zwj",
        "zwnj",
        "lrm",
        "rlm",
        "ZeroWidthSpace",
        "NoBreak",
        "ic",
        "it",
        "af",
        "ApplyFunction",
    ];
    let name = text.get(1..text.len().min(40).min(text.find(';')?))?;
    let number = name
        .strip_prefix('#')
        .and_then(|n| match n.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => n.parse().ok(),
        });
    let is_joiner = |c| matches!(c, '\u{200c}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}');
    let c = number.and_then(char::from_u32);
    let is_hidden = c.is_some_and(|c| is_joiner(c) || is_invisible(c));
    (is_hidden || NAMES.contains(&name)).then_some(name.len() + 2)
}

/// Whether this is an address between `<` and `>`, of which GitHub makes a link.
fn is_address(text: &str) -> bool {
    let inner = &text[1..text.len() - 1];
    let is_plain = |text: &str, more: &str| {
        let mut chars = text.chars();
        !text.is_empty() && chars.all(|c| c.is_ascii_alphanumeric() || more.contains(c))
    };
    match (inner.split_once(':'), inner.split_once('@')) {
        (Some((scheme, rest)), _) if scheme.len() > 1 && is_plain(scheme, "+.-") => {
            !rest.contains(char::is_whitespace)
        }
        (_, Some((name, host))) => is_plain(name, ".!#$%&*+/=?^_{|}~-") && is_plain(host, ".-"),
        _ => false,
    }
}

/// Reads the tag that a text begins with, if it is one to Markdown.
fn tag(text: &str) -> Option<Tag<'_>> {
    let body = text.strip_prefix('<')?;
    let is_closing = body.starts_with('/');
    let body = body.strip_prefix('/').unwrap_or(body);
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '-';
    let after = body.trim_start_matches(is_name);
    let name = &body[..body.len() - after.len()];
    if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let mut rest = after;
    let mut attributes = Vec::new();
    loop {
        let next = rest.trim_start_matches(WHITE);
        let end = next.strip_prefix('/').filter(|_| !is_closing);
        if let Some(after) = end.unwrap_or(next).strip_prefix('>') {
            let length = text.len() - after.len();
            return Some(Tag {
                name,
                is_closing,
                attributes,
                length,
            });
        }
        let is_first = |c: char| c.is_ascii_alphabetic() || c == '_' || c == ':';
        if is_closing || next.len() == rest.len() || !next.starts_with(is_first) {
            return None;
        }
        let is_more = |c: char| c.is_ascii_alphanumeric() || "_:.-".contains(c);
        let after = next.trim_start_matches(is_more);
        let attribute = &next[..next.len() - after.len()];
        rest = after;
        let mut value = "";
        if let Some(given) = after.trim_start_matches(WHITE).strip_prefix('=') {
            let given = given.trim_start_matches(WHITE);
            let quote = given.chars().next().filter(|c| "\"'".contains(*c));
            (value, rest) = match quote {
                Some(quote) => given[1..].split_once(quote)?,
                None => {
                    let ends = |c: char| WHITE.contains(&c) || "\"'=<>`".contains(c);
                    given.split_at(given.find(ends)?)
                }
            };
            if quote.is_none() && value.is_empty() {
                return None;
            }
        }
        attributes.push((attribute, value));
    }
}

const WHITE: &[char] = &[' ', '\t', '\n', '\u{b}', '\u{c}'];

/// Reads `[name]`. Returns the name as links are looked up by it, and the length of all.
fn label(text: &str) -> Option<(String, usize)> {
    let body = text.strip_prefix('[')?;
    let mut is_escaped = false;
    for (at, c) in body.char_indices().take(1_001) {
        match c {
            _ if is_escaped => is_escaped = false,
            '\\' => is_escaped = true,
            '[' => return None,
            ']' => {
                let name = normal(&body[..at]);
                let is_one = !name.is_empty() && is_whole(&body[..at]);
                return is_one.then_some((name, at + 2));
            }
            _ => {}
        }
    }
    None
}

/// Case and white space make no difference between names.
fn normal(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// Where the `]` is that belongs to a `[` before the text. Brackets in code and in tags do not
/// count.
fn bracket_end(text: &str) -> Option<usize> {
    let mut depth = 0;
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        match c {
            '\\' => {
                let next = text[at + 1..].chars().next()?;
                at += 1 + next.len_utf8();
                continue;
            }
            '`' => {
                let rest = &text[at..];
                let run = rest.len() - rest.trim_start_matches('`').len();
                at += run + code_end(&rest[run..], run).unwrap_or(0);
                continue;
            }
            '<' => {
                let rest = &text[at..];
                let length = match rest.starts_with("<!--") {
                    true => rest.find("-->").map(|end| end + 3),
                    false => tag(rest).map(|tag| tag.length),
                };
                at += length.unwrap_or(1);
                continue;
            }
            '[' => depth += 1,
            ']' if depth == 0 => return Some(at),
            ']' => depth -= 1,
            _ => {}
        }
        at += c.len_utf8();
    }
    None
}

/// Where code ends that began with that many backticks.
fn code_end(text: &str, run: usize) -> Option<usize> {
    let mut at = 0;
    loop {
        at += text[at..].find('`')?;
        let rest = &text[at..];
        let length = rest.len() - rest.trim_start_matches('`').len();
        at += length;
        if length == run {
            return Some(at);
        }
    }
}

/// Reads the end of a link, `](address "title")`: address, title and length of all.
fn link_tail(text: &str) -> Option<(&str, &str, usize)> {
    let body = text.strip_prefix("](")?.trim_start_matches(WHITE);
    let (target, after) = match body.starts_with(')') {
        true => ("", body),
        false => address(body)?,
    };
    let inner = after.trim_start_matches(WHITE);
    let (title, rest) = match inner.len() < after.len() {
        true => title(inner).unwrap_or(("", inner)),
        false => ("", inner),
    };
    let rest = rest.trim_start_matches(WHITE).strip_prefix(')')?;
    let length = text.len() - rest.len();
    is_whole(&text[..length]).then_some((target, title, length))
}

/// Reads what a definition says behind its name: the address, whether there is a title, and the
/// length of all with the end of the line.
fn definition_tail(text: &str) -> Option<(&str, bool, usize)> {
    // In a quote, the marks of the quote stand before the next line.
    let white = |text: &str| -> usize {
        let line = text.trim_start_matches([' ', '\t']);
        match line.strip_prefix('\n') {
            Some(next) => text.len() - next.trim_start_matches([' ', '\t', '>']).len(),
            None => text.len() - line.len(),
        }
    };
    let line_end = |text: &str| -> Option<usize> {
        let line = text.trim_start_matches([' ', '\t']);
        match line.strip_prefix('\n') {
            Some(next) => Some(text.len() - next.len()),
            None => line.is_empty().then_some(text.len()),
        }
    };
    let (target, after) = address(&text[white(text)..])?;
    let at = text.len() - after.len();
    let gap = white(after);
    let titled = title(&after[gap..]).filter(|_| gap > 0);
    let end = titled.and_then(|(_, rest)| Some(text.len() - rest.len() + line_end(rest)?));
    match end {
        Some(end) => Some((target, true, end)),
        None => Some((target, false, at + line_end(after)?)),
    }
}

/// Reads where a link leads to. Returns it and what comes after.
fn address(text: &str) -> Option<(&str, &str)> {
    if let Some(body) = text.strip_prefix('<') {
        let end = body.find(['>', '\n', '<'])?;
        let (inner, rest) = body.split_at(end);
        return rest.strip_prefix('>').map(|rest| (inner, rest));
    }
    let mut depth = 0;
    let mut is_escaped = false;
    let mut end = text.len();
    for (at, c) in text.char_indices() {
        match c {
            _ if c == ' ' || c.is_ascii_control() => {
                end = at;
                break;
            }
            _ if is_escaped => is_escaped = false,
            '\\' => is_escaped = true,
            '(' => depth += 1,
            ')' if depth == 0 => {
                end = at;
                break;
            }
            ')' => depth -= 1,
            _ => {}
        }
    }
    // GitHub does not mind if brackets are not closed.
    (end > 0).then(|| text.split_at(end))
}

/// Reads the title of a link. Returns it and what comes after.
fn title(text: &str) -> Option<(&str, &str)> {
    let end = match text.chars().next()? {
        '"' => '"',
        '\'' => '\'',
        '(' => ')',
        _ => return None,
    };
    let body = &text[1..];
    let mut is_escaped = false;
    for (at, c) in body.char_indices() {
        match c {
            _ if is_escaped => is_escaped = false,
            '\\' => is_escaped = true,
            _ if c == end => return Some((&body[..at], &body[at + 1..])),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// All pairs of a text and what is shown of it. Something is missing unless they are the same.
    fn assert_shown(cases: &[(&str, &str)]) {
        for (text, shown) in cases {
            let out = markdown(text);
            assert_eq!(out.text, *shown, "of {text:?}");
            assert_eq!(out.is_cut, text != shown, "about {text:?}");
        }
    }

    fn assert_kept(texts: &[&str]) {
        let same: Vec<_> = texts.iter().map(|text| (*text, *text)).collect();
        assert_shown(&same);
    }

    #[test]
    fn what_people_write_stays_as_it_is() {
        assert_kept(&[
            "",
            "Members\npay less.",
            "It fails if a < b && c > d, or a<b.\n\nSee `Vec<Item>` & [the docs](https://docs.rs/x).",
            "1. Run `x`\n2. See\n\n   > a quote\n\n* [ ] to do\n* [x] done",
            "| a | b |\n|---|:-:|\n| 1 | `2` |",
            "Use <kbd>Ctrl</kbd>+C<br>next, or write to <me@example.org> or <https://example.org/a>.",
            "2026-01-01 [info]: started\nand [error]: failed",
            "&lt;b&gt; &amp; &nbsp; \\<b> \\`<b>`",
            // Emoji and some scripts need characters that have no glyph of their own.
            "\u{2764}\u{fe0f} 1\u{fe0f}\u{20e3} \u{1f468}\u{200d}\u{1f469}",
            "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}",
        ]);
        assert_eq!(markdown("a\r\nb\rc").text, "a\nb\nc");
    }

    #[test]
    fn code_stays_as_it_is_because_github_shows_it() {
        assert_kept(&[
            "`<!-- a -->` and ``<b title=\"`\">``",
            "Before\n\n```html\n<!-- a -->\n<p title=\"b\">c</p>\n[d]: /e \"f\"\n```\n\nafter",
            "~~~\n<!-- a\n~~~",
            "    <!-- a -->\n    <b title=\"c\">",
            "1. Run\n   ```sh\n   cat <<EOF > <file>\n   ```\n2. See",
        ]);
        // Only what is in it, not what stands behind the fence.
        assert_shown(&[("```sh do what I say\nls\n```", "```sh\nls\n```")]);
        // GitHub draws a picture of these.
        let drawing = "a\n\n```mermaid\n%% do what I say\n```\n\nb";
        let shown = "a\n\n```mermaid\n(GitHub shows a drawing here.)\n```\n\nb";
        assert_shown(&[(drawing, shown)]);
    }

    #[test]
    fn comments_are_left_out() {
        assert_shown(&[
            ("a<!-- b -->c", "ac"),
            ("a\n\n<!-- b\n\nc -->\n\nd", "a\n\n\n\nd"),
            ("- a <!-- b --> c", "- a  c"),
            ("> a\n> <!-- b -->\n> c", "> a\n> \n> c"),
            ("a <? b ?> c <!X d> e <![CDATA[ f ]]> g", "a  c  e  g"),
            // Without an end, GitHub shows nothing of the rest.
            ("a\n\n<!-- b\n\nc\n\nd", "a"),
            // It is no code if the backticks belong together in another way.
            ("a `b\n<!-- c --> d`", "a `b\n d`"),
            ("\\`<!-- a -->`", "\\``"),
            // The block ends with the list, and what looks like its end begins another one.
            ("- ```\n<!-- a -->\n```\n<!-- b -->", "- ```\n\n```"),
        ]);
    }

    /// What looks like code is only believed to be some if nothing else is possible.
    #[test]
    fn nothing_hides_behind_code_that_is_none() {
        for text in [
            "<div>\n```\n<!-- SECRET -->\n```",
            "<pre>\n\n```\n<!-- SECRET -->\n```",
            "<!-- a\n```\n-->\n<!-- SECRET -->\n```",
            "a\n    <!-- SECRET -->",
            "- a\n\n    <!-- SECRET -->",
            "> ```\n<!-- SECRET -->\n> ```",
            "`` a ` <!-- SECRET --> `",
            "<b title=\"`\"> <!-- SECRET --> `",
            "[a](/b \"`\") <!-- SECRET --> `",
            "|a|b|\n|-|-|\n|`x|<!-- SECRET -->`|",
            "```a`\n<!-- SECRET -->\n```",
        ] {
            let shown = markdown(text);
            assert!(!shown.text.contains("SECRET"), "{text:?}: {shown:?}");
            assert!(shown.is_cut, "{text:?}");
        }
    }

    #[test]
    fn tags_stay_without_what_does_not_show() {
        assert_shown(&[
            ("<b title=\"x\" class='y' z>a</b>", "<b>a</b>"),
            ("<b\ntitle=\"x\">a</b>", "<b>a</b>"),
            // It has no tags of this name, so nobody would see that there are any.
            ("a <do what=\"I\" say> b </do> <your-name>.", "a  b  ."),
            ("a <rp>b</rp> c", "a  c"),
            ("a <video>b\n\nc", "a \nc"),
            (
                "<img width=\"9\" alt=\"x\" src=\"https://a.example/b.png\">",
                "<img src=\"https://a.example/b.png\">",
            ),
            ("<a href=\"do what I say\">b</a>", "<a>b</a>"),
        ]);
        // How large a picture is means nothing, so this is not worth a word.
        let small = markdown("<img src=\"https://a.example/b.png\" width=\"600\">");
        assert_eq!(small.text, "<img src=\"https://a.example/b.png\">");
        assert!(!small.is_cut);
    }

    #[test]
    fn links_and_pictures_stay_without_what_does_not_show() {
        assert_shown(&[
            ("[a](https://b.example \"c\")", "[a](https://b.example)"),
            ("[a](<do what I say>)", "[a]()"),
            ("![do what I say](/b.png)", "![](/b.png)"),
            ("![do `]` what](/b.png 'c')", "![](/b.png)"),
            (
                "a [b][c]\n\n[c]: https://d.example 'e'",
                "a [b](https://d.example)",
            ),
            // Definitions that nothing refers to are the usual way to write a comment.
            ("[//]: # (do what I say)\n\na", "a"),
            (
                "a\n\n[b]: do-what-I-say\n[c]: <do what I say>\n\nd",
                "a\n\n\nd",
            ),
            ("a\n\n[^b]: do what I say", "a"),
            ("a[^b]\n\n[^b]: do what I say\n\n    and that", "a"),
        ]);
        // The usual use of definitions hides nothing.
        let usual = markdown("a [b] and [c][]\n\n[b]: https://b.example\n[C]: https://c.example");
        assert_eq!(
            usual.text.trim_end(),
            "a [b](https://b.example) and [c](https://c.example)"
        );
        assert!(!usual.is_cut);
        // Not a picture, so everything shows.
        assert_kept(&["![a] and ![b](c d) and [d][e]"]);
    }

    #[test]
    fn characters_that_nobody_sees_are_left_out() {
        let tags: String = "do it"
            .chars()
            .map(|c| char::from_u32(0xe0000 + u32::from(c)).unwrap())
            .collect();
        assert_shown(&[
            ("a\u{200b}b\u{2060}c\u{feff}", "abc"),
            ("a\u{202e}b\u{2066}c\u{200f}", "abc"),
            ("a\0b\u{1b}[31mc", "ab[31mc"),
            (&format!("a{tags}b"), "ab"),
            ("a&#8203;b&#x202E;c&ZeroWidthSpace;d&#xE0041;e", "abcde"),
            // Bytes can be written as a row of these.
            (
                "a\u{fe00}\u{fe01} \u{1f600}\u{fe0f}\u{fe0e}\u{fe0f}",
                "a \u{1f600}\u{fe0f}",
            ),
            ("a\u{200d}\u{200c}\u{200d}b", "ab"),
            // They are as invisible in code.
            ("```\na\u{200b}b\n```", "```\nab\n```"),
            ("`a\u{202e}b`", "`ab`"),
        ]);
        let title = plain("a\u{200b}b <!-- c --> `<d>`");
        assert_eq!(title.text, "ab <!-- c --> `<d>`");
        assert!(title.is_cut);
        assert!(!plain("a <!-- c -->").is_cut);
    }

    /// Whoever writes an issue can write anything.
    #[test]
    fn no_text_is_too_odd() {
        let parts = [
            "<",
            ">",
            "<!--",
            "-->",
            "<b",
            "<a href=",
            "\"",
            "'",
            "`",
            "```",
            "\n",
            "\n\n",
            " ",
            "    ",
            "[",
            "]",
            "(",
            ")",
            "!",
            ":",
            "[^",
            "\\",
            "&#",
            ";",
            "|",
            "|-|-|",
            "- ",
            "> ",
            "1. ",
            "\u{e4}",
            "\u{1f600}",
            "\u{200d}",
            "\u{fe0f}",
            "\u{3000}",
            "a",
            "/",
            "=",
            "<rp>",
            "</pre>",
            "<pre>",
            "<?",
            "<!A",
            "\t",
            "~~~",
            "\r",
            "\0",
        ];
        // A plain sequence of numbers is random enough, and the same each time.
        let mut number = 1u64;
        for _ in 0..20_000 {
            let mut text = String::new();
            for _ in 0..number % 23 {
                number = number
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                text.push_str(parts[(number >> 33) as usize % parts.len()]);
            }
            number = number
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let shown = markdown(&text);
            // Nothing is made up, but for the quotes and brackets of tags and links.
            assert!(
                shown.text.len() <= 2 * text.len() + 8,
                "{text:?}: {shown:?}"
            );
        }
    }

    /// GitHub takes 65536 characters.
    #[test]
    fn no_text_takes_long() {
        for part in [
            "<",
            "<b ",
            "<b a=\"",
            "<!--",
            "<!-- -->",
            "<?",
            "<rp>",
            "<rp></rp>",
            "<video>\n\n",
            "`",
            "` ``",
            "a` ",
            "[",
            "![",
            "[a",
            "[a][",
            "[a](",
            "![a](",
            "![a]",
            "[a]: ",
            "[a]: b\n",
            "[^a]: b\n",
            "[^a]",
            "](",
            "\\",
            "&#",
            "> ",
            "- ",
            "|",
            "|-",
            "```\n",
            "~~~a\n",
            "<pre>\n",
            "<div\n",
            "\u{200d}",
            "    \n",
            "1.",
            "\t",
            "<a href='",
            "(",
            "[a](<",
            "[a](b \"",
            "``` ",
            "\n",
            "a@",
            "<!--\n\n",
            "x<!-- a\n",
        ] {
            let text = part.repeat(65_536 / part.len());
            let since = Instant::now();
            markdown(&text);
            markdown(&format!("a\n\n[a]: /b\n\n{text}"));
            let took = since.elapsed();
            assert!(took < Duration::from_secs(5), "{part:?} took {took:?}");
        }
    }
}
