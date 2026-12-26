//! What the services' code says and does, in the language they are written in.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use mas_demo::{Language, PROVIDER};
use mas_go::{Go, Mode, OLD_PATH_OFF_TAG};
use mas_trust::OnOff;
use serde::Deserialize;

use crate::checkout::Checkout;
use crate::process::{self, Process};
use crate::{Error, Result};

/// The old field and the new one, as the contract calls them.
pub(super) const OLD: &str = "qty";
pub(super) const NEW: &str = "quantity";

/// How long the provider's code may take to say what it serves.
const CODE: Duration = Duration::from_secs(30);
/// How long it may take to build. The first time on a machine, much of Go's standard library is
/// built as well.
const BUILD: Duration = Duration::from_secs(600);

/// Prints the fields of all items that the provider's code in a directory serves.
const FIELDS: &str = "\
import json, sys
sys.path.insert(0, sys.argv[1])
import inventory_api
fields = {}
for item in inventory_api.list_items():
    fields.update(dict.fromkeys(item))
print(json.dumps(list(fields)))
";

/// Go builds what is there, for this machine, whatever is set up for other work.
const GO_SETTINGS: [(&str, &str); 7] = [
    ("GOENV", "off"),
    ("GOOS", ""),
    ("GOARCH", ""),
    ("GOWORK", "off"),
    ("GOFLAGS", "-buildvcs=false"),
    ("GOTOOLCHAIN", "local"),
    ("GOPROXY", "off"),
];

/// Runs the services' code.
#[derive(Debug, Clone)]
pub(super) enum Toolchain {
    Python,
    Go(Go),
}

/// The fields that the provider's code serves, by the setting of `MAS_OLD_PATH`.
pub(super) struct Served {
    language: Language,
    pub(super) on: Vec<String>,
    pub(super) off: Vec<String>,
}

impl fmt::Display for Served {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.language {
            Language::Python => "an item has",
            Language::Go => "the spec of an item has",
        };
        write!(f, "{what} {}", self.on.join(", "))?;
        if self.on != self.off {
            let off = self.off.join(", ");
            match self.language {
                Language::Python => write!(f, "; with MAS_OLD_PATH=off {off}")?,
                Language::Go => write!(f, "; with the build tag {OLD_PATH_OFF_TAG} {off}")?,
            }
        }
        Ok(())
    }
}

/// Starts a program that the demo cannot do without.
async fn try_program(program: &str, argument: &str) -> Result<()> {
    let command = process::command(Path::new(program), [argument]);
    let started = process::run(program, command, Duration::from_secs(30)).await;
    started.map_err(|e| Error::new(format!("the demo needs {program}, but {e}")))?;
    Ok(())
}

impl Toolchain {
    /// Fails unless the programs are there that the demo runs whatever its agents are.
    /// `scratch` is a directory for what they leave behind.
    pub(super) async fn find(language: Language, scratch: &Path) -> Result<Self> {
        try_program("git", "--version").await?;
        match language {
            Language::Python => {
                try_program("python3", "--version").await?;
                Ok(Toolchain::Python)
            }
            Language::Go => {
                let go = Go::find(Path::new("go"), scratch).await;
                let go = go.map_err(|e| Error::new(format!("the demo needs go, but {e}")))?;
                Ok(Toolchain::Go(go))
            }
        }
    }

    pub(super) fn language(&self) -> Language {
        match self {
            Toolchain::Python => Language::Python,
            Toolchain::Go(_) => Language::Go,
        }
    }

    /// Runs the provider's code. `scratch` is a directory for what that leaves behind.
    pub(super) async fn served(&self, provider: &Checkout, scratch: &Path) -> Result<Served> {
        let run = |old_path| self.fields(provider.root(), old_path, scratch);
        Ok(Served {
            language: self.language(),
            on: run(OnOff::On).await?,
            off: run(OnOff::Off).await?,
        })
    }

    async fn fields(&self, code: &Path, old_path: OnOff, scratch: &Path) -> Result<Vec<String>> {
        let (old_path, tags): (_, &[&str]) = match old_path {
            OnOff::On => ("on", &[]),
            OnOff::Off => ("off", &["-tags", OLD_PATH_OFF_TAG]),
        };
        let failed = |stderr: &str| {
            let why = stderr.lines().last().unwrap_or("no output");
            Error::new(format!(
                "the code on main of {PROVIDER} does not run: {why}"
            ))
        };
        match self {
            Toolchain::Python => {
                let mut python = process::command(Path::new("python3"), ["-I", "-B", "-c", FIELDS]);
                python.arg(code).env("MAS_OLD_PATH", old_path);
                let done = process::run("python3", python, CODE).await?;
                serde_json::from_str(&done.stdout).map_err(|_| failed(&done.stderr))
            }
            Toolchain::Go(go) => {
                let items = scratch.join("items");
                let mut build = process::command(go.program(), ["build", "-o"]);
                build.arg(&items).args(tags).arg("./cmd/items");
                let caches = go.environment(Mode::Fetch, OsStr::new(""), scratch);
                build.current_dir(code).envs(GO_SETTINGS);
                build.envs(caches.map_err(Error::io(scratch))?);
                // Not just run, so that its compilers are gone with it if the demo is
                // interrupted.
                let log = scratch.join("go-build.log");
                let mut build = Process::start("go build", build, &log)?;
                match build.wait(BUILD).await? {
                    Some(status) if status.success() => {}
                    Some(_) => return Err(failed(&process::tail(&log, 1))),
                    None => return Err(failed("building it takes too long")),
                }
                let mut command = process::command(&items, [""; 0]);
                command.env("MAS_OLD_PATH", old_path);
                let done = process::run("the provider's command items", command, CODE).await?;
                spec_fields(&done.stdout).ok_or_else(|| failed(&done.stderr))
            }
        }
    }
}

