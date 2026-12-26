use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use mas_github::{BridgeConfig, Repository};
use mas_trust::{
    Audience, HumanApproval, Independence, NonVacuity, OnOff, OracleClass, Phase, Policy,
    Predicate, PublicKey, RequireLine, SignerRule, SubjectSelector, TaskRole, TestResult,
};
use mas_vocab::kinds::GoSettings;
use mas_vocab::{BranchName, Framework, IdentError, RelPath, RepoDir, RepoUrl, TestFiles};
use serde::Deserialize;

use super::Identity;
use crate::profile::{check_token_env, without_values, BridgeSettings, TOKEN_ENV};
use crate::span::Span;
use crate::{Error, Result};

/// Longest name of a person, realm or contract. They are parts of file names and keys.
const MAX_NAME: usize = 64;

/// Most green runs a policy may ask for: the limit of the runner.
const MAX_RUNS: u32 = 100;

/// What a group says about itself, in a file usually called `space.toml`: who takes part,
/// which repositories there are, who owns them and what they provide and consume. It holds
/// no secrets and can be kept in a repository.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Identifier of the hub's space, which everything that is signed for it names, from
    /// policies to merge records. Cannot change.
    pub space_id: String,
    /// Name of the development system, in its trust policy. Cannot change.
    pub trust_domain: String,
    /// Where the hub is.
    pub hub: Hub,
    /// The runner's key, if it is made elsewhere.
    #[serde(default)]
    pub runner_key: Option<KeySource>,
    /// GitHub, if its issues are to become tickets.
    #[serde(default)]
    pub github: Option<GithubEntry>,
    /// Who takes part.
    pub people: Vec<Person>,
    /// The repositories.
    pub realms: Vec<RealmEntry>,
    /// The contracts that the realms provide, by name.
    #[serde(default)]
    pub contracts: BTreeMap<String, ContractSource>,
}

/// Where the hub is.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hub {
    /// How participants reach it.
    pub url: String,
    /// The address it listens on.
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
}

fn default_listen() -> SocketAddr {
    (Ipv4Addr::LOCALHOST, 7_300).into()
}

/// Which issues on GitHub become tickets, for `mas run bridge`. The token of the bridge is not in
/// here.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GithubEntry {
    /// Label by which a maintainer has an issue worked on.
    pub label: String,
    /// Label for an issue that wants an answer and no code.
    pub answer_label: String,
    /// Where the REST API is: `https://github.example.com/api/v3` for an enterprise server.
    pub api: String,
    /// Name of the account that the token belongs to. Only GitHub Apps need it: `my-app[bot]`.
    pub account: Option<String>,
    /// Name of the environment variable that has the token where `mas run bridge` runs.
    pub token_env: String,
    /// How often GitHub is asked if nothing changes in the space.
    pub poll: Span,
}

impl Default for GithubEntry {
    fn default() -> Self {
        let usual = BridgeConfig::default();
        GithubEntry {
            label: usual.label,
            answer_label: usual.answer_label,
            api: usual.api,
            account: None,
            token_env: TOKEN_ENV.into(),
            poll: Span(usual.poll),
        }
    }
}

impl GithubEntry {
    /// The host of the repositories that belong to the API. `None` if its address has none.
    fn host(&self) -> Option<&str> {
        let (_, rest) = self.api.split_once("://")?;
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = without_port(authority);
        // An enterprise server has its API at a path. Elsewhere it has a name of its own.
        let host = match path.trim_end_matches('/').is_empty() {
            true => host.strip_prefix("api.").unwrap_or(host),
            false => host,
        };
        (!host.is_empty()).then_some(host)
    }

    /// What is wrong. Quotes nothing that could be a secret in the wrong place.
    fn problems(&self) -> Vec<String> {
        let mut bad = Vec::new();
        for (what, label) in [("label", &self.label), ("answer_label", &self.answer_label)] {
            let odd = |c: char| c.is_control() || c == ',' || c == '`';
            if label.trim().is_empty() || label.contains(odd) {
                bad.push(format!(
                    "{what} is {label:?}, but a label is not empty and has no comma, backtick or \
                     control character"
                ));
            }
        }
        // GitHub does not tell labels apart by their capitals.
        if self.label.to_lowercase() == self.answer_label.to_lowercase() {
            bad.push(format!(
                "label and answer_label are both {:?}, so nobody could tell whether code or an \
                 answer is wanted",
                self.label
            ));
        }
        if let Err(why) = check_api(&self.api) {
            bad.push(format!("api {why}"));
        }
        let odd = |c: char| c.is_control() || c.is_whitespace();
        if self
            .account
            .as_ref()
            .is_some_and(|a| a.is_empty() || a.contains(odd))
        {
            bad.push(
                "account must be the name of the account that the token belongs to, such as \
                 my-app[bot]"
                    .into(),
            );
        }
        if let Err(why) = check_token_env(&self.token_env) {
            bad.push(why);
        }
        if self.poll.0.is_zero() {
            bad.push("poll must be longer than nothing, such as 30s".into());
        }
        bad
    }
}

/// A key that its holder made with `mas key new` and that never leaves the holder's
/// machine.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeySource {
    /// The public half.
    pub public: PublicKey,
    /// Where the holder keeps the key file: an absolute path, or one relative to the
    /// profile. Beside the profile if absent.
    #[serde(default)]
    pub file: Option<PathBuf>,
}

/// Somebody who takes part.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Person {
    /// Their name, which ends up in keys and evidence.
    pub name: String,
    /// Their key as an owner, if they made it themselves.
    #[serde(default)]
    pub owner_key: Option<KeySource>,
    /// The key of their agent, if they made it themselves. Must be another one.
    #[serde(default)]
    pub agent_key: Option<KeySource>,
}

