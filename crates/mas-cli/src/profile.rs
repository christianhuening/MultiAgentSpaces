//! What one participant needs to take part: a single TOML file.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use mas_trust::PublicKey;
use serde::{Deserialize, Serialize};

use crate::files::{check_private, create_private};
use crate::span::Span;
use crate::{Error, Result};

/// The bearer token of a principal. Its `Debug` output does not show it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Token(String);

impl Token {
    /// Wraps a token.
    pub fn new(token: impl Into<String>) -> Self {
        Token(token.into())
    }

    /// The token itself, for an `Authorization` header or a search for leaks.
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(…)")
    }
}

/// A participant: who it is, where the hub is and what it trusts.
///
/// ```toml
/// url = "https://hub.example.org"
/// token = "…"
/// principal = "agent-bob"
/// person = "bob"                  # for workers
/// space_id = "acme-dev"
/// key = "agent-bob.json"          # if it signs; relative to this file
/// root = "9f86d081…"              # the pinned root public key, 64 hex digits
/// realms = ["billing"]
///
/// [worker]                        # optional, like [runner], [merge] and [flow]
/// lease = "2m"
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// Base URL of the hub.
    pub url: String,
    /// Bearer token that identifies the principal to the hub.
    pub token: Token,
    /// The principal the token belongs to. Checked against what the hub says.
    pub principal: String,
    /// The person behind the principal, as in the trust policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    /// Identifier of the hub's space. What is signed for another one does not count, and
    /// what is signed with this profile names this one. Checked against what the hub says.
    pub space_id: String,
    /// Name of the tuple space.
    #[serde(default = "default_space")]
    pub space: String,
    /// Key file this participant signs with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<PathBuf>,
    /// The root public key. Everything signed is verified against it, so it has to come from
    /// somebody trustworthy and not from the hub.
    pub root: PublicKey,
    /// Realms this participant answers for.
    #[serde(default)]
    pub realms: Vec<String>,
    /// Settings for `mas run worker`.
    #[serde(default, skip_serializing_if = "is_default")]
    pub worker: WorkerTuning,
    /// Settings for `mas run runner`. Those about how tests run also hold where `mas kit
    /// publish` and `mas doctor` run some.
    #[serde(default, skip_serializing_if = "is_default")]
    pub runner: RunnerTuning,
    /// Settings for `mas run merge`.
    #[serde(default, skip_serializing_if = "is_default")]
    pub merge: MergeTuning,
    /// Settings for `mas run flow`.
    #[serde(default, skip_serializing_if = "is_default")]
    pub flow: FlowTuning,
    /// What `mas run bridge` needs, from the manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge: Option<BridgeSettings>,
}

/// The environment variable with the token of the bridge unless the manifest names another.
pub const TOKEN_ENV: &str = "MAS_GITHUB_TOKEN";

/// Which issues on GitHub become tickets; see `mas_github::BridgeConfig`. The token is not in
/// here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeSettings {
    /// Label by which a maintainer has an issue worked on.
    pub label: String,
    /// Label for an issue that wants an answer and no code.
    pub answer_label: String,
    /// Where the REST API is.
    pub api: String,
    /// Name of the account that the token belongs to, where GitHub does not tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Name of the environment variable that has the token.
    pub token_env: String,
    /// How often GitHub is asked if nothing changes in the space.
    pub poll: Span,
    /// The repositories by realm, such as `shop = "acme/shop"`.
    pub repositories: BTreeMap<String, String>,
}

/// Refuses what is no name of an environment variable. It is not repeated, for it may be the token
/// itself, in the wrong place.
pub(crate) fn check_token_env(name: &str) -> Result<(), String> {
    let known = ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"];
    if known.iter().any(|begin| name.starts_with(begin)) {
        return Err(
            "token_env is the token itself, as it seems. It takes the name of the environment \
             variable that has it. Withdraw this token on GitHub if anybody else can read the file"
                .into(),
        );
    }
    let first = |c: char| c.is_ascii_alphabetic() || c == '_';
    let plain = |c: char| first(c) || c.is_ascii_digit();
    if !name.starts_with(first) || !name.chars().all(plain) || name.len() > 100 {
        return Err(format!(
            "token_env takes the name of an environment variable, such as {TOKEN_ENV}"
        ));
    }
    Ok(())
}

