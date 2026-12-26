//! Keeping the worker's own credentials out of what it publishes.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::Path;

use mas_trust::KeyPair;

use crate::workspace::Contents;

/// Shorter values would be found in ordinary text, and no real credential is that short.
const MIN_LEN: usize = 8;

/// Longest free text put into a release reason, which the kernel limits to 1024 bytes.
const MAX_REASON: usize = 1000;

/// What to call the worker's own key, and any key file.
const OWN_KEY: &str = "this worker's signing key";
const KEY_FILE: &str = "a private key file";

/// What stands in the place of a secret.
const MASK: &str = "[redacted]";

/// Hexadecimal digits of a secret key.
const KEY_DIGITS: usize = 64;

/// Credential values and what to call them. Deliberately without `Debug`.
pub(crate) struct Secrets {
    values: Vec<(String, Vec<u8>)>,
    /// The worker's signing key.
    own: KeyPair,
}

impl Secrets {
    /// The worker's key, the values of all variables that look like credentials, of this
    /// process and of its agents, and `extra`.
    pub(crate) fn collect(
        own: &KeyPair,
        agent_env: &BTreeMap<String, String>,
        extra: &[String],
    ) -> Self {
        let given = agent_env.iter().map(|(n, v)| (n.into(), v.into()));
        Self::from_vars(own, std::env::vars_os().chain(given), extra)
    }

    fn from_vars(
        own: &KeyPair,
        vars: impl Iterator<Item = (OsString, OsString)>,
        extra: &[String],
    ) -> Self {
        let env = vars.filter_map(|(name, value)| {
            let name = name.to_string_lossy().into_owned();
            looks_secret(&name).then(|| {
                let what = format!("the value of environment variable {name}");
                (what, value.into_encoded_bytes())
            })
        });
        let extra = extra.iter().map(|v| {
            let what = "the value of a configured secret".to_owned();
            (what, v.clone().into_bytes())
        });
        Secrets {
            values: env
                .chain(extra)
                .map(|(what, value)| (what, value.trim_ascii().to_vec()))
                .filter(|(_, value)| value.len() >= MIN_LEN)
                .collect(),
            own: own.clone(),
        }
    }

    /// Names the secrets that occur in `bytes`.
    fn find(&self, bytes: &[u8]) -> Vec<&str> {
        let mut found: Vec<&str> = self
            .values
            .iter()
            .filter(|(_, value)| contains(bytes, value))
            .map(|(what, _)| what.as_str())
            .collect();
        if self.own.is_secret_in(bytes) {
            found.push(OWN_KEY);
        }
        if has_key_file(bytes) {
            found.push(KEY_FILE);
        }
        found
    }

    /// Where the worker's secret key is in `text` for the first time.
    fn own_key(&self, text: &str) -> Option<Range<usize>> {
        let bytes = text.as_bytes();
        if !self.own.is_secret_in(bytes) {
            return None;
        }
        // The key pair only says whether the secret is there. If it is in a piece, it is in
        // every larger one, so its ends can be found by halving.
        let mut end = first(0..bytes.len(), |end| self.own.is_secret_in(&bytes[..end]));
        let beyond = first(0..end, |at| !self.own.is_secret_in(&bytes[at..end]));
        let mut start = beyond.saturating_sub(1);
        while !text.is_char_boundary(start) {
            start -= 1;
        }
        while !text.is_char_boundary(end) {
            end += 1;
        }
        Some(start..end)
    }