/// A repository with its owner.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RealmEntry {
    /// Its name in the space.
    pub name: String,
    /// The person who decides about it.
    pub owner: String,
    /// Where it is fetched from and pushed to; see [`RepoUrl`].
    pub repo: String,
    /// The repository on GitHub whose issues become tickets of this realm: `acme/shop`. Taken
    /// from `repo` if absent and that is on GitHub; empty for a realm that takes none. See
    /// [`Manifest::repositories`].
    #[serde(default)]
    pub github: Option<String>,
    /// The branch that patches are merged into.
    #[serde(default = "default_branch")]
    pub branch: BranchName,
    /// Where its tests are, which no patch may touch: for `python-unittest` the directory
    /// that has nothing but tests, `tests` if absent, for `go-test` that of `go.mod`, the root
    /// if absent. See [`Self::tests`].
    #[serde(default)]
    pub test_dir: Option<String>,
    /// The name of a [`Framework`].
    #[serde(default = "default_framework")]
    pub framework: String,
    /// For `go-test`: how its packages are built and tested. See [`Self::go_settings`].
    #[serde(default)]
    pub go: GoEntry,
    /// Contracts it provides.
    #[serde(default)]
    pub provides: Vec<String>,
    /// Contracts it depends on.
    #[serde(default)]
    pub consumes: Vec<String>,
    /// Globs of the files that somebody else may work on. Used by `mas delegate`.
    #[serde(default)]
    pub source_paths: Vec<String>,
    /// The key of its merge actor, if it is made elsewhere.
    #[serde(default)]
    pub merge_key: Option<KeySource>,
    /// Departures from the usual policy.
    #[serde(default)]
    pub policy: PolicySettings,
}

/// How the packages of a realm in Go are built and tested. It is the same for everybody, so it is
/// here and not in the profile of whoever runs the tests.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GoEntry {
    /// Build tags that every build has.
    pub build_tags: Vec<String>,
    /// Packages whose tests are not run but only compiled, because they need a cluster for
    /// example: patterns as the go command takes them, relative to `test_dir`, such as
    /// `./test/e2e/...`.
    pub skip_packages: Vec<String>,
}

fn default_branch() -> BranchName {
    // A constant that satisfies the rules for branches.
    BranchName::new("main").unwrap_or_else(|_| unreachable!())
}

fn default_framework() -> String {
    Framework::ALL[0].name().into()
}

/// What an owner can vary about the policy of a realm. What every policy demands is in
/// [`Manifest::policy`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicySettings {
    /// How often the tests of an adapted realm must have passed, and the tests for a ticket
    /// with the code that was written for them.
    pub min_green_runs: u32,
    /// Most tests that may have been skipped.
    pub max_skipped: u32,
    /// Whether tests count only if somebody else than the author of the patch signed for
    /// them. By default so for realms that provide nothing: there the runner signs for the
    /// realm's own tests. A provider's kits are signed by its owner, who usually writes the
    /// patches too.
    pub kits_by_others: Option<bool>,
    /// Globs that no patch may touch, besides the tests.
    pub forbid_paths: Vec<String>,
    /// Persons who may offer patches, besides the owner.
    pub patch_from: Vec<String>,
}

impl Default for PolicySettings {
    fn default() -> Self {
        PolicySettings {
            min_green_runs: 2,
            max_skipped: 0,
            kits_by_others: None,
            forbid_paths: Vec::new(),
            patch_from: Vec::new(),
        }
    }
}

/// Where the version of a contract comes from when it enters the space.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractSource {
    /// The file with the contract in the provider's repository. Its SHA-256 names the
    /// version.
    #[serde(default)]
    pub file: Option<RelPath>,
    /// A name for the version, instead.
    #[serde(default)]
    pub version: Option<String>,
}

/// What a participant needs, by the manifest.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Part {
    pub(super) identity: Identity,
    /// The key, if its holder made it.
    pub(super) key: Option<KeySource>,
    /// The realms its key speaks for.
    pub(super) speaks_for: Vec<String>,
    /// The realms in its profile.
    pub(super) realms: Vec<String>,
}

impl RealmEntry {
    /// The repository.
    pub fn repo_url(&self) -> Result<RepoUrl> {
        // Without the value: it may be refused for carrying a password.
        RepoUrl::new(self.repo.as_str())
            .map_err(|e| Error::new(format!("realm {}: repo: {}", self.name, e.why)))
    }

    /// Its tests. Fails if nobody could run them.
    pub fn tests(&self) -> Result<TestFiles> {
        let dir = self.test_dir.as_deref().map(RepoDir::new).transpose();
        let dir = dir.map_err(|e| {
            Error::new(format!(
                "test_dir: {e}. Write a path within the repository, such as test_dir = \"svc\", or \
                 \".\" for the repository itself"
            ))
        })?;
        test_files(&self.framework, dir.as_ref())
    }

    /// How its packages are built and tested, if it is in Go. Fails if it is not, but says so.
    pub fn go_settings(&self) -> Result<GoSettings> {
        if self.go != GoEntry::default() && self.framework != Framework::GoTest.name() {
            return Err(Error::new(format!(
                "go is only for framework = {:?}, but this realm has {:?}",
                Framework::GoTest.name(),
                self.framework
            )));
        }
        let wrong = |what: &str, e: IdentError| Error::new(format!("go: {what}: {e}"));
        let (tags, packages) = (&self.go.build_tags, &self.go.skip_packages);
        let tags = tags.iter().map(|t| t.parse()).collect::<Result<_, _>>();
        let packages = packages.iter().map(|p| p.parse()).collect::<Result<_, _>>();
        Ok(GoSettings {
            build_tags: tags.map_err(|e| wrong("build_tags", e))?,
            skip_packages: packages.map_err(|e| wrong("skip_packages", e))?,
        })
    }

    /// Everybody who may offer patches without a delegation, the owner first.
    pub fn patch_from(&self) -> Vec<String> {
        let mut from = vec![self.owner.clone()];
        for person in &self.policy.patch_from {
            if !from.contains(person) {
                from.push(person.clone());
            }
        }
        from
    }

    fn kits_by_others(&self) -> bool {
        let usual = self.provides.is_empty();
        self.policy.kits_by_others.unwrap_or(usual)
    }