fn default_space() -> String {
    mas_vocab::DEFAULT_SPACE.into()
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Declares a table of optional settings. What is absent has the default of the library.
macro_rules! tuning {
    ($(#[$doc:meta])* $name:ident { $($(#[$fdoc:meta])* $field:ident: $ty:ty,)* }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct $name {
            $($(#[$fdoc])*
            #[serde(skip_serializing_if = "Option::is_none")]
            pub $field: Option<$ty>,)*
        }
    };
}

tuning! {
    /// Settings of a worker; see `mas_worker::WorkerConfig`.
    WorkerTuning {
        /// How long a task stays claimed without renewal.
        lease: Span,
        /// How often the lease is renewed; a third of `lease` if absent.
        renew_every: Span,
        /// Longest time between two looks for work.
        poll: Span,
        /// Longest time for one task.
        max_wall_clock: Span,
        /// Longest time for one run of a repository's tests in Go by the agent. It should be no
        /// shorter than that of the runner, or tests fail for the agent that pass there.
        run_timeout: Span,
        /// Most model turns per task.
        max_turns: u32,
        /// Most US dollars per task.
        max_budget_usd: f64,
        /// Longest time for storing and offering a patch.
        finish_timeout: Span,
        /// Pause after a limit without a known end.
        limit_pause: Span,
        /// In which directory to make the one that everything is done in; the usual one for temporary
        /// files if absent. Its path should be short, such as /srv/mas: tests in Go that listen on a
        /// socket in a directory of theirs cannot do so if the whole path has 100 characters.
        work_dir: PathBuf,
        /// The go command, for realms with tests in Go. A bare name is looked up in `PATH`.
        go: PathBuf,
        /// Variables for the tests that the agent runs, and for the agent, such as
        /// `KUBEBUILDER_ASSETS`: the tests get nothing else of the worker's environment. Nothing
        /// secret belongs here.
        test_env: BTreeMap<String, String>,
    }
}

tuning! {
    /// Settings of a runner; see `mas_runner::RunnerConfig`.
    RunnerTuning {
        /// How long a request stays claimed without renewal.
        lease: Span,
        /// Longest wait for a request in one go.
        poll: Span,
        /// Longest time for one run of a test kit.
        run_timeout: Span,
        /// Longest time for fetching repositories and kits, and for downloading the modules
        /// that tests in Go need.
        prepare_timeout: Span,
        /// How long a request is given back if a patch needs a version of a Go module that does
        /// not exist, as far as the module proxy or its repository says. After that it counts
        /// against the patch: one that was published a moment ago would have turned up.
        version_patience: Span,
        /// Python interpreter. If it is started by a wrapper, for example to confine the
        /// tests, the path of the wrapper.
        python: PathBuf,
        /// `PATH` given to the tests.
        test_path: String,
        /// In which directory to make the one that everything is done in; the usual one for temporary
        /// files if absent. Its path should be short, such as /srv/mas: tests in Go that listen on a
        /// socket in a directory of theirs cannot do so if the whole path has 100 characters.
        work_dir: PathBuf,
        /// The go command, for realms with tests in Go. A bare name is looked up in `PATH`.
        go: PathBuf,
        /// Variables for downloading Go modules, such as `GOPRIVATE` and `GOPROXY`. Tests do
        /// not get them. No place for a password or a token, not even within the address of a
        /// proxy: those belong into `~/.netrc`, which Go reads itself, as does git, or to the ssh
        /// agent. Go asks git for https addresses only, so for a host that is reached by ssh
        /// `~/.gitconfig` has to have `[url "ssh://git@HOST/"] insteadOf = https://HOST/`.
        go_env: BTreeMap<String, String>,
        /// Variables for the tests, such as `KUBEBUILDER_ASSETS`. The code of every patch can
        /// read them, so nothing secret belongs here either.
        test_env: BTreeMap<String, String>,
    }
}

tuning! {
    /// Settings of a merge actor; see `mas_merge::MergeConfig`.
    MergeTuning {
        /// How long a patch stays claimed without renewal.
        lease: Span,
        /// Longest wait between two looks at the space.
        poll: Span,
        /// How long to wait for the evidence on a patch before giving it back.
        evidence_timeout: Span,
        /// How long a patch that was given back is left alone.
        retry_after: Span,
        /// Time between two passes of the reconciler.
        reconcile_every: Span,
        /// Rounds of a task before a person has to look at it.
        max_rounds: u32,
        /// For how long the runners have to have given back a request before people are told by a
        /// problem, and how often at least.
        stuck_after: Span,
        /// See `stuck_after`.
        stuck_tries: u32,
    }
}

tuning! {
    /// Settings of the flow rules; see `mas_flow::FlowConfig`.
    FlowTuning {
        /// How long an unclaimed task waits for its owner before delegates may take it.
        stall_after: Span,
        /// Longest wait before the rules are applied anyway.
        resync: Span,
        /// Pause after the hub could not be reached.
        retry_pause: Span,
        /// Most jobs of a ticket.
        max_jobs: usize,
        /// How many jobs can lead to another one by one after the first.
        max_depth: u32,
        /// Most follow-ups of a ticket in other repositories.
        max_follow_ups: usize,
        /// Rounds of a job before a person has to look at it. To be the same as that of the merge
        /// actors.
        max_rounds: u32,
    }
}

/// A parser's message without the values it quotes: one may be a token in the wrong place.
pub(crate) fn without_values(message: &str) -> String {
    let mut parts = message.split('"');
    let mut shown = parts.next().unwrap_or_default().to_owned();
    while let Some(_quoted) = parts.next() {
        shown.push_str("(a value)");
        shown.push_str(parts.next().unwrap_or_default());
    }
    shown
}

/// The line of `~/.gitconfig` that has git reach a host by ssh for whoever knows its https
/// address, as Go does.
pub(crate) const INSTEAD_OF: &str = "[url \"ssh://git@HOST/\"] insteadOf = https://HOST/";

/// Variables that would have no effect where Go's tests are run, and what does.
const WITHOUT_EFFECT: [(&str, &str); 2] = [
    (
        "GOFLAGS",
        "build tags are set for a realm, so that everybody uses the same: go = { build_tags = \
         [\"NAME\"] } under [[realms]] in the manifest",
    ),
    (
        "GOTOOLCHAIN",
        "no other version of Go is downloaded, so install one that is new enough for all \
         repositories",
    ),
];

impl Profile {
    /// What is set where it would change nothing.
    fn without_effect(&self) -> Option<String> {
        let tables = [
            ("[runner] go_env", &self.runner.go_env),
            ("[runner] test_env", &self.runner.test_env),
            ("[worker] test_env", &self.worker.test_env),
        ];
        tables.into_iter().find_map(|(table, set)| {
            let set = set.as_ref()?;
            let (name, instead) = WITHOUT_EFFECT.iter().find(|(n, _)| set.contains_key(*n))?;
            Some(format!("{table} must not have {name}: {instead}"))
        })
    }

    /// Reads a profile. Refuses a file that others may read, since it holds a token. A
    /// relative key path is relative to the profile's directory. Error messages do not
    /// repeat values from the file.
    pub fn load(path: &Path) -> Result<Self> {
        check_private(path)?;
        let text = std::fs::read_to_string(path).map_err(Error::io(path))?;
        let mut profile: Profile = toml::from_str(&text).map_err(|e| {
            let line = e.span().map(|s| {
                let before = text.bytes().take(s.start);
                before.filter(|b| *b == b'\n').count() + 1
            });
            let line = line.map_or(String::new(), |n| format!(" line {n}:"));
            Error::new(format!(
                "{}:{line} {}",
                path.display(),
                without_values(e.message())
            ))
        })?;
        if let Some(why) = profile.without_effect() {
            return Err(Error::new(format!("{}: {why}", path.display())));
        }
        if let Some(dir) = path.parent() {
            profile.key = profile.key.map(|key| dir.join(key));
        }
        Ok(profile)
    }

    /// Writes a new file with mode 0600.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string(self).map_err(|e| {
            Error::new(format!(
                "cannot write a profile: {}",
                without_values(&e.to_string())
            ))
        })?;
        create_private(path, text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mas_trust::KeyPair;
    use std::time::Duration;

    fn profile() -> Profile {
        Profile {
            url: "http://127.0.0.1:1".into(),
            token: Token::new("tok-secret"),
            principal: "agent-bob".into(),
            person: Some("bob".into()),
            space_id: "s".into(),
            space: default_space(),
            key: Some("k.json".into()),
            root: KeyPair::from_seed([1; 32]).public(),
            realms: vec!["b".into()],
            worker: WorkerTuning {
                lease: Some(Span(Duration::from_secs(5))),
                test_env: Some(BTreeMap::from([("ASSETS".into(), "/opt".into())])),
                ..Default::default()
            },
            runner: RunnerTuning {
                go: Some("/opt/go/bin/go".into()),
                go_env: Some(BTreeMap::from([("GOPRIVATE".into(), "git.example".into())])),
                test_env: Some(BTreeMap::new()),
                ..Default::default()
            },
            merge: MergeTuning::default(),
            flow: FlowTuning::default(),
            bridge: None,
        }
    }

    #[test]
    fn round_trip_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.toml");
        let written = profile();
        written.save(&path).unwrap();
        assert!(written.save(&path).is_err(), "never overwrites");
        let read = Profile::load(&path).unwrap();
        assert_eq!(read.key, Some(dir.path().join("k.json")));
        assert_eq!(
            Profile {
                key: written.key.clone(),
                ..read
            },
            written
        );
        assert!(!format!("{written:?}").contains("tok-secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let open = std::fs::Permissions::from_mode(0o640);
            std::fs::set_permissions(&path, open).unwrap();
            let error = Profile::load(&path).unwrap_err().to_string();
            assert!(error.contains("chmod 600"), "{error}");
        }
    }

    /// Nobody would notice that tests behind a build tag are not run after all.
    #[test]
    fn settings_without_effect_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let set = |name: &str| Some(BTreeMap::from([(name.to_owned(), "tok-secret".to_owned())]));
        let mut profiles = vec![profile(); 4];
        profiles[0].runner.go_env = set("GOFLAGS");
        profiles[1].runner.test_env = set("GOFLAGS");
        profiles[2].worker.test_env = set("GOFLAGS");
        profiles[3].runner.go_env = set("GOTOOLCHAIN");
        for (i, (profile, says)) in profiles
            .iter()
            .zip([
                "[runner] go_env must not have GOFLAGS: build tags",
                "[runner] test_env must not have GOFLAGS: build tags",
                "[worker] test_env must not have GOFLAGS: build tags",
                "[runner] go_env must not have GOTOOLCHAIN: no other version",
            ])
            .enumerate()
        {
            let path = dir.path().join(format!("{i}.toml"));
            profile.save(&path).unwrap();
            let error = Profile::load(&path).unwrap_err().to_string();
            assert!(error.contains(says), "{error}");
            assert!(!error.contains("tok-secret"), "{error}");
        }
    }

    #[test]
    fn errors_do_not_repeat_the_token() {
        let dir = tempfile::tempdir().unwrap();
        for (i, text) in [
            "url = \"u\"\nrealms = \"tok-secret\"\n",
            "url = \"u\"\n\"tok-secret\n",
            "token = \"tok-secret\"\ntoken = \"tok-secret\"\n",
            "url = tok-secret\n",
        ]
        .iter()
        .enumerate()
        {
            let path = dir.path().join(format!("{i}.toml"));
            create_private(&path, text.as_bytes()).unwrap();
            let error = Profile::load(&path).unwrap_err().to_string();
            assert!(!error.contains("tok-secret"), "{error}");
            assert!(error.contains("line"), "{error}");
        }
    }
}