    /// Names a secret that a diff of the workspace adds. What its old side shows as well
    /// is no news: the repository has it already, and refusing would make it impossible to
    /// remove it. `before` is the workspace as it was at the base commit.
    pub(crate) fn find_in_diff(
        &self,
        diff: &[u8],
        workspace: &Path,
        touched: &[String],
        before: &Contents,
    ) -> io::Result<Option<&str>> {
        let sides = Sides::of(diff)?;
        let mut found = self.find(&sides.added);
        if !found.is_empty() {
            let old = self.find(&sides.old);
            found.retain(|what| !old.contains(what));
        }
        for path in touched {
            if let Some(new) = before.new_part(path) {
                found.extend(self.find(new.as_bytes()));
            }
        }
        // Compressed in the diff, both sides, so the file itself is searched.
        if found.is_empty() && sides.binary.contains(&true) {
            // The diff has the files in the order of `touched`, but two entries for one
            // whose type changed. All are searched then.
            let aligned = sides.binary.len() == touched.len();
            for (i, path) in touched.iter().enumerate() {
                let path = workspace.join(path);
                let wanted = !aligned || sides.binary[i];
                // Not so if it was deleted. git has read it, so there are no other errors.
                if wanted && fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                    found.extend(self.find(&fs::read(&path)?));
                }
            }
        }
        Ok(found.first().copied())
    }

    /// Replaces every secret in a text.
    pub(crate) fn mask(&self, text: &str) -> String {
        let mut text = self
            .values
            .iter()
            .filter_map(|(_, value)| std::str::from_utf8(value).ok())
            .fold(text.to_owned(), |t, value| t.replace(value, MASK));
        while let Some(at) = self.own_key(&text) {
            text.replace_range(at, MASK);
        }
        text
    }

    /// Replaces every secret in a text of a report, and that in any key file, whosever it is: with
    /// such a file in it, a patch would be held back, but an agent can copy one into its report.
    pub(crate) fn mask_report(&self, text: &str) -> String {
        let mut text = self.mask(text);
        if has_key_file(text.as_bytes()) {
            let keys: Vec<_> = file_keys(text.as_bytes()).collect();
            // From the end, so that the others stay where they are.
            for at in keys.into_iter().rev() {
                text.replace_range(at, MASK);
            }
        }
        text
    }

    /// Text fit for a release reason.
    pub(crate) fn reason(&self, text: &str) -> String {
        clip(&self.mask(text), MAX_REASON)
    }
}

/// The text of a diff, apart into what it adds and what was there before, without the first
/// character of each line, so that values of several lines are found as well.
#[derive(Default)]
struct Sides {
    added: Vec<u8>,
    /// Removed lines and context.
    old: Vec<u8>,
    /// For each file, whether it is binary.
    binary: Vec<bool>,
}

impl Sides {
    fn of(diff: &[u8]) -> io::Result<Self> {
        let mut sides = Sides::default();
        // Lines of the current hunk still to come. Counting them is the only way to tell a
        // file header from an added line that looks like one.
        let (mut old, mut new) = (0usize, 0usize);
        for line in diff.split_inclusive(|b| *b == b'\n') {
            if old > 0 || new > 0 {
                let text = &line[1..];
                match line[0] {
                    b'+' => {
                        sides.added.extend_from_slice(text);
                        new = new.saturating_sub(1);
                    }
                    b'-' => {
                        sides.old.extend_from_slice(text);
                        old = old.saturating_sub(1);
                    }
                    b' ' => {
                        sides.old.extend_from_slice(text);
                        old = old.saturating_sub(1);
                        new = new.saturating_sub(1);
                    }
                    // "No newline at end of file"
                    b'\\' => {}
                    _ => return Err(io::Error::other("the diff has a malformed hunk")),
                }
            } else if line.starts_with(b"diff --git ") {
                sides.binary.push(false);
            } else if line.starts_with(b"GIT binary patch") {
                if let Some(last) = sides.binary.last_mut() {
                    *last = true;
                }
            } else if line.starts_with(b"@@ ") {
                (old, new) = hunk_size(line)
                    .ok_or_else(|| io::Error::other("the diff has a malformed hunk header"))?;
            }
        }
        Ok(sides)
    }
}

/// Reads `@@ -1,2 +3,4 @@`, where a missing count means one.
fn hunk_size(line: &[u8]) -> Option<(usize, usize)> {
    let mut parts = line.split(|b| *b == b' ').skip(1);
    let mut count = |sign: u8| {
        let range = std::str::from_utf8(parts.next()?.strip_prefix(&[sign])?).ok()?;
        match range.split_once(',') {
            Some((_, count)) => count.parse().ok(),
            None => Some(1),
        }
    };
    Some((count(b'-')?, count(b'+')?))
}