    /// The repository whose issues are tickets, if it has one there: what `github` says, or what
    /// `repo` is on `host`.
    fn on_github(&self, host: Option<&str>) -> Result<Option<String>, String> {
        if let Some(name) = &self.github {
            return match name.as_str() {
                "" => Ok(None),
                _ => check_repository(name, &self.name).map(|()| Some(name.clone())),
            };
        }
        let Some(path) = host.and_then(|host| path_on(&self.repo, host)) else {
            return Ok(None);
        };
        let name = path.trim_matches('/');
        let name = name.strip_suffix(".git").unwrap_or(name);
        check_repository(name, &self.name)?;
        Ok(Some(name.to_owned()))
    }
}

impl Manifest {
    /// Reads and checks a manifest.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(Error::io(path))?;
        Self::parse(&text).map_err(|e| Error::new(format!("{}: {e}", path.display())))
    }

    /// Reads and checks the text of a manifest.
    pub fn parse(text: &str) -> Result<Self> {
        let manifest: Manifest = toml::from_str(text).map_err(|e| {
            let line = e.span().map(|s| {
                let before = text.bytes().take(s.start);
                before.filter(|b| *b == b'\n').count() + 1
            });
            let line = line.map_or(String::new(), |n| format!("line {n}: "));
            // A key pasted into the wrong place must not get into a log.
            Error::new(format!("{line}{}", without_values(e.message())))
        })?;
        let problems = manifest.problems();
        if problems.is_empty() {
            return Ok(manifest);
        }
        Err(Error::new(problems.join("\n  ")))
    }

    /// Everything that is wrong, so that it can be mended in one go.
    fn problems(&self) -> Vec<String> {
        let mut bad = Vec::new();
        for (what, name) in [
            ("space_id", &self.space_id),
            ("trust_domain", &self.trust_domain),
        ] {
            if let Err(why) = check_name(name) {
                bad.push(format!("{what} {name:?} {why}"));
            }
        }
        if let Err(why) = check_hub_url(&self.hub.url) {
            bad.push(format!("hub.url {why}"));
        }
        if self.hub.listen.port() == 0 {
            bad.push("hub.listen needs a fixed port, since the profiles name it".into());
        }
        let people = self.people.iter().map(|p| p.name.as_str());
        bad.extend(check_names("person", people));
        let realms = self.realms.iter().map(|r| r.name.as_str());
        bad.extend(check_names("realm", realms));
        bad.extend(check_names(
            "contract",
            self.contracts.keys().map(String::as_str),
        ));
        if self.people.is_empty() || self.realms.is_empty() {
            bad.push("there must be at least one person and one realm".into());
        }
        for realm in &self.realms {
            let found = self.realm_problems(realm).into_iter();
            bad.extend(found.map(|why| format!("realm {}: {why}", realm.name)));
        }
        for (name, source) in &self.contracts {
            if self.provider(name).is_none() {
                bad.push(format!("contract {name}: no realm provides it"));
            }
            match (&source.file, &source.version) {
                (Some(_), None) => {}
                (None, Some(version)) => {
                    if let Err(why) = check_name(version) {
                        bad.push(format!("contract {name}: version {version:?} {why}"));
                    }
                }
                _ => bad.push(format!(
                    "contract {name}: give either file, whose SHA-256 names the version, or \
                     version"
                )),
            }
        }
        bad.extend(self.github_problems());
        bad.extend(self.key_problems());
        bad
    }

    fn github_problems(&self) -> Vec<String> {
        let Some(github) = &self.github else {
            let named = self.realms.iter().filter(|r| r.github.is_some());
            return named
                .map(|realm| {
                    format!(
                        "realm {}: github names a repository, but there is no table [github], \
                         which has the issues of GitHub become tickets. Add it, even if it is \
                         empty",
                        realm.name
                    )
                })
                .collect();
        };
        let mut bad = github.problems();
        let mut seen: BTreeMap<String, (&str, String)> = BTreeMap::new();
        for realm in &self.realms {
            let name = match realm.on_github(github.host()) {
                Ok(name) => name,
                Err(why) => {
                    bad.push(format!("realm {}: {why}", realm.name));
                    continue;
                }
            };
            // GitHub does not tell its names apart by their capitals.
            let Some(name) = name else { continue };
            match seen.get(&name.to_lowercase()) {
                Some((other, _)) => bad.push(format!(
                    "the realms {other} and {} both have the repository {name} on GitHub, so \
                     nobody could tell whose its issues are. Write github = \"\" for the one that \
                     takes no tickets from there",
                    realm.name
                )),
                None => {
                    seen.insert(name.to_lowercase(), (&realm.name, name));
                }
            }
        }
        if seen.is_empty() && bad.is_empty() {
            let host = github.host().unwrap_or("github.com");
            bad.push(format!(
                "there is a table [github], but no realm has a repository on {host}. Write which \
                 one it is under [[realms]], such as github = \"acme/shop\""
            ));
        }
        bad.into_iter()
            .map(|why| match why.starts_with("realm") {
                true => why,
                false => format!("github: {why}"),
            })
            .collect()
    }

    /// The repositories on GitHub whose issues become tickets, by realm: what a realm says under
    /// `github`, or what its `repo` is if that is on the host that `[github]` is about. None if
    /// there is no such table.
    pub fn repositories(&self) -> BTreeMap<String, String> {
        let Some(github) = &self.github else {
            return BTreeMap::new();
        };
        let named = self.realms.iter().filter_map(|realm| {
            let name = realm.on_github(github.host()).ok()??;
            Some((realm.name.clone(), name))
        });
        named.collect()
    }

    /// What the profile of the bridge says, if there is one.
    pub(super) fn bridge(&self) -> Option<BridgeSettings> {
        let github = self.github.as_ref()?;
        Some(BridgeSettings {
            label: github.label.clone(),
            answer_label: github.answer_label.clone(),
            api: github.api.clone(),
            account: github.account.clone(),
            token_env: github.token_env.clone(),
            poll: github.poll,
            repositories: self.repositories(),
        })
    }

    fn realm_problems(&self, realm: &RealmEntry) -> Vec<String> {
        let mut bad = Vec::new();
        for person in realm.patch_from() {
            if self.person(&person).is_none() {
                bad.push(format!("there is no person {person:?}"));
            }
        }
        if let Err(e) = RepoUrl::new(realm.repo.as_str()) {
            bad.push(format!("repo: {}", e.why));
        }
        if !(1..=MAX_RUNS).contains(&realm.policy.min_green_runs) {
            bad.push(format!("min_green_runs must be from 1 to {MAX_RUNS}"));
        }
        for contract in &realm.provides {
            let providers = self.realms.iter().filter(|r| r.provides.contains(contract));
            if providers.count() > 1 {
                bad.push(format!(
                    "contract {contract} must be provided by one realm only"
                ));
            }
            if !self.contracts.contains_key(contract) {
                bad.push(format!(
                    "it provides {contract}, but there is no [contracts.{contract}] saying \
                     where its version comes from"
                ));
            }
        }
        for contract in &realm.consumes {
            match self.provider(contract) {
                None => bad.push(format!(
                    "it consumes {contract}, which no realm of this manifest provides"
                )),
                Some(provider) if provider.name == realm.name => {
                    bad.push(format!("it consumes {contract}, which it provides itself"));
                }
                Some(_) => {}
            }
        }
        for (what, list) in [("provides", &realm.provides), ("consumes", &realm.consumes)] {
            if list.iter().collect::<BTreeSet<_>>().len() != list.len() {
                bad.push(format!("{what} names a contract twice"));
            }
        }
        if !realm.provides.is_empty() && realm.kits_by_others() && realm.patch_from().len() == 1 {
            bad.push(
                "kits_by_others leaves nobody to write the provider's patches: its kits are \
                 signed by the owner, who is the only one in patch_from. Add somebody there, \
                 or leave kits_by_others out"
                    .into(),
            );
        }
        if let Err(e) = realm.go_settings() {
            bad.push(e.to_string());
        }
        match self.policy(realm, 1).map(|policy| policy.validate()) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => bad.push(format!("forbid_paths: {e}")),
            Err(e) => bad.push(e.to_string()),
        }
        if let Err(e) = check_globs(&realm.source_paths) {
            bad.push(format!("source_paths: {e}"));
        }
        bad
    }

    fn key_problems(&self) -> Vec<String> {
        let mut bad = Vec::new();
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for part in self.parts() {
            let Some(key) = &part.key else { continue };
            let who = part.identity.to_string();
            if let Some(other) = seen.insert(key.public.to_hex(), who.clone()) {
                bad.push(format!(
                    "{other} and {who} have the same key; a key has one role only"
                ));
            }
            if let Some(file) = &key.file {
                if file.as_os_str().is_empty() || file.starts_with("~") {
                    bad.push(format!(
                        "the key file of {who} must be an absolute path, or one relative to \
                         the profile; ~ is not expanded"
                    ));
                }
            }
        }
        for person in &self.people {
            if person.owner_key.is_some() && self.owned_by(&person.name).is_empty() {
                bad.push(format!(
                    "{} has an owner_key but owns no realm",
                    person.name
                ));
            }
        }
        bad
    }

    /// Things that are allowed but unlikely to be meant.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.hub.url.starts_with("http://") && !is_loopback(&self.hub.url) {
            warnings.push(format!(
                "{} is not encrypted: everybody on the way can read the tokens. Put a reverse \
                 proxy with TLS in front of the hub and give its https address",
                self.hub.url
            ));
        }
        for realm in &self.realms {
            let name = &realm.name;
            // In Go the others are there as well, in the versions that go.mod names.
            let one_at_a_time = realm.framework == Framework::PythonUnittest.name();
            let provides_too = !(realm.consumes.is_empty() || realm.provides.is_empty());
            if one_at_a_time && (realm.consumes.len() > 1 || provides_too) {
                warnings.push(format!(
                    "realm {name}: its tests see one provider at a time in MAS_FIXTURE_DIR, the \
                     one whose contract changes, or its own checkout if it is its own. Tests \
                     that need another one at the same time have to find it themselves"
                ));
            }
        }
        for contract in self.contracts.keys() {
            if !self.realms.iter().any(|r| r.consumes.contains(contract)) {
                warnings.push(format!(
                    "contract {contract}: nobody consumes it. The removal of old behaviour is \
                     proven by its consumers' tests, so a change of it could not be finished"
                ));
            }
        }
        warnings
    }

    /// The person called `name`.
    pub fn person(&self, name: &str) -> Option<&Person> {
        self.people.iter().find(|p| p.name == name)
    }

    /// The realm called `name`.
    pub fn realm(&self, name: &str) -> Option<&RealmEntry> {
        self.realms.iter().find(|r| r.name == name)
    }

    /// The realm that provides a contract.
    pub fn provider(&self, contract: &str) -> Option<&RealmEntry> {
        let provides = |r: &&RealmEntry| r.provides.iter().any(|c| c == contract);
        self.realms.iter().find(provides)
    }

    /// Names of the realms a person owns.
    pub fn owned_by(&self, person: &str) -> Vec<String> {
        let owned = self.realms.iter().filter(|r| r.owner == person);
        owned.map(|r| r.name.clone()).collect()
    }

    /// Everybody with a profile.
    pub(super) fn parts(&self) -> Vec<Part> {
        let names = |realms: Vec<&RealmEntry>| -> Vec<String> {
            realms.into_iter().map(|r| r.name.clone()).collect()
        };
        let without_key = |identity| Part {
            identity,
            key: None,
            speaks_for: Vec::new(),
            realms: Vec::new(),
        };
        let mut parts = vec![
            without_key(Identity::Admin),
            without_key(Identity::Flow),
            Part {
                key: self.runner_key.clone(),
                ..without_key(Identity::Runner)
            },
        ];
        if self.github.is_some() {
            parts.push(Part {
                realms: self.repositories().into_keys().collect(),
                ..without_key(Identity::Bridge)
            });
        }
        for realm in &self.realms {
            parts.push(Part {
                identity: Identity::Merge(realm.name.clone()),
                key: realm.merge_key.clone(),
                speaks_for: vec![realm.name.clone()],
                realms: vec![realm.name.clone()],
            });
        }
        for person in &self.people {
            let owned = self.owned_by(&person.name);
            if !owned.is_empty() {
                parts.push(Part {
                    identity: Identity::Owner(person.name.clone()),
                    key: person.owner_key.clone(),
                    speaks_for: owned.clone(),
                    realms: owned,
                });
            }
            // A worker claims tasks for the realms in its profile, besides those that a
            // delegation opens to it.
            let works_for = self.realms.iter();
            let works_for = works_for.filter(|r| r.patch_from().contains(&person.name));
            parts.push(Part {
                identity: Identity::Agent(person.name.clone()),
                key: person.agent_key.clone(),
                speaks_for: Vec::new(),
                realms: names(works_for.collect()),
            });
        }
        parts
    }

    /// The policy for a realm (sections 4.4 and 6 of the specification), under the given
    /// version. Every policy demands
    ///
    /// - of an adaptation: the realm's own tests fail before it against the provider with the
    ///   old behaviour switched off, pass with it, and pass with the old behaviour on;
    /// - of the provider's own patches: its own tests pass;
    /// - of a removal, besides: the tests of all consumers pass;
    /// - of tests for a ticket: they fail without the code;
    /// - of code for a ticket: those tests failed before it and pass with it, and so do the
    ///   tests there were;
    /// - of all but the tests for a ticket: the tests are not touched.
    ///
    /// Fails if nobody could run the tests.
    pub fn policy(&self, realm: &RealmEntry, version: u64) -> Result<Policy> {
        use SubjectSelector::{Base, Candidate};
        use TestResult::{Failed, Passed};
        let line = |phase, subject, old_path, expect, roles: &[TaskRole]| RequireLine {
            phase,
            oracle: vec![OracleClass::PreExisting],
            subject,
            fixture_old_path: old_path,
            expect,
            min_runs: 1,
            applies_to: Some(roles.to_vec()),
            kit: None,
        };
        let adapt = [TaskRole::Adapt];
        let own = [TaskRole::Expand, TaskRole::Contract];
        let ticket = [TaskRole::Test, TaskRole::Code];
        let code = [TaskRole::Code];
        let (on, off) = (Some(OnOff::On), Some(OnOff::Off));
        let mut forbid_paths = realm.tests()?.globs();
        forbid_paths.extend(realm.policy.forbid_paths.iter().cloned());
        Ok(Policy {
            audience: Audience::new(&self.space_id),
            realm: realm.name.clone(),
            version,
            signers: SignerRule::default(),
            require: vec![
                line(Phase::Control, Base, off, Failed, &adapt),
                RequireLine {
                    min_runs: realm.policy.min_green_runs,
                    ..line(Phase::Green, Candidate, off, Passed, &adapt)
                },
                line(Phase::Regression, Candidate, on, Passed, &adapt),
                line(Phase::Regression, Candidate, None, Passed, &own),
                line(
                    Phase::ProviderVerify,
                    Candidate,
                    None,
                    Passed,
                    &[TaskRole::Contract],
                ),
                line(Phase::Control, Base, None, Failed, &ticket),
                RequireLine {
                    min_runs: realm.policy.min_green_runs,
                    ..line(Phase::Green, Candidate, None, Passed, &code)
                },
                line(Phase::Regression, Candidate, None, Passed, &code),
            ],
            non_vacuity: NonVacuity {
                max_skipped: realm.policy.max_skipped,
                // A skipped test was not executed.
                require_declared_equals_executed: realm.policy.max_skipped == 0,
            },
            independence: Independence {
                kit_author_ne_patch_author: realm.kits_by_others(),
                ..Independence::default()
            },
            patch_from: realm.patch_from(),
            forbid_paths,
            human_approval: HumanApproval::None,
        })
    }
}

