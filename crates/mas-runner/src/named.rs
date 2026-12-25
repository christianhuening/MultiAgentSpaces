//! What the files `go.mod` and `go.sum` of a commit name, to tell what a patch has brought in.

use std::fs;
use std::io;
use std::path::Path;

use mas_go::{Missing, GO};

/// The files of one checkout.
#[derive(Debug, Default)]
pub(crate) struct Named {
    mods: Vec<String>,
    sums: Vec<String>,
}

impl Named {
    /// Those of the module in `dir`. There may be none yet.
    pub(crate) fn in_module(dir: &Path) -> io::Result<Self> {
        let mut named = Named::default();
        for name in ["go.mod", "go.sum"] {
            match fs::symlink_metadata(dir.join(name)) {
                Ok(found) if found.is_file() => named.add(&dir.join(name))?,
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(named)
    }

    /// Those of all modules in a checkout.
    pub(crate) fn in_checkout(root: &Path) -> io::Result<Self> {
        let mut named = Named::default();
        let mut dirs = vec![root.to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    dirs.push(entry.path());
                } else if kind.is_file() {
                    named.add(&entry.path())?;
                }
            }
        }
        Ok(named)
    }

    fn add(&mut self, file: &Path) -> io::Result<()> {
        let files = match file.file_name().and_then(|name| name.to_str()) {
            Some("go.mod") => &mut self.mods,
            Some("go.sum") => &mut self.sums,
            _ => return Ok(()),
        };
        files.push(String::from_utf8_lossy(&fs::read(file)?).into_owned());
        Ok(())
    }

    /// Whether they name a module, in any version. For Go itself, whether one of them asks for a
    /// version that is no older. What nobody can read counts as such.
    pub(crate) fn has(&self, wanted: &Missing) -> bool {
        if wanted.module == GO {
            let version = go_version(&wanted.version);
            let is_older = |has: &str| match (go_version(has), version) {
                (Some(has), Some(version)) => has < version,
                _ => false,
            };
            return self.asked_for().any(|has| !is_older(has));
        }
        self.lines().any(|line| has_word(line, &wanted.module))
    }

    /// Whether they name this version of a module.
    pub(crate) fn has_version(&self, wanted: &Missing) -> bool {
        let is_it = |line: &str| {
            // go.sum has a line for the module, and one for its go.mod.
            let version =
                [&wanted.version, &*format!("{}/go.mod", wanted.version)].map(String::from);
            has_word(line, &wanted.module) && version.iter().any(|v| has_word(line, v))
        };
        self.lines().any(is_it)
    }

    fn lines(&self) -> impl Iterator<Item = &str> {
        self.mods.iter().chain(&self.sums).flat_map(|t| t.lines())
    }

    /// The versions in the lines `go 1.24.0`.
    fn asked_for(&self) -> impl Iterator<Item = &str> {
        let lines = self.mods.iter().flat_map(|text| text.lines());
        lines.filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("go")).then(|| words.next()).flatten()
        })
    }
}

/// Whether a word is in a line, or a string of Go with nothing else in it.
fn has_word(line: &str, wanted: &str) -> bool {
    line.split_whitespace()
        .any(|word| word.trim_matches(['"', '`']) == wanted)
}

/// Puts versions of Go in order: 1.22 comes before 1.22rc1, and that before 1.22.0.
fn go_version(text: &str) -> Option<(u32, u32, u8, u32)> {
    let (major, rest) = text.split_once('.')?;
    let end = rest.find(|c: char| !c.is_ascii_digit());
    let (minor, rest) = rest.split_at(end.unwrap_or(rest.len()));
    let kinds = [("beta", 1), ("rc", 2), (".", 3)];
    let (kind, number) = match rest {
        "" => (0, 0),
        _ => kinds
            .iter()
            .find_map(|(name, kind)| Some((*kind, rest.strip_prefix(name)?.parse().ok()?)))?,
    };
    Some((major.parse().ok()?, minor.parse().ok()?, kind, number))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn missing(module: &str, version: &str) -> Missing {
        Missing {
            module: module.into(),
            version: version.into(),
            reason: None,
        }
    }

    #[test]
    fn a_module_is_told_from_others_with_a_similar_name() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        fs::create_dir(at("api")).unwrap();
        let mods =
            "module a.b/own\n\ngo 1.24.1\n\nrequire (\n\ta.b/one v1.0.0\n\t\"a.b/two\" v1.1.0 // \
                    indirect\n)\nreplace a.b/three => ../x\n";
        fs::write(at("go.mod"), mods).unwrap();
        let sums = "a.b/four/v4 v4.0.0 h1:x\na.b/five v1.5.0/go.mod h1:x\n";
        fs::write(at("go.sum"), sums).unwrap();
        fs::write(at("api/go.mod"), "module a.b/own/api\ngo 1.26\n").unwrap();
        fs::write(at("README"), "a.b/six v1.0.0").unwrap();
        let module = Named::in_module(dir.path()).unwrap();
        let all = Named::in_checkout(dir.path()).unwrap();
        for named in [&module, &all] {
            for known in ["own", "one", "two", "three", "four/v4", "five"] {
                let known = missing(&format!("a.b/{known}"), "v9.0.0");
                assert!(named.has(&known) && !named.has_version(&known), "{known}");
            }
            for other in ["on", "one/x", "four", "six"] {
                assert!(!named.has(&missing(&format!("a.b/{other}"), "v1.0.0")));
            }
            for (known, version) in [("one", "v1.0.0"), ("two", "v1.1.0"), ("five", "v1.5.0")] {
                assert!(named.has_version(&missing(&format!("a.b/{known}"), version)));
            }
        }
        for (version, in_module, in_all) in [
            ("1.24.1", true, true),
            ("1.24rc1", true, true),
            ("1.24.2", false, true),
            ("1.26", false, true),
            ("1.26.0", false, false),
            ("what", true, true),
        ] {
            let go = missing(GO, version);
            assert_eq!((module.has(&go), all.has(&go)), (in_module, in_all), "{go}");
        }
        assert!(!Named::in_module(&at("none"))
            .unwrap()
            .has(&missing(GO, "1.99.0")));
    }
}
