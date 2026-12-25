//! What a consumer in Go requires of its provider's modules, read from their go.mod files.
//!
//! Only names for the brief are taken from here, so a file that is written in an unusual way
//! costs an agent a hint and nothing else. The go command is not asked, as an agent that runs
//! no programs can work without one.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// The modules in the checkout `provider` that the go.mod in the directory `module` requires,
/// sorted.
pub(crate) fn required_from(module: &Path, provider: &Path) -> Vec<String> {
    let text = read(&module.join("go.mod"));
    let required = named_by("require", &text);
    if required.is_empty() {
        return Vec::new();
    }
    let provided = modules(provider);
    required.intersection(&provided).cloned().collect()
}

/// The text of a file, or nothing. A link could lead to anything, also to something that does not
/// end.
fn read(path: &Path) -> String {
    let is_file = fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
    let text = is_file.then(|| fs::read_to_string(path));
    text.and_then(Result::ok).unwrap_or_default()
}

/// The modules in a checkout. Leaves out the directories that `./...` does, like the program
/// that runs the tests.
fn modules(root: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Does not follow links.
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            let hidden = name.starts_with(['.', '_']);
            if is_dir && !hidden && name != "vendor" && name != "testdata" {
                dirs.push(entry.path());
            } else if !is_dir && name == "go.mod" {
                let text = read(&entry.path());
                found.extend(named_by("module", &text));
            }
        }
    }
    found
}

/// The module paths that the directives `verb` of a go.mod name, alone or in a block.
fn named_by(verb: &str, text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut block = None;
    for line in text.lines() {
        let line = line.split_once("//").map_or(line, |(code, _)| code);
        let mut words = line.split_whitespace();
        let Some(first) = words.next() else {
            continue;
        };
        let (directive, path) = match (block, words.next()) {
            (Some(_), _) if first == ")" => {
                block = None;
                continue;
            }
            (Some(directive), _) => (directive, first),
            (None, Some("(")) => {
                block = Some(first);
                continue;
            }
            (None, Some(path)) => (first, path),
            (None, None) => continue,
        };
        let path = path.trim_matches(['"', '`']);
        if directive == verb && is_module_path(path) {
            found.insert(path.to_owned());
        }
    }
    found
}

/// The characters that Go allows. None of them means anything to a shell.
fn is_module_path(path: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "-._~/".contains(c);
    path.starts_with(|c: char| c.is_ascii_alphanumeric()) && path.chars().all(allowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_go_command_writes_and_people_do() {
        let text = "// A comment: require example.com/no v1.0.0\n\
             module \"example.com/me\" // require example.com/no\n\n\
             go 1.24\ntoolchain go1.24.1\n\n\
             require example.com/alone v1.0.0\n\
             require (\n\
             \texample.com/a/v2 v2.0.1\n\
             \n\
             \t`example.com/b` v0.0.0-20260101000000-abcdefabcdef // indirect\n\
             \texample.com/x;date v1.0.0\n\
             )\n\
             replace example.com/no => ../no\n\
             exclude (\n\texample.com/no v1.0.0\n)\n\
             require example.com/last v1.0.0\n";
        let names = |verb| Vec::from_iter(named_by(verb, text));
        assert_eq!(names("module"), ["example.com/me"]);
        assert_eq!(
            names("require"),
            [
                "example.com/a/v2",
                "example.com/alone",
                "example.com/b",
                "example.com/last"
            ]
        );
        assert!(named_by("require", "require\nrequire (\n(\n)\n)\n").is_empty());
    }

    #[test]
    fn finds_the_modules_two_repositories_share() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("provider/go.mod", "module example.com/p\n");
        write("provider/api/go.mod", "module example.com/p/api\n");
        write("provider/other/go.mod", "module example.com/p/other\n");
        write("provider/testdata/go.mod", "module example.com/x\n");
        write("provider/.x/go.mod", "module example.com/y\n");
        let all = "p p/api x y z".split(' ');
        let all: String = all
            .map(|p| format!("require example.com/{p} v1.0.0\n"))
            .collect();
        write("consumer/op/go.mod", &all);
        let shared =
            |module: &str| required_from(&dir.path().join(module), &dir.path().join("provider"));
        assert_eq!(
            shared("consumer/op"),
            ["example.com/p", "example.com/p/api"]
        );
        // No go.mod, or no such directory.
        assert!(shared("consumer").is_empty() && shared("gone").is_empty());
        // A link could lead to something that has no end.
        #[cfg(unix)]
        {
            let link = dir.path().join("provider/api/go.mod");
            fs::rename(&link, dir.path().join("moved")).unwrap();
            std::os::unix::fs::symlink(dir.path().join("moved"), link).unwrap();
            assert_eq!(shared("consumer/op"), ["example.com/p"]);
        }
    }
}
