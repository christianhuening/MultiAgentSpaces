use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A duration as people write it: `250ms`, `5s`, `30m`, `2h`, `90d`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Span(pub Duration);

const UNITS: [(&str, u64); 5] = [
    ("ms", 1),
    ("s", 1_000),
    ("m", 60_000),
    ("h", 3_600_000),
    ("d", 86_400_000),
];

impl FromStr for Span {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let digits = s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let (number, unit) = s.split_at(digits);
        let ms = UNITS
            .iter()
            .find(|(name, _)| *name == unit)
            .zip(number.parse::<u64>().ok())
            .and_then(|((_, ms), n)| n.checked_mul(*ms));
        // Bounded so that adding one to a point in time cannot overflow.
        match ms.filter(|ms| *ms <= 1_000 * 365 * 86_400_000) {
            Some(ms) => Ok(Span(Duration::from_millis(ms))),
            None => Err(format!(
                "{s:?} is no duration; write for example 250ms, 5s, 30m, 2h or 90d"
            )),
        }
    }
}

impl TryFrom<String> for Span {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

impl From<Span> for String {
    fn from(s: Span) -> String {
        s.to_string()
    }
}

impl From<Span> for Duration {
    fn from(s: Span) -> Duration {
        s.0
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = self.0.as_millis();
        let fits = |(_, unit): &&(&str, u64)| ms > 0 && ms % u128::from(*unit) == 0;
        let (name, unit) = UNITS.iter().rev().find(fits).unwrap_or(&UNITS[0]);
        write!(f, "{}{name}", ms / u128::from(*unit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_it_writes() {
        for text in ["0ms", "250ms", "1500ms", "5s", "90s", "30m", "2h", "90d"] {
            let span: Span = text.parse().unwrap();
            assert_eq!(span.to_string(), text);
        }
        assert_eq!("120s".parse::<Span>().unwrap().to_string(), "2m");
        for bad in [
            "",
            "5",
            "s",
            "-1s",
            "1.5s",
            "5 s",
            "9999999999999999999d",
            "5S",
        ] {
            assert!(bad.parse::<Span>().is_err(), "{bad}");
        }
    }
}