/// The tests of a realm with the framework of this name, in `dir` or where they usually are.
/// Refuses what nobody could run.
pub(crate) fn test_files(framework: &str, dir: Option<&RepoDir>) -> Result<TestFiles> {
    let known = Framework::named(framework).ok_or_else(|| {
        Error::new(format!(
            "framework {framework:?} is not supported. Write {:?} for the tests that \"python3 -m \
             unittest discover -s TEST_DIR\" finds, or {:?} for those that \"go test ./...\" \
             runs in TEST_DIR, where go.mod is",
            Framework::PythonUnittest.name(),
            Framework::GoTest.name(),
        ))
    })?;
    // The default is a constant that satisfies the rules for directories.
    let usual = || RepoDir::new(known.default_test_dir()).unwrap_or_else(|_| unreachable!());
    TestFiles::new(known, dir.cloned().unwrap_or_else(usual)).map_err(|why| {
        Error::new(format!(
            "{why}. Write its name, such as test_dir = {:?}, or framework = {:?} if the tests \
             are in Go",
            known.default_test_dir(),
            Framework::GoTest.name(),
        ))
    })
}

/// Refuses globs that a delegation could not have.
fn check_globs(globs: &[String]) -> Result<()> {
    let any = mas_trust::Delegation {
        audience: Audience::new("s"),
        realm: "r".into(),
        grantee: "g".into(),
        contract: "c".into(),
        paths: globs.to_vec(),
        expires_at: chrono::DateTime::UNIX_EPOCH,
    };
    Ok(any.validate()?)
}

