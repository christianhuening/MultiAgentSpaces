//! Output for people. Text from the space goes through [`one_line`], or through [`block`] and
//! an indentation, before it is shown.

pub use mas_vocab::{block, one_line};

/// How much of a digest or commit id is shown.
const SHOWN: usize = 12;

/// Before the digest of a blob, with the name of its hash function or without, and as part of the
/// command that prints it.
const BLOB: [&str; 4] = ["blob ", "blob sha256:", "blob get ", "blob get sha256:"];

/// Shortens every run of 40 or more hexadecimal digits, that is commit ids, keys and
/// digests, to the first twelve. Not those of blobs, which are there to be fetched: `mas blob
/// get` takes nothing less.
pub fn abbreviate(text: &str) -> String {
    let is_hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(is_hex) {
        let (before, tail) = rest.split_at(start);
        let end = tail.find(|c| !is_hex(c)).unwrap_or(tail.len());
        let (run, after) = tail.split_at(end);
        out.push_str(before);
        let is_long = run.len() >= 40 && !BLOB.iter().any(|blob| out.ends_with(blob));
        out.push_str(if is_long { &run[..SHOWN] } else { run });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// A text of several lines that somebody else wrote, indented so that none of its lines looks
/// like one of the program's own.
pub fn indented(text: &str, indent: &str) -> String {
    let lines: Vec<String> = block(text.trim_end())
        .lines()
        .map(|l| format!("{indent}{l}"))
        .collect();
    lines.join("\n")
}

/// What stands for lines that are not shown.
const MORE: &str = "[...]";

/// At most the first `lines` of a text, fit to be shown.
pub fn beginning(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.trim_end().lines().collect();
    let mut shown = all[..lines.min(all.len())].to_vec();
    if shown.len() < all.len() {
        shown.push(MORE);
    }
    block(&shown.join("\n"))
}

/// At most the last `lines` of a text, fit to be shown.
pub fn ending(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.trim_end().lines().collect();
    let mut shown = all[all.len().saturating_sub(lines)..].to_vec();
    if shown.len() < all.len() {
        shown.insert(0, MORE);
    }
    block(&shown.join("\n"))
}

/// Breaks a text into lines of at most `width` characters, where possible, each beginning
/// with `indent`.
pub fn wrap(text: &str, width: usize, indent: &str) -> String {
    let mut out = String::new();
    let mut length = 0;
    for word in text.split_whitespace() {
        let size = word.chars().count();
        if length > 0 && length + 1 + size > width {
            out.push('\n');
            length = 0;
        }
        if length == 0 {
            out.push_str(indent);
            length = indent.len();
        } else {
            out.push(' ');
            length += 1;
        }
        out.push_str(word);
        length += size;
    }
    out
}

/// A table with left-aligned columns, two spaces apart. The first row is the heading. No
/// cell leaves its line.
pub fn table(rows: &[Vec<String>]) -> String {
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| one_line(cell)).collect())
        .collect();
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|i| {
            let cells = rows.iter().filter_map(|r| r.get(i));
            cells.map(|c| c.chars().count()).max().unwrap_or(0)
        })
        .collect();
    let line = |row: &[String]| {
        let cells = row.iter().zip(&widths);
        let padded: Vec<String> = cells.map(|(c, w)| format!("{c:<w$}")).collect();
        padded.join("  ").trim_end().to_owned() + "\n"
    };
    let mut out = String::new();
    for (i, row) in rows.iter().enumerate() {
        out.push_str(&line(row));
        if i == 0 {
            let rule: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
            out.push_str(&line(&rule));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_hex_is_cut() {
        let commit = "2610365f6b0e9a25507c658ae42c2ebaa7d6e10e";
        assert_eq!(
            abbreviate(&format!(
                "a at {commit}, sha256:{commit}{}/1",
                "0".repeat(24)
            )),
            "a at 2610365f6b0e, sha256:2610365f6b0e/1"
        );
        // Nobody could fetch these otherwise.
        let digest = format!("sha256:{commit}{}", "0".repeat(24));
        let text = format!("log: blob {digest}; kit {digest}; blob {}", &digest[7..]);
        let shown = format!(
            "log: blob {digest}; kit sha256:2610365f6b0e; blob {}",
            &digest[7..]
        );
        assert_eq!(abbreviate(&text), shown);
        let command = format!("log: mas blob get {digest}.");
        assert_eq!(abbreviate(&command), command);
        for same in ["", "facade decade 1234567", "ünï"] {
            assert_eq!(abbreviate(same), same);
        }
    }

    #[test]
    fn columns_line_up() {
        let row = |a: &str, b: &str| vec![a.to_owned(), b.to_owned()];
        assert_eq!(
            table(&[row("a", "bcd"), row("long", "")]),
            "a     bcd\n----  ---\nlong\n"
        );
    }

    #[test]
    fn lines_are_broken_between_words() {
        let wrapped = wrap(&"word ".repeat(40), 72, "  ");
        assert!(wrapped
            .lines()
            .all(|l| l.starts_with("  word") && l.len() <= 72));
        assert_eq!(wrapped.split_whitespace().count(), 40);
        assert_eq!(
            wrap(&"x".repeat(200), 72, " "),
            format!(" {}", "x".repeat(200))
        );
    }

    #[test]
    fn long_texts_are_cut_at_lines() {
        let text = "a\nb\x1b\nc\n";
        assert_eq!(beginning(text, 2), "a\nb\\u{1b}\n[...]");
        assert_eq!(ending(text, 2), "[...]\nb\\u{1b}\nc");
        for same in [beginning(text, 3), ending(text, 3)] {
            assert_eq!(same, "a\nb\\u{1b}\nc");
        }
        assert_eq!(beginning("", 1) + &ending("", 1), "");
    }

    #[test]
    fn no_text_passes_for_a_line_of_the_program() {
        let cell = |s: &str| vec![s.to_owned()];
        let rows = [cell("problem"), cell("x\n#7  open\x1b[31m")];
        let table = table(&rows);
        assert_eq!(table.lines().count(), 3, "{table}");
        assert!(table.ends_with("x\\n#7  open\\u{1b}[31m\n"), "{table}");
        assert_eq!(indented("a\n#7: b\rc\n", "  "), "  a\n  #7: b\\rc");
    }
}
