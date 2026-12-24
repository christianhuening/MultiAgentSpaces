//! Masking of credentials in text that leaves the process.
//!
//! Best effort by nature: a value that an agent encodes or splits up is not recognised.

use crate::HarnessEvent;

const MASK: &str = "[redacted]";

/// Shorter values are not masked: replacing them would garble ordinary text, and no real
/// credential is that short.
const MIN_SECRET: usize = 8;

/// Credential values known to a run. Deliberately without `Debug`.
#[derive(Clone, Default)]
pub(crate) struct Secrets(Vec<String>);

impl Secrets {
    pub(crate) fn new(value: &str) -> Self {
        let value = value.trim();
        Self(if value.len() >= MIN_SECRET {
            vec![value.to_owned()]
        } else {
            Vec::new()
        })
    }

    /// Masks the known values only. For text that goes back to the agent, which must not
    /// see source code changed because it resembles a key.
    pub(crate) fn mask(&self, text: &str) -> String {
        self.0
            .iter()
            .fold(text.to_owned(), |text, secret| text.replace(secret, MASK))
    }

    /// Masks the known values and everything that looks like a key.
    pub(crate) fn scrub(&self, text: &str) -> String {
        redact(&self.mask(text))
    }

    /// Applies [`Self::scrub`] to the free text of an event.
    pub(crate) fn scrub_event(&self, mut event: HarnessEvent) -> HarnessEvent {
        match &mut event {
            HarnessEvent::Progress { text }
            | HarnessEvent::Refused { reason: text }
            | HarnessEvent::Done { summary: text }
            | HarnessEvent::Failed { error: text }
            | HarnessEvent::Unavailable { error: text } => *text = self.scrub(text),
            HarnessEvent::Usage { .. } | HarnessEvent::LimitHit { .. } => {}
        }
        event
    }

    /// Length of the longest beginning of a known value that `bytes` ends with, for text
    /// whose rest was cut off.
    pub(crate) fn cut_at_end(&self, bytes: &[u8]) -> usize {
        self.longest(|secret, len| bytes.ends_with(&secret[..len]))
    }

    /// The same for the end of a value at the start of `bytes`.
    pub(crate) fn cut_at_start(&self, bytes: &[u8]) -> usize {
        self.longest(|secret, len| bytes.starts_with(&secret[secret.len() - len..]))
    }

    fn longest(&self, matches: impl Fn(&[u8], usize) -> bool) -> usize {
        self.0
            .iter()
            .filter_map(|secret| {
                let secret = secret.as_bytes();
                // Less than four characters give nothing away.
                (4..=secret.len()).rev().find(|len| matches(secret, *len))
            })
            .max()
            .unwrap_or(0)
    }
}

/// Masks anything that looks like an `sk-…` key.
pub(crate) fn redact(text: &str) -> String {
    let is_key_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    text.split_inclusive(|c| !is_key_char(c))
        .map(|chunk| {
            let word = chunk.trim_end_matches(|c| !is_key_char(c));
            // The longer prefix is unmistakable, so it also counts inside a word, as
            // after the `n` of an escaped line break.
            let start = if word.starts_with("sk-") {
                Some(0)
            } else {
                word.find("sk-ant-")
            };
            match start {
                Some(start) if word.len() - start >= 12 => {
                    format!("{}{MASK}{}", &word[..start], &chunk[word.len()..])
                }
                _ => chunk.to_owned(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_keys_only() {
        assert_eq!(
            redact("bad key \"sk-ant-api03-abc_DEF\", task-force-one sk-1"),
            "bad key \"[redacted]\", task-force-one sk-1"
        );
        assert_eq!(redact(r"a\nsk-ant-api03-abc é"), r"a\n[redacted] é");
    }

    #[test]
    fn known_values_are_masked_in_every_text() {
        let secrets = Secrets::new("supersecret\n");
        let text = || "x=supersecret sk-ant-api03-abc".to_owned();
        assert_eq!(
            secrets.mask(&text()),
            "x=[redacted] sk-ant-api03-abc",
            "only the known value"
        );
        let clean = || "x=[redacted] [redacted]".to_owned();
        for (event, expected) in [
            (
                HarnessEvent::Progress { text: text() },
                HarnessEvent::Progress { text: clean() },
            ),
            (
                HarnessEvent::Refused { reason: text() },
                HarnessEvent::Refused { reason: clean() },
            ),
            (
                HarnessEvent::Done { summary: text() },
                HarnessEvent::Done { summary: clean() },
            ),
            (
                HarnessEvent::Failed { error: text() },
                HarnessEvent::Failed { error: clean() },
            ),
        ] {
            assert_eq!(secrets.scrub_event(event), expected);
        }
        assert_eq!(Secrets::new("1").mask("1 of 1"), "1 of 1");
    }

    #[test]
    fn finds_values_cut_in_two() {
        let secrets = Secrets::new("supersecret");
        assert_eq!(secrets.cut_at_end(b"x supers"), 6);
        assert_eq!(secrets.cut_at_start(b"ecret y"), 5);
        assert_eq!(secrets.cut_at_end(b"its"), 0);
    }
}