/// Names go into file names, principals and keys such as `realm/contract`.
fn check_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.len() > MAX_NAME {
        return Err("must have 1 to 64 characters");
    }
    let mut bytes = name.bytes();
    let first = bytes.next().is_some_and(|b| b.is_ascii_alphanumeric());
    if !first || !bytes.all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return Err(
            "must consist of ASCII letters, digits and ._- and begin with a letter or \
             digit",
        );
    }
    Ok(())
}

fn check_names<'a>(what: &str, names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut bad = Vec::new();
    let mut seen = BTreeSet::new();
    for name in names {
        if let Err(why) = check_name(name) {
            bad.push(format!("{what} {name:?} {why}"));
        }
        // Each has a directory, and some file systems do not tell capitals apart.
        if !seen.insert(name.to_ascii_lowercase()) {
            bad.push(format!(
                "{what} {name:?} occurs twice, or differs from another only in capitals"
            ));
        }
    }
    bad
}

fn check_hub_url(url: &str) -> Result<(), String> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("it has to begin with http:// or https://".into());
    }
    // The client knows best what it accepts; its message does not repeat the URL.
    mas_client::Client::new(url, "none")
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Refuses an address that the bridge would not send its token to. It is not repeated, as it could
/// have a password.
fn check_api(api: &str) -> Result<(), &'static str> {
    if !(api.starts_with("https://") || api.starts_with("http://") && is_loopback(api)) {
        return Err(
            "must begin with https://, as the token is sent there: https://api.github.com, or \
             https://HOST/api/v3 for an enterprise server",
        );
    }
    let odd = |c: char| c.is_control() || c.is_whitespace() || "@?#".contains(c);
    let (_, rest) = api.split_once("://").unwrap_or_default();
    if api.contains(odd) || rest.is_empty() || rest.starts_with(['/', ':']) {
        return Err("must be an address without credentials, query and fragment");
    }
    Ok(())
}