/// The first number in `range` for which `holds`, or its end. `holds` must hold for all
/// larger ones then.
fn first(range: Range<usize>, holds: impl Fn(usize) -> bool) -> usize {
    let (mut low, mut high) = (range.start, range.end);
    while low < high {
        let middle = low + (high - low) / 2;
        if holds(middle) {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    low
}

pub(crate) fn contains(bytes: &[u8], value: &[u8]) -> bool {
    bytes.windows(value.len()).any(|w| w == value)
}

/// Unbroken rows of hexadecimal digits that are long enough for a key.
fn rows(bytes: &[u8]) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || loop {
        let start = at + bytes[at..].iter().position(u8::is_ascii_hexdigit)?;
        let digits = bytes[start..].iter().take_while(|b| b.is_ascii_hexdigit());
        at = start + digits.count();
        if at - start >= KEY_DIGITS {
            return Some(start..at);
        }
    })
}

/// Whether there is something like `"secret": "<64 digits>"` beside a key id, as in the
/// files `KeyPair::save` writes, whosever key it is.
fn has_key_file(bytes: &[u8]) -> bool {
    file_keys(bytes).next().is_some() && contains(bytes, b"\"ed25519:")
}

/// Where such digits are.
fn file_keys(bytes: &[u8]) -> impl Iterator<Item = Range<usize>> + '_ {
    let is_value = |row: &Range<usize>| {
        let before = bytes[..row.start].strip_suffix(b"\"");
        before
            .and_then(|b| b.trim_ascii_end().strip_suffix(b":"))
            .is_some_and(|b| b.trim_ascii_end().ends_with(b"\"secret\""))
    };
    rows(bytes).filter(is_value)
}

/// Whether a variable probably holds a credential. The same words as in `mas-harness`.
pub(crate) fn looks_secret(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "APIKEY",
        "API_KEY",
    ]
    .iter()
    .any(|word| name.contains(word))
        || name.ends_with("_KEY")
}

