//! What depends on the language that the services are written in.

use std::path::{Path, PathBuf};

use mas_vocab::{Framework, RepoDir, TestFiles};
use serde::{Deserialize, Serialize};

use crate::DemoError;

/// Go's import path of the provider's module.
const GO_PROVIDER: &str = "example.com/inventory-operator";

/// The language of all services and kits. The names of realms, persons, keys, kits and of the
/// contract are the same in all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    /// A service is a package that others import.
    #[default]
    Python,
    /// The provider is a Kubernetes operator that owns a custom resource, the consumers are
    /// controllers that read it.
    Go,
}

impl Language {
    /// All of them.
    pub const ALL: [Language; 2] = [Language::Python, Language::Go];

    /// The fixtures in the source tree this crate was built from.
    pub fn fixtures_dir(self) -> PathBuf {
        let dir = match self {
            Language::Python => "../../demo/fixtures",
            Language::Go => "../../demo/fixtures-go",
        };
        Path::new(env!("CARGO_MANIFEST_DIR")).join(dir)
    }

    /// The repositories and scripted agents for the story of a ticket, in the same source tree. They
    /// have nothing to do with the services above.
    pub fn tickets_dir(self) -> PathBuf {
        let dir = match self {
            Language::Python => "../../demo/tickets",
            Language::Go => "../../demo/tickets-go",
        };
        Path::new(env!("CARGO_MANIFEST_DIR")).join(dir)
    }

    /// The test framework of all services and kits.
    pub fn framework(self) -> Framework {
        match self {
            Language::Python => Framework::PythonUnittest,
            Language::Go => Framework::GoTest,
        }
    }

    /// The contract's file in the provider's repository; its digest names the version.
    pub fn contract_file(self) -> &'static str {
        match self {
            Language::Python => "contract/inventory.json",
            Language::Go => "config/crd/items.yaml",
        }
    }

    /// Which files are the tests, in every service and kit.
    pub(crate) fn tests(self) -> Result<TestFiles, DemoError> {
        let framework = self.framework();
        let dir = RepoDir::new(framework.default_test_dir())?;
        TestFiles::new(framework, dir).map_err(|why| DemoError::Fixtures(why.into()))
    }

    /// What a patch may touch in the provider's repository, and in those of the consumers.
    pub(crate) fn source_paths(self) -> [&'static [&'static str]; 4] {
        match self {
            Language::Python => [
                &["inventory_api/**", "contract/**"],
                &["stock_report/**"],
                &["reorder_check/**"],
                &["label_printer/**"],
            ],
            // Tests are next to the code. Where there are any, the files are named one by one.
            // A consumer may also ask for another version of the provider.
            Language::Go => [
                &["api/**", "cmd/**", "config/**", "inventory/inventory.go"],
                &["stockreport/stockreport.go", "go.mod", "go.sum"],
                &["reordercheck/reordercheck.go", "go.mod", "go.sum"],
                &["labelprinter/labelprinter.go", "cmd/**", "go.mod", "go.sum"],
            ],
        }
    }

    /// The ids of the tests in a file of a kit, as a run reports them. `path` is relative to
    /// the test directory. Knows only the fixtures' plain style; a test holds the result
    /// against the real thing.
    pub(crate) fn tests_in(self, path: &str, source: &str) -> Vec<String> {
        match self {
            Language::Python => python_tests(path, source),
            Language::Go => go_tests(path, source),
        }
    }

    /// The tests that a kit has besides those in its files.
    pub(crate) fn implied_tests(self) -> &'static [&'static str] {
        match self {
            Language::Python => &[],
            Language::Go => &[mas_go::COMPILES, mas_go::TESTS_COMPILE],
        }
    }
}

/// The ids `python3 -m unittest discover -s <dir>` gives the tests of a module.
fn python_tests(path: &str, source: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let is_found = |name: &&str| name.starts_with("test") && !name.contains('/');
    let Some(module) = path.strip_suffix(".py").filter(is_found) else {
        return ids;
    };
    let mut class = None;
    for line in source.lines() {
        if let Some(rest) = line.strip_prefix("class ") {
            class = rest
                .split_once("(unittest.TestCase)")
                .map(|(name, _)| name.to_owned());
        } else if let (Some(class), Some(rest)) = (&class, line.strip_prefix("    def test")) {
            let method = rest.split('(').next().unwrap_or("");
            ids.push(format!("{module}.{class}.test{method}"));
        }
    }
    ids
}

/// Import path of the package and name of the function, for all tests in a file.
fn go_tests(path: &str, source: &str) -> Vec<String> {
    let Some((package, _)) = path.rsplit_once('/').filter(|_| path.ends_with("_test.go")) else {
        return Vec::new();
    };
    let names = source.lines().filter_map(|line| {
        let (name, parameters) = line.strip_prefix("func Test")?.split_once('(')?;
        parameters.starts_with("t *testing.T").then_some(name)
    });
    names
        .map(|name| format!("{GO_PROVIDER}/{package}.Test{name}"))
        .collect()
}