/// Refuses what is no name of a repository on GitHub.
fn check_repository(name: &str, realm: &str) -> Result<(), String> {
    Repository::new(name, realm).map(drop).map_err(|e| {
        let why = match e {
            mas_github::BridgeError::Config(why) => why,
            e => e.to_string(),
        };
        format!(
            "{name:?} is no repository on GitHub: {why}. Write github = \"OWNER/NAME\", such as \
             \"acme/shop\", or github = \"\" for a realm that takes no tickets from there"
        )
    })
}

/// The path of the repository at `url` if it is on `host`, reached by https or ssh.
fn path_on<'a>(url: &'a str, host: &str) -> Option<&'a str> {
    let (_, rest) = url.split_once("://")?;
    let (authority, path) = rest.split_once('/')?;
    let its = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    without_port(its).eq_ignore_ascii_case(host).then_some(path)
}

fn without_port(authority: &str) -> &str {
    match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    }
}

/// Whether a URL is about this machine.
pub(crate) fn is_loopback(url: &str) -> bool {
    let authority = url.split("://").nth(1).unwrap_or(url);
    let host = authority.split('/').next().unwrap_or_default();
    ["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .any(|own| host == *own || host.strip_prefix(own).is_some_and(|p| p.starts_with(':')))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Two people; one owns the provider and a consumer.
    pub(crate) const SPACE: &str = r#"
space_id = "acme-dev"
trust_domain = "acme"

[hub]
url = "http://127.0.0.1:7300"

[[people]]
name = "ann"
[[people]]
name = "ben"

[[realms]]
name = "catalog"
owner = "ann"
repo = "/srv/git/catalog.git"
source_paths = ["catalog/**"]
provides = ["price"]

[[realms]]
name = "invoice"
owner = "ann"
repo = "https://git.example/invoice.git"
consumes = ["price"]

[[realms]]
name = "shop"
owner = "ben"
repo = "ssh://git@git.example/shop.git"
branch = "trunk"
consumes = ["price"]
[realms.policy]
min_green_runs = 3
forbid_paths = ["ci/**"]
patch_from = ["ann"]

[contracts.price]
file = "contract/price.json"
"#;

    fn problem(old: &str, new: &str) -> String {
        assert!(SPACE.contains(old), "{old}");
        let text = SPACE.replacen(old, new, 1);
        Manifest::parse(&text).unwrap_err().to_string()
    }

    #[test]
    fn everybody_gets_what_they_need() {
        let manifest = Manifest::parse(SPACE).unwrap();
        assert_eq!(manifest.warnings(), Vec::<String>::new());
        let parts = manifest.parts();
        let part = |name: &str| parts.iter().find(|p| p.identity.to_string() == name);
        let owner = part("owner-ann").unwrap();
        assert_eq!(owner.speaks_for, ["catalog", "invoice"]);
        let agent = part("agent-ann").unwrap();
        assert!(agent.speaks_for.is_empty());
        assert_eq!(agent.realms, ["catalog", "invoice", "shop"]);
        assert_eq!(part("agent-ben").unwrap().realms, ["shop"]);
        assert_eq!(part("merge-shop").unwrap().speaks_for, ["shop"]);

        let shop = manifest.realm("shop").unwrap();
        let policy = manifest.policy(shop, 4).unwrap();
        policy.validate().unwrap();
        assert_eq!(policy.version, 4);
        assert_eq!(policy.patch_from, ["ben", "ann"]);
        assert_eq!(policy.forbid_paths, ["tests/**", "ci/**"]);
        assert_eq!(policy.require[1].min_runs, 3);
        assert!(policy.independence.kit_author_ne_patch_author);
        let catalog = manifest.realm("catalog").unwrap();
        let policy = manifest.policy(catalog, 1).unwrap();
        assert!(!policy.independence.kit_author_ne_patch_author);
    }

    #[test]
    fn mistakes_are_named() {
        for (old, new, says) in [
            ("\"ben\"\n\n", "\"Ann\"\n\n", "differs from another only"),
            ("owner = \"ben\"", "owner = \"bob\"", "no person \"bob\""),
            ("\"trunk\"", "\"-x\"", "line"),
            (
                "consumes = [\"price\"]",
                "consumes = [\"cost\"]",
                "no realm",
            ),
            ("provides = [\"price\"]", "", "no realm provides it"),
            (
                "[contracts.price]\nfile",
                "[contracts.cost]\nfile",
                "[contracts.price]",
            ),
            (
                "file = \"contract",
                "version = \"1\"\nfile = \"contract",
                "either file",
            ),
            ("min_green_runs = 3", "min_green_runs = 0", "from 1 to 100"),
            ("\"ci/**\"", "\"ci/{\"", "forbid_paths"),
            ("\"catalog/**\"", "\"catalog/{\"", "source_paths"),
            ("7300\"", "7300/?q\"", "hub.url"),
            ("patch_from", "patch_form", "unknown field"),
            ("name = \"shop\"", "name = \"a/b\"", "must consist of"),
            (
                "branch = \"trunk\"",
                "framework = \"pytest\"",
                "\"pytest\" is not supported. Write \"python-unittest\" for",
            ),
            (
                "\nconsumes",
                "\ntest_dir = \".\"\nconsumes",
                "test_dir = \"tests\"",
            ),
            (
                "\nconsumes",
                "\ntest_dir = \"../tests\"\nconsumes",
                "realm invoice: test_dir: invalid directory \"../tests\": has a \".\" or \"..\"",
            ),
            (
                "\nconsumes",
                "\nframework = \"go-test\"\ntest_dir = \"./svc\"\nconsumes",
                "component. Write a path within the repository, such as test_dir = \"svc\", or \".\"",
            ),
            (
                "\nconsumes",
                "\ngo = { build_tags = [\"e2e\"] }\nconsumes",
                "go is only for framework = \"go-test\", but this realm has \"python-unittest\"",
            ),
            (
                "\nconsumes",
                "\nframework = \"go-test\"\ngo = { build_tags = [\"mas_old_path_off\"] }\nconsumes",
                "go: build_tags: invalid build tag \"mas_old_path_off\": leaves out",
            ),
            (
                "\nconsumes",
                "\nframework = \"go-test\"\ngo = { skip_packages = [\"test/e2e\"] }\nconsumes",
                "go: skip_packages: invalid package pattern \"test/e2e\": does not begin with \"./\"",
            ),
            (
                "\nconsumes",
                "\nframework = \"go-test\"\ngo = { tags = [\"e2e\"] }\nconsumes",
                "unknown field",
            ),
            (
                "provides = [\"price\"]",
                "provides = [\"price\"]\npolicy = { kits_by_others = true }",
                "leaves nobody",
            ),
        ] {
            let error = problem(old, new);
            assert!(error.contains(says), "{new}: {error}");
        }
        // All at once.
        let text = SPACE.replace("owner = ", "framework = \"jest\"\nowner = ");
        let error = Manifest::parse(&text).unwrap_err().to_string();
        assert_eq!(error.matches("\"jest\"").count(), 3, "{error}");
    }

    #[test]
    fn where_the_tests_are_depends_on_the_framework() {
        let forbidden = |settings: &str| {
            let text = SPACE.replacen("consumes", &format!("{settings}\nconsumes"), 1);
            let manifest = Manifest::parse(&text).unwrap();
            let invoice = manifest.realm("invoice").unwrap();
            let dir = invoice.tests().unwrap().dir().to_string();
            (dir, manifest.policy(invoice, 1).unwrap().forbid_paths)
        };
        for (settings, dir, globs) in [
            ("", "tests", &["tests/**"][..]),
            ("framework = \"python-unittest\"", "tests", &["tests/**"]),
            (
                "test_dir = \"src/checks\"",
                "src/checks",
                &["src/checks/**"],
            ),
            (
                "framework = \"go-test\"",
                ".",
                &["**/*_test.go", "**/testdata/**"],
            ),
            (
                "framework = \"go-test\"\ntest_dir = \"op\"",
                "op",
                &["op/**/*_test.go", "op/**/testdata/**"],
            ),
        ] {
            let (found, forbidden) = forbidden(settings);
            assert_eq!(found, dir, "{settings}");
            assert_eq!(forbidden, globs, "{settings}");
        }
    }

    #[test]
    fn a_realm_in_go_says_how_it_is_built() {
        let settings = "framework = \"go-test\"\n\
                        go = { build_tags = [\"e2e\"], skip_packages = [\"./test/e2e/...\"] }";
        let text = SPACE.replacen("consumes", &format!("{settings}\nconsumes"), 1);
        let manifest = Manifest::parse(&text).unwrap();
        let go = |realm: &str| manifest.realm(realm).unwrap().go_settings().unwrap();
        assert_eq!(go("invoice").build_tags[0].as_str(), "e2e");
        assert_eq!(go("invoice").skip_packages[0].as_str(), "./test/e2e/...");
        assert_eq!(go("shop"), GoSettings::default());
    }

    #[test]
    fn a_password_is_not_repeated() {
        let error = problem("https://git.example", "https://ben:hunter2@git.example");
        assert!(error.contains("carries credentials"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
        let error = problem("127.0.0.1:7300", "ben:hunter2@hub");
        assert!(!error.contains("hunter2"), "{error}");
        let error = problem("name = \"ben\"", "name = \"ben\"\nowner_key = \"hunter2\"");
        assert!(!error.contains("hunter2"), "{error}");
    }

    #[test]
    fn keys_have_one_role_and_a_usable_place() {
        let public = mas_trust::KeyPair::from_seed([7; 32]).public().to_hex();
        let keys = |owner: &str, agent: &str| {
            let of = |file: &str| format!("{{ public = \"{public}\", file = \"{file}\" }}");
            let (owner, agent) = (of(owner), of(agent));
            format!("name = \"ben\"\nowner_key = {owner}\nagent_key = {agent}")
        };
        let error = problem("name = \"ben\"", &keys("/a", "~/b"));
        assert!(error.contains("the same key"), "{error}");
        assert!(error.contains("~ is not expanded"), "{error}");
    }

    #[test]
    fn unlikely_settings_are_pointed_out() {
        let text = SPACE.replace("http://127.0.0.1:7300", "http://hub.example");
        let text = text.replace("consumes = [\"price\"]\n", "");
        let warnings = Manifest::parse(&text).unwrap().warnings();
        assert!(warnings[0].contains("not encrypted"), "{warnings:?}");
        assert!(warnings[1].contains("nobody consumes"), "{warnings:?}");
        assert!(is_loopback("http://127.0.0.1:1/x") && is_loopback("http://[::1]"));
        assert!(!is_loopback("http://127.0.0.1.example"));
    }

    /// The same group with issues on GitHub: `github` is what `[github]` says.
    fn on_github(github: &str) -> String {
        let text = SPACE.replace("git.example/", "github.com/acme/");
        text.replacen("[[people]]", &format!("[github]\n{github}\n[[people]]"), 1)
    }

    #[test]
    fn issues_belong_to_the_realm_whose_repository_they_are_in() {
        let repositories = |text: &str| {
            let manifest = Manifest::parse(text).unwrap();
            let of_bridge = manifest.bridge().map(|b| b.repositories);
            assert_eq!(of_bridge.unwrap_or_default(), manifest.repositories());
            let found = manifest.repositories().into_iter();
            let found: Vec<String> = found
                .map(|(realm, name)| format!("{realm} {name}"))
                .collect();
            found.join(", ")
        };
        let usual = on_github("");
        assert_eq!(repositories(&usual), "invoice acme/invoice, shop acme/shop");
        assert_eq!(repositories(&usual.replace("[github]\n", "")), "");
        // One of another realm, one that a realm names itself, and one of a realm without tickets.
        let owner = "owner = \"ann\"";
        for (says, found) in [
            (
                "github = \"acme/list\"",
                "catalog acme/list, invoice acme/invoice, shop acme/shop",
            ),
            ("github = \"\"", "invoice acme/invoice, shop acme/shop"),
        ] {
            let text = usual.replacen(owner, &format!("{owner}\n{says}"), 1);
            assert_eq!(repositories(&text), found);
        }
        for (api, host, is_found) in [
            ("https://api.github.com/", "github.com", true),
            ("https://api.github.com", "GitHub.com:443", true),
            ("https://api.github.com", "github.com.example", false),
            ("https://git.example:8443/api/v3", "git.example", true),
            ("https://git.example/api/v3", "github.com", false),
            ("https://api.git.example/api/v3", "git.example", false),
            // With a path the name is that of the server itself.
            ("https://api.git.example/api/v3", "api.git.example", true),
            ("https://api.acme.ghe.com", "acme.ghe.com", true),
        ] {
            let text =
                on_github(&format!("api = \"{api}\"")).replace("github.com/", &format!("{host}/"));
            let text = text.replace(&format!("https://api.{host}/"), "https://api.github.com/");
            let found = Manifest::parse(&text).map(|m| m.repositories().len());
            assert_eq!(
                found.unwrap_or(0),
                if is_found { 2 } else { 0 },
                "{api} {host}"
            );
        }
    }

    #[test]
    fn mistakes_about_github_are_named() {
        let secret = "ghp_0123456789abcdefghijABCDEFGHIJ012345";
        for (settings, says) in [
            (
                "label = \"\"",
                "github: label is \"\", but a label is not empty",
            ),
            ("answer_label = \"a,b\"", "github: answer_label is \"a,b\""),
            (
                "label = \"MAS-Question\"",
                "label and answer_label are both",
            ),
            (
                "api = \"http://git.example/api/v3\"",
                "github: api must begin with https://",
            ),
            (
                "api = \"https://ben:hunter2@git.example\"",
                "github: api must be an address",
            ),
            ("account = \"my app\"", "github: account must be"),
            ("poll = \"0s\"", "github: poll"),
            (&format!("token_env = \"{secret}\""), "token_env"),
            ("token = \"x\"", "unknown field"),
            (
                "api = \"https://git.example/api/v3\"",
                "no realm has a repository on git.example",
            ),
        ] {
            let error = Manifest::parse(&on_github(settings))
                .unwrap_err()
                .to_string();
            assert!(error.contains(says), "{settings}: {error}");
            assert!(
                !error.contains(secret) && !error.contains("hunter2"),
                "{error}"
            );
        }
        for (old, new, says) in [
            (
                "[github]\n",
                "",
                "realm catalog: github names a repository, but there is no table",
            ),
            (
                "\"acme/list\"",
                "\"list\"",
                "realm catalog: \"list\" is no repository on GitHub",
            ),
            (
                "\"acme/list\"",
                "\"https://github.com/acme/list\"",
                "is no repository on GitHub",
            ),
            (
                "\"acme/list\"",
                "\"Acme/Shop\"",
                "the realms catalog and shop both have",
            ),
            (
                "acme/invoice",
                "acme/shop",
                "the realms invoice and shop both have",
            ),
        ] {
            let github = on_github("").replacen("owner =", "github = \"acme/list\"\nowner =", 1);
            Manifest::parse(&github).unwrap();
            let error = Manifest::parse(&github.replacen(old, new, 1)).unwrap_err();
            assert!(error.to_string().contains(says), "{new}: {error}");
        }
    }

    #[test]
    fn a_group_can_do_without_contracts() {
        let (text, _) = SPACE.split_once("[contracts.price]").unwrap();
        let text = text.replace("consumes = [\"price\"]\n", "");
        let manifest = Manifest::parse(&text.replace("provides = [\"price\"]\n", "")).unwrap();
        assert_eq!(manifest.warnings(), Vec::<String>::new());
        let everybody = manifest.parts();
        assert!(everybody.iter().all(|p| p.identity != Identity::Bridge));
    }

    #[test]
    fn the_bridge_is_there_if_github_is() {
        let manifest = Manifest::parse(&on_github("")).unwrap();
        let parts = manifest.parts();
        let bridge = parts.iter().find(|p| p.identity == Identity::Bridge);
        let bridge = bridge.unwrap();
        assert_eq!(bridge.realms, ["invoice", "shop"]);
        assert!(bridge.speaks_for.is_empty() && bridge.key.is_none());
    }

    #[test]
    fn a_policy_lets_tickets_through_and_asks_for_failing_tests() {
        let manifest = Manifest::parse(SPACE).unwrap();
        for realm in &manifest.realms {
            let policy = manifest.policy(realm, 1).unwrap();
            mas_vocab::takes_tickets(&policy).unwrap();
        }
        let shop = manifest.realm("shop").unwrap();
        let policy = manifest.policy(shop, 1).unwrap();
        let lines = |role| -> Vec<(Phase, TestResult, u32)> {
            let lines = policy.require.iter().filter(|l| l.applies(role));
            lines.map(|l| (l.phase, l.expect, l.min_runs)).collect()
        };
        let control = (Phase::Control, TestResult::Failed, 1);
        assert_eq!(lines(TaskRole::Test), [control]);
        // As often as an adaptation has to pass.
        let green = (Phase::Green, TestResult::Passed, 3);
        let regression = (Phase::Regression, TestResult::Passed, 1);
        assert_eq!(lines(TaskRole::Code), [control, green, regression]);
        // What the lines ask of a contract change stays as it was.
        assert_eq!(lines(TaskRole::Adapt).len(), 3);
        assert_eq!(lines(TaskRole::Answer), []);
    }
}