/// The fields in the specs of the items that the provider's command prints, as JSON.
fn spec_fields(items: &str) -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct List {
        items: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        spec: BTreeMap<String, serde_json::Value>,
    }
    let list: List = serde_json::from_str(items).ok()?;
    let fields: BTreeSet<_> = list
        .items
        .into_iter()
        .flat_map(|i| i.spec.into_keys())
        .collect();
    Some(fields.into_iter().collect())
}

/// How the code of a consumer gets at the field for the stock. Its tests do not count.
pub(super) fn used(language: Language, consumer: &Checkout) -> Result<String> {
    let mut code = String::new();
    for path in consumer.files()? {
        let is_code = match language {
            Language::Python => path.ends_with(".py") && !path.starts_with("tests/"),
            Language::Go => path.ends_with(".go") && !path.ends_with("_test.go"),
        };
        if is_code {
            let path = consumer.root().join(path);
            let text = std::fs::read(&path).map_err(Error::io(&path))?;
            code += &String::from_utf8_lossy(&text);
        }
    }
    let ways: &[(&str, &str, &str)] = match language {
        Language::Python => &[("reads", OLD, OLD), ("reads", NEW, NEW)],
        Language::Go => &[
            ("uses", "Qty", "ItemSpec.Qty"),
            ("uses", "Quantity", "ItemSpec.Quantity"),
            ("reads", "\"qty\"", "\"qty\" in the JSON"),
            ("reads", "\"quantity\"", "\"quantity\" in the JSON"),
        ],
    };
    let mut found = String::new();
    let mut last = "";
    for (verb, word, name) in ways {
        if has_word(&code, word) {
            found += if found.is_empty() { "" } else { " and " };
            if last != *verb {
                found += &format!("{verb} ");
            }
            found += name;
            last = verb;
        }
    }
    Ok(found)
}

/// What the log of a test run has to say about why tests failed, each once: in Go the lines that
/// name a place in a file, by the compiler or by tests, and in Python those with an exception.
pub(super) fn objections(language: Language, log: &str) -> Vec<String> {
    let is_one = match language {
        Language::Python => is_exception,
        Language::Go => names_a_place,
    };
    let mut found: Vec<String> = Vec::new();
    for line in log.lines().map(str::trim) {
        if is_one(line) && !found.iter().any(|f| f == line) {
            found.push(line.to_owned());
        }
    }
    found
}

/// `TypeError: …`, also with the name of a module before it.
fn is_exception(line: &str) -> bool {
    line.split_once(": ").is_some_and(|(name, _)| {
        let is_name = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
        name.chars().all(is_name) && (name.ends_with("Error") || name.ends_with("Exception"))
    })
}

/// `inventory/inventory.go:12:5: …`
fn names_a_place(line: &str) -> bool {
    let Some((place, _)) = line.split_once(": ") else {
        return false;
    };
    let mut parts = place.split(':');
    let file = parts.next().unwrap_or_default();
    let numbers: Vec<_> = parts.map(str::parse::<u32>).collect();
    file.ends_with(".go") && !numbers.is_empty() && numbers.iter().all(Result::is_ok)
}

/// Whether `word` is somewhere in a program's text, and not just as a part of a longer name.
fn has_word(text: &str, word: &str) -> bool {
    let in_name = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(in_name) && !after.is_some_and(in_name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objections_are_told_from_the_rest() {
        let log = "\
== run 1 of 1: 2 passed, 2 failed, 0 skipped
# example.com/b
b/b.go:15:22: item.Spec.Qty undefined
=== RUN   TestC
    c_test.go:69: no number in spec.qty
--- FAIL: TestC (0.00s)
b/b.go:15:22: item.Spec.Qty undefined
at: b.go, twice: no
";
        let expected = [
            "b/b.go:15:22: item.Spec.Qty undefined",
            "c_test.go:69: no number in spec.qty",
        ];
        assert_eq!(objections(Language::Go, log), expected);

        let log = "\
ERROR: test_a (test_b.C.test_a)
Traceback (most recent call last):
  File \"b.py\", line 3, in test_a
    raise ValueError(\"x\")
json.decoder.JSONDecodeError: no value
TypeError: quote() got an unexpected keyword argument 'voucher'
    TypeError: quote() got an unexpected keyword argument 'voucher'
no Error: here
";
        let expected = [
            "json.decoder.JSONDecodeError: no value",
            "TypeError: quote() got an unexpected keyword argument 'voucher'",
        ];
        assert_eq!(objections(Language::Python, log), expected);
    }

    #[test]
    fn names_are_not_found_in_longer_ones() {
        for (text, found) in [
            ("item.Spec.Qty", true),
            ("Qty", true),
            ("item.QtyOnHand + MyQty + Qty_2", false),
            ("OldQty, Qty", true),
        ] {
            assert_eq!(has_word(text, "Qty"), found, "{text}");
        }
        assert!(has_word("m[\"qty\"]", "\"qty\""));
        assert!(!has_word("qty := item.Spec.Quantity", "\"qty\""));
    }

    #[test]
    fn fields_are_read_from_a_list_of_items() {
        let list = r#"{"kind": "ItemList", "items": [
            {"metadata": {"name": "nut"}, "spec": {"qty": 3, "displayName": "Nut"}},
            {"spec": {"quantity": 1}}]}"#;
        assert_eq!(
            spec_fields(list).unwrap(),
            ["displayName", "qty", "quantity"]
        );
        assert_eq!(spec_fields("{}"), None);
    }
}