/// Shortens `text` to at most `max` bytes on a character boundary.
pub(crate) fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mark = "...";
    let mut end = max - mark.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{mark}", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secrets(vars: &[(&str, &str)]) -> Secrets {
        let vars = vars.iter().map(|(k, v)| (k.into(), v.into()));
        Secrets::from_vars(
            &KeyPair::from_seed([0xa7; 32]),
            vars,
            &["configured-value".into()],
        )
    }

    fn find(s: &Secrets, diff: &str) -> Option<String> {
        let found = s.find_in_diff(diff.as_bytes(), Path::new("/"), &[], &Contents::default());
        found.unwrap().map(str::to_owned)
    }

    /// A diff that adds these lines to an empty file.
    fn adding(lines: &str) -> String {
        let n = lines.lines().count();
        let added: String = lines.lines().map(|l| format!("+{l}\n")).collect();
        format!("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -0,0 +1,{n} @@\n{added}")
    }

    #[test]
    fn finds_values_of_credential_variables_only() {
        let s = secrets(&[
            ("SOME_API_KEY", "abcdefgh1"),
            ("HOME", "/home/user"),
            ("MAX_TOKENS", "20000"),
        ]);
        assert_eq!(
            find(&s, &adding("x = 'abcdefgh1'")).as_deref(),
            Some("the value of environment variable SOME_API_KEY")
        );
        assert!(find(&s, &adding("configured-value")).is_some());
        assert_eq!(find(&s, &adding("/home/user 20000 abcdefgh")), None);
        assert_eq!(s.mask("a abcdefgh1 b"), "a [redacted] b");
    }

    #[test]
    fn knows_the_credentials_that_agents_are_given() {
        let given = [("STAGING_TOKEN".to_owned(), "abcdefgh2".to_owned())];
        let s = Secrets::collect(&KeyPair::from_seed([0xa7; 32]), &given.into(), &[]);
        assert_eq!(
            find(&s, &adding("abcdefgh2")).as_deref(),
            Some("the value of environment variable STAGING_TOKEN")
        );
    }

    #[test]
    fn finds_only_what_a_diff_adds() {
        let s = secrets(&[]);
        let v = "configured-value";
        let head = format!("diff --git a/{v} b/{v}\n--- a/{v}\n+++ b/{v}\n");
        let hunk = |lines: &str| format!("{head}@@ -1,2 +1,2 @@ {v}\n{lines}");
        assert_eq!(find(&s, &hunk(&format!(" {v}\n-a\n+b\n"))), None);
        assert_eq!(find(&s, &hunk(&format!(" x\n-{v}\n+b\n"))), None);
        assert_eq!(find(&s, &hunk(&format!(" x\n-{v}\n+b {v}\n"))), None);
        assert!(find(&s, &hunk(&format!(" x\n-a\n+{v}\n"))).is_some());
        // An added line that looks like a header, and one after the end of the old file.
        assert!(find(&s, &hunk(&format!(" x\n-a\n+++ b/{v}\n"))).is_some());
        let end = format!("@@ -1 +1,2 @@\n-a\n\\ No newline at end of file\n+a\n+{v}\n");
        assert!(find(&s, &format!("{head}{end}")).is_some());
        // Rather an error than something overlooked.
        for bad in ["@@ nonsense\n", "@@ -1 +1 @@\nx\n"] {
            let found = s.find_in_diff(bad.as_bytes(), Path::new("/"), &[], &Contents::default());
            assert!(found.is_err(), "{bad}");
        }
    }

    #[test]
    fn finds_values_of_several_lines_in_binary_files_and_in_new_paths() {
        let s = secrets(&[("DEPLOY_KEY", "-----BEGIN\nabc\n-----END\n")]);
        assert!(find(&s, &adding("-----BEGIN\nabc\n-----END")).is_some());

        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("x.bin"), b"\0configured-value\0").unwrap();
        fs::write(dir.path().join("y.txt"), b"a\nconfigured-value\n").unwrap();
        let before = crate::workspace::contents(dir.path()).unwrap();
        let find = |diff: &str, touched: &[&str]| {
            let touched: Vec<_> = touched.iter().map(|t| (*t).to_owned()).collect();
            let found = s.find_in_diff(diff.as_bytes(), dir.path(), &touched, &before);
            found.unwrap().is_some()
        };
        let binary = "diff --git a/x b/x\nGIT binary patch\nliteral 3\n";
        let text = "diff --git a/y b/y\n@@ -1 +1 @@\n-b\n+a\n";
        assert!(find(binary, &["x.bin"]));
        assert!(find(&format!("{binary}{text}"), &["x.bin", "y.txt"]));
        // Unchanged text beside a binary file.
        assert!(!find(&format!("{binary}{text}"), &["gone", "y.txt"]));
        assert!(find("", &["configured-value/x"]));
    }

    #[test]
    fn finds_keys() {
        let s = secrets(&[]);
        let own = "a7".repeat(32);
        // In base64: the key as such, and after one and two other bytes.
        let base64 = "p6en".repeat(10) + "p6c=";
        let after_one = "AKen".to_owned() + &"p6en".repeat(10);
        let after_two = "AAGn".to_owned() + &"p6en".repeat(10) + "pw==";
        let zeros = "0".repeat(5000);
        for text in [
            own.clone(),
            own.to_uppercase(),
            format!("ff{own}0"),
            format!("{zeros}{own}{zeros}"),
            base64.clone(),
            after_one,
            after_two,
        ] {
            assert_eq!(find(&s, &adding(&text)).as_deref(), Some(OWN_KEY), "{text}");
        }
        assert_eq!(s.mask(&format!("é {own}.")), "é [redacted].");
        let twice = format!("é{own} {base64}é");
        // The rest of the base64 stands for four bits of the key.
        assert_eq!(s.mask(&twice), "é[redacted] [redacted]c=é");
        assert_eq!(s.mask(&own), "[redacted]");
        let public = KeyPair::from_seed([0xa7; 32]).public().to_hex();
        assert_eq!(find(&s, &adding(&public)), None);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k");
        KeyPair::from_seed([3; 32]).save(&path).unwrap();
        let file = fs::read_to_string(&path).unwrap();
        assert_eq!(find(&s, &adding(&file)).as_deref(), Some(KEY_FILE));
        let compact: String = file.split_whitespace().collect();
        assert_eq!(find(&s, &adding(&compact)).as_deref(), Some(KEY_FILE));
        let masked = s.mask_report(&format!("é {file} and {compact}"));
        assert!(!masked.contains(&"03".repeat(32)), "{masked}");
        assert_eq!(masked.matches("\"[redacted]\"").count(), 2, "{masked}");
    }

    #[test]
    fn clips_on_a_character_boundary() {
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("ééé", 5), "é...");
        assert_eq!(clip("éééé", 6), "é...");
    }
}
