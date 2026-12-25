//! Checks a participant's setup before anything depends on it.

use std::collections::btree_map::{BTreeMap, Entry};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mas_go::{Go, COMPILES, OWN_GO_MOD};
use mas_runner::{Trial, TrialError, Tried};
use mas_trust::{Digest, KeyId, OnOff, Role, Verifier};
use mas_vocab::kinds::{Delegation, Policy, Realm};
use mas_vocab::{
    realm_by_owner, roles, scan_pages, written_by_owner, BlobStore, Dependencies, Framework, Kind,
    TestFiles, Typed,
};
use serde::Serialize;

use crate::actors::API_BUDGET;
use crate::checkout::Checkout;
use crate::participant::Participant;
use crate::process::{command, run};
use crate::rehearsal::{compiler_messages, trial};
use crate::setup::{is_loopback, test_files};
use crate::text::one_line;
use crate::{Error, Result};

/// Tuples read in one go.
const PAGE: usize = 1_000;
/// Longest time for a program to say its version, or for fetching one repository. Its tests
/// have longer.
const LIMIT: Duration = Duration::from_secs(60);

/// What the adapter for Go says before the reason why a module does not build with its own
/// go.mod, and about a module that is not on this machine.
const OWN_BUILD: &str = "It does not build with its own go.mod: ";
const NOT_DOWNLOADED: &str = "could not be downloaded";
const MODULES: &str =
    "Modules are downloaded by the user who runs this. A private one takes GOPRIVATE, from the \
     environment or from go_env in the table [runner] of the profile, and access to its host by \
     ~/.netrc or the ssh agent";

/// How a check went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Finding {
    /// As it should be.
    Ok,
    /// Works, but perhaps not as intended.
    Warning,
    /// Has to be mended.
    Failed,
}

/// One check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    /// What was looked at.
    pub what: String,
    /// How it is.
    pub finding: Finding,
    /// What was found, and what to do about it.
    pub detail: String,
}

/// Which agent a worker is going to drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Agent {
    /// The Claude CLI at this place, on the person's subscription. Only its presence and its
    /// version are looked at: whether it is logged in shows when it works.
    Claude(PathBuf),
    /// The API with the key in this environment variable.
    Api(String),
    /// A program of the person's own.
    Command,
}

/// All checks of a participant.
#[derive(Debug, Default, Serialize)]
pub struct Report {
    /// In the order in which they were made.
    pub checks: Vec<Check>,
}

impl Report {
    fn add(&mut self, what: &str, finding: Finding, detail: impl Into<String>) {
        self.checks.push(Check {
            what: what.into(),
            finding,
            // Some of it comes from the hub or a program.
            detail: one_line(&detail.into()),
        });
    }

    fn ok(&mut self, what: &str, detail: impl Into<String>) {
        self.add(what, Finding::Ok, detail);
    }

    fn warn(&mut self, what: &str, detail: impl Into<String>) {
        self.add(what, Finding::Warning, detail);
    }

    fn fail(&mut self, what: &str, detail: impl Into<String>) {
        self.add(what, Finding::Failed, detail);
    }

    /// Whether nothing has to be mended.
    pub fn is_healthy(&self) -> bool {
        self.checks.iter().all(|c| c.finding != Finding::Failed)
    }
}

/// Checks everything the participant needs. Changes nothing, runs no model and does not look
/// at anybody's login. Goes on after a failed check as far as that makes sense.
pub async fn examine(p: &Participant, agent: &Agent) -> Report {
    let mut report = Report::default();
    let accepted_as = hub(p, &mut report).await;
    let accepted = accepted_as.is_some();
    // Without the hub, the name still tells what the machine has to have.
    let role = accepted_as.unwrap_or_else(|| {
        let name = p.profile.principal.as_str();
        let known = [
            ("runner", roles::RUNNER),
            ("merge-", roles::MERGE_ACTOR),
            ("owner-", roles::OWNER),
            ("agent-", roles::AGENT),
        ];
        let known = known.iter().find(|(start, _)| name.starts_with(start));
        known.map_or("", |(_, role)| *role).to_owned()
    });
    let id = key_file(p, &role, &mut report);
    let mut verifier = None;
    if accepted {
        verifier = trust(p, &mut report).await;
        if let (Some(verifier), Some((role, id))) = (&verifier, id) {
            listed(p, verifier, role, &id, &mut report);
        }
        blobs(p, &mut report).await;
    }
    git(&role, &mut report).await;
    if role == roles::AGENT {
        look_for_agent(p, agent, &mut report).await;
    }
    if let Some(verifier) = verifier {
        if let Err(e) = repositories(p, &role, agent, &verifier, &mut report).await {
            report.fail("repositories", e.to_string());
        }
    }
    report
}

/// The caller's role, if the hub accepts it.
async fn hub(p: &Participant, report: &mut Report) -> Option<String> {
    let url = &p.profile.url;
    if url.starts_with("http://") && !is_loopback(url) {
        report.warn(
            "hub address",
            format!("{url} is not encrypted: everybody on the way can read your token"),
        );
    }
    match p.confirm().await {
        Ok(info) => {
            report.ok(
                "hub",
                format!(
                    "{url} answers: space {}, revision {}",
                    info.space_id, info.rev
                ),
            );
            let who = &info.principal;
            report.ok(
                "token",
                format!("accepted as {}, role {}", who.name, who.role),
            );
            Some(who.role.clone())
        }
        Err(e) if e.is_unavailable() => {
            report.fail(
                "hub",
                format!("{e}. Is the hub running, and is {url} its address from here?"),
            );
            None
        }
        Err(e) if e.is_refused() => {
            report.ok("hub", format!("{url} answers"));
            report.fail(
                "token",
                "refused. Either the hub was not started again since the token was issued, or \
                 the token was withdrawn: ask the operator for a new profile",
            );
            None
        }
        Err(e) => {
            report.fail("hub", e.to_string());
            None
        }
    }
}

/// The key of somebody who signs, with the role it has to have in the trust policy.
fn key_file(p: &Participant, role: &str, report: &mut Report) -> Option<(Role, KeyId)> {
    let signs = match role {
        roles::RUNNER => Role::Runner,
        roles::MERGE_ACTOR => Role::MergeActor,
        roles::OWNER => Role::Owner,
        roles::AGENT => Role::Agent,
        _ => return None,
    };
    match p.key() {
        Ok(key) => {
            let id = key.key_id();
            report.ok("key file", format!("readable by you alone, key {id}"));
            Some((signs, id))
        }
        Err(e) => {
            report.fail("key file", e.to_string());
            None
        }
    }
}

/// The trust policy in force, if there is one.
async fn trust(p: &Participant, report: &mut Report) -> Option<Verifier> {
    match p.require_verifier().await {
        Ok(verifier) => {
            let version = verifier.trust_policy().version;
            report.ok(
                "trust policy",
                format!("version {version}, signed by the root key in your profile"),
            );
            Some(verifier)
        }
        Err(e) => {
            report.fail("trust policy", e.to_string());
            None
        }
    }
}

/// Whether what the participant signs counts.
fn listed(p: &Participant, verifier: &Verifier, role: Role, id: &KeyId, report: &mut Report) {
    let trust = verifier.trust_policy();
    let version = trust.version;
    let what = "key in the trust policy";
    let subject = match role {
        Role::Runner | Role::MergeActor => Some(&p.profile.principal),
        Role::Owner | Role::Agent => p.profile.person.as_ref(),
    };
    let revoked = trust.revoked.iter().find(|r| r.key_id == *id);
    let known = trust.keys.iter().find(|k| k.key_id == *id);
    match known {
        None => report.fail(
            what,
            format!(
                "version {version} does not list it, so nothing you sign counts. Either the \
                 profile names the wrong key file, or a newer trust policy is not published yet"
            ),
        ),
        Some(_) if revoked.is_some() => report.fail(
            what,
            format!(
                "it is revoked from revision {} on",
                revoked.map_or(0, |r| r.distrust_from_rev)
            ),
        ),
        Some(k) if k.not_after.is_some_and(|t| t < chrono::Utc::now()) => {
            report.fail(what, "it has expired");
        }
        Some(k) if k.role != role || Some(&k.subject) != subject => report.fail(
            what,
            format!(
                "it is listed as the {} {}, but you are {}",
                k.role, k.subject, p.profile.principal
            ),
        ),
        Some(k) => {
            let silent = p.profile.realms.iter().find(|r| !k.realms.contains(r));
            match silent.filter(|_| matches!(role, Role::Owner | Role::MergeActor)) {
                Some(realm) => report.fail(
                    what,
                    format!("it does not speak for realm {realm} of your profile"),
                ),
                None => report.ok(what, format!("listed as the {} {}", k.role, k.subject)),
            }
        }
    }
}

async fn blobs(p: &Participant, report: &mut Report) {
    // Nobody has stored this, but the store has to say so.
    match p.blobs().contains(&Digest::of_bytes(b"mas doctor")).await {
        Ok(_) => report.ok("blob store", "answers"),
        Err(e) => report.fail("blob store", e.to_string()),
    }
}

/// The first line that a program prints when asked for its version.
async fn version(program: &Path) -> Result<String> {
    let name = program.display().to_string();
    let mut command = command(program, ["--version"]);
    // Whatever pays for a model is none of this program's business here.
    for (variable, _) in std::env::vars_os() {
        let text = variable.to_string_lossy().to_ascii_uppercase();
        if ["KEY", "TOKEN", "SECRET", "PASSWORD"]
            .iter()
            .any(|s| text.contains(s))
        {
            command.env_remove(variable);
        }
    }
    let done = run(&name, command, LIMIT).await?;
    if !done.status.success() {
        return Err(Error::new(format!(
            "{name} --version ended with {}",
            done.status
        )));
    }
    let lines = [done.stdout, done.stderr].join("\n");
    let first = lines.lines().map(str::trim).find(|l| !l.is_empty());
    Ok(first.unwrap_or("no version given").to_owned())
}

async fn git(role: &str, report: &mut Report) {
    let works_with_it = [
        roles::RUNNER,
        roles::MERGE_ACTOR,
        roles::OWNER,
        roles::AGENT,
    ];
    if works_with_it.contains(&role) {
        match version(Path::new("git")).await {
            Ok(v) => report.ok("git", v),
            Err(e) => report.fail("git", e.to_string()),
        }
    }
}

/// What tests with a framework need to run at all.
async fn language(
    p: &Participant,
    role: &str,
    agent: &Agent,
    framework: Framework,
    report: &mut Report,
) {
    let runner = &p.profile.runner;
    let or = |set: &Option<PathBuf>, usual: &str| set.clone().unwrap_or_else(|| usual.into());
    let (what, found) = match (framework, role) {
        // An agent starts it by this name.
        (Framework::PythonUnittest, roles::AGENT) => {
            ("python", version(Path::new("python3")).await)
        }
        (Framework::PythonUnittest, _) => ("python", version(&or(&runner.python, "python3")).await),
        (Framework::GoTest, _) => {
            let go = match role {
                roles::AGENT => or(&p.profile.worker.go, "go"),
                _ => or(&runner.go, "go"),
            };
            let found = Go::find(&go, &std::env::temp_dir()).await;
            let found = found.map(|go| format!("{}, {}", go.version(), go.program().display()));
            ("go", found.map_err(|e| Error::new(e.to_string())))
        }
    };
    match (found, role) {
        (Ok(found), _) => report.ok(what, found),
        (Err(e), roles::OWNER) => report.warn(
            what,
            format!("{e}. You need it to publish test kits (mas kit publish)"),
        ),
        (Err(e), roles::AGENT) => match (framework, agent) {
            (Framework::PythonUnittest, _) => report.warn(
                what,
                format!("{e}. Your agent cannot run the tests before it offers a patch"),
            ),
            (Framework::GoTest, Agent::Api(_)) => report.warn(
                what,
                format!(
                    "{e}. With --allow-commands, your worker gives tasks in repositories in Go \
                     back without it"
                ),
            ),
            (Framework::GoTest, _) => report.fail(
                what,
                format!("{e}. Your worker gives tasks in repositories in Go back without it"),
            ),
        },
        (Err(e), _) => report.fail(what, e.to_string()),
    }
}

async fn look_for_agent(p: &Participant, agent: &Agent, report: &mut Report) {
    if matches!(agent, Agent::Api(_)) && p.profile.worker.max_budget_usd.is_some() {
        report.fail("limits", API_BUDGET);
    }
    match agent {
        Agent::Claude(program) => match version(program).await {
            Ok(v) => report.ok(
                "agent CLI",
                format!(
                    "{}: {v}. Whether it is logged in was not looked at",
                    program.display()
                ),
            ),
            Err(e) => report.fail(
                "agent CLI",
                format!("{e}. Install it, or name it with --claude-bin"),
            ),
        },
        Agent::Api(name) => match std::env::var_os(name).is_some_and(|v| !v.is_empty()) {
            true => report.ok("API key", format!("{name} is set. It was not tried")),
            false => report.fail("API key", format!("{name} is not set")),
        },
        Agent::Command => {}
    }
}

/// A realm with what is at the head of its branch.
struct Fetched<'a> {
    realm: &'a Typed<Realm>,
    tests: TestFiles,
    checkout: Checkout,
}

async fn repositories(
    p: &Participant,
    role: &str,
    agent: &Agent,
    verifier: &Verifier,
    report: &mut Report,
) -> Result<()> {
    let name = &p.profile.space;
    let all = scan_pages(p.space(), &Realm::template_in(name), PAGE).await?;
    let all = all.items;
    let mut wanted: Vec<String> = match role {
        // It runs the tests of everybody.
        roles::RUNNER => all.iter().map(|r| r.realm.clone()).collect(),
        roles::MERGE_ACTOR | roles::OWNER | roles::AGENT => p.profile.realms.clone(),
        _ => return Ok(()),
    };
    // Besides those whose tests the participant runs.
    let mut providers = Vec::new();
    if let (roles::AGENT, Some(person)) = (role, &p.profile.person) {
        let own = wanted.len();
        let delegated = Delegation::template_in(name).grantee(person);
        let delegated = scan_pages(p.space(), &delegated, PAGE).await?.items;
        // Those of strangers are nothing to look into.
        let by_owner = |d: &&Typed<Delegation>| written_by_owner(verifier, &d.envelope, &d.realm);
        for d in delegated.iter().filter(by_owner) {
            match d.verify(verifier) {
                Ok(_) => wanted.push(d.realm.clone()),
                Err(e) => report.warn(
                    &format!("delegation from realm {}", d.realm),
                    format!("tuple {} does not count: {e}", d.id()),
                ),
            }
        }
        // With a delegation, there are tasks to do nevertheless.
        let own = p
            .profile
            .realms
            .iter()
            .filter(|r| !wanted[own..].contains(r));
        let policies = policies(p, verifier).await?;
        for realm in own {
            if let Some(policy) = policies.get(realm) {
                if !policy.patch_from.contains(person) {
                    report.fail(
                        &format!("policy of {realm}"),
                        format!(
                            "it does not name {person} in patch_from, so its merge actor accepts \
                             no patch of yours, and your worker claims nothing there. If that is \
                             a mistake, the owner of {realm} puts it right in the manifest with \
                             mas apply. Otherwise take {realm} out of realms in your profile"
                        ),
                    );
                }
            }
        }
        // Its tests run against the providers' checkouts, too.
        let provides = |r: &&Typed<Realm>| !r.provides.is_empty();
        providers.extend(all.iter().filter(provides).map(|r| r.realm.clone()));
    }
    if role != roles::MERGE_ACTOR {
        let named = |realm| Framework::named(&realm_by_owner(verifier, &all, realm)?.framework);
        let frameworks: BTreeSet<Framework> = wanted.iter().filter_map(|r| named(r)).collect();
        for framework in frameworks {
            language(p, role, agent, framework, report).await;
        }
    }
    wanted.extend(providers);
    wanted.sort();
    wanted.dedup();
    if wanted.is_empty() {
        report.warn(
            "repositories",
            "your profile names no realm, so there is nothing to do",
        );
    }
    let mut checkouts = BTreeMap::new();
    for realm in wanted {
        let what = format!("realm {realm}");
        let Some(tuple) = realm_by_owner(verifier, &all, &realm) else {
            report.fail(
                &what,
                "its owner has not published it. The owner does so with mas apply",
            );
            continue;
        };
        let tests = match test_files(&tuple.framework, Some(&tuple.test_dir)) {
            Ok(tests) => tests,
            Err(why) => {
                report.fail(&what, why.to_string());
                continue;
            }
        };
        let (url, branch) = (&tuple.repo_url, &tuple.branch);
        let fetched = tokio::time::timeout(LIMIT, Checkout::of(url, branch)).await;
        let checkout = match fetched.unwrap_or_else(|_| {
            let seconds = LIMIT.as_secs();
            Err(Error::new(format!("no answer within {seconds} s")))
        }) {
            Ok(checkout) => checkout,
            Err(e) => {
                report.fail(
                    &what,
                    format!(
                        "{url}: {e}. git runs without your configuration and credential helpers; \
                         what it uses is ~/.ssh and the ssh agent, or ~/.netrc"
                    ),
                );
                continue;
            }
        };
        if let Some(why) = without_tests(&tests, &checkout) {
            report.fail(&what, format!("{url}: {why} at the head of {branch}"));
            continue;
        }
        let mut detail = format!("{url} fetched, {branch} at {}", checkout.head);
        if role == roles::MERGE_ACTOR {
            detail.push_str(". Whether you may push was not tried");
        }
        report.ok(&what, detail);
        let fetched = Fetched {
            realm: tuple,
            tests,
            checkout,
        };
        checkouts.insert(realm, fetched);
    }
    if role == roles::RUNNER {
        run_tests(p, verifier, &checkouts, report).await?;
    }
    Ok(())
}

/// What is not where the realm says that its tests are.
fn without_tests(tests: &TestFiles, checkout: &Checkout) -> Option<String> {
    let dir = tests.dir().in_checkout(checkout.root());
    match tests.framework() {
        Framework::PythonUnittest => {
            (!dir.is_dir()).then(|| format!("there is no test directory {}", tests.dir()))
        }
        Framework::GoTest => {
            if dir.join("go.mod").is_file() {
                return None;
            }
            let place = tests.dir().below_root().unwrap_or("the root");
            let others = checkout.files().unwrap_or_default();
            let mut others: Vec<&str> = others
                .iter()
                .filter_map(|path| path.strip_suffix("/go.mod"))
                .collect();
            others.sort_unstable();
            others.truncate(5);
            let others = match others.is_empty() {
                true => String::new(),
                false => format!(", but in {}", others.join(", ")),
            };
            Some(format!(
                "test_dir has to be the directory of go.mod, and there is none in {place}{others}"
            ))
        }
    }
}

/// Runs the tests of every realm that has to do with a contract, as they are now. If they
/// cannot run here, or fail without any patch, no patch for the realm can be judged.
async fn run_tests(
    p: &Participant,
    verifier: &Verifier,
    checkouts: &BTreeMap<String, Fetched<'_>>,
    report: &mut Report,
) -> Result<()> {
    let name = &p.profile.space;
    let dependencies = Dependencies::read(p.space(), name, verifier, None).await?;
    // That of a provider also judges the tests of its consumers, when the old behaviour is
    // removed.
    let policies = policies(p, verifier).await?;
    let mut trials: BTreeMap<Framework, Trial> = BTreeMap::new();
    for (provider, provided) in checkouts {
        for contract in &provided.realm.provides {
            let consumers = dependencies.in_force.iter();
            let consumers = consumers.filter(|d| d.contract == *contract);
            let consumers = consumers
                .map(|d| d.realm.as_str())
                .filter(|c| c != provider);
            for realm in std::iter::once(provider.as_str()).chain(consumers) {
                let Some(Fetched {
                    tests, checkout, ..
                }) = checkouts.get(realm)
                else {
                    continue;
                };
                let framework = tests.framework();
                let trial = match trials.entry(framework) {
                    Entry::Occupied(known) => known.into_mut(),
                    Entry::Vacant(new) => new.insert(trial(&p.profile.runner, framework)?),
                };
                let (root, provided) = (checkout.root(), provided.checkout.root());
                let own_go_mod = framework == Framework::GoTest && realm != provider;
                let done = trial.run(tests, root, provided, OnOff::On, own_go_mod);
                let what = format!("tests of {realm} with {contract}");
                match (done.await, framework) {
                    (Ok(done), Framework::PythonUnittest) => {
                        judge(&what, &done, [realm, provider], &policies, report);
                    }
                    (Ok(mut done), Framework::GoTest) => {
                        if !without_builds(&what, realm, &mut done, report) {
                            judge(&what, &done, [realm, provider], &policies, report);
                        }
                    }
                    (Err(e), _) => report.fail(&what, explained(&e)),
                }
            }
        }
    }
    Ok(())
}

/// Reports whether a repository in Go compiles, takes that out of what its tests did, and
/// returns whether there is no more to say.
fn without_builds(what: &str, realm: &str, done: &mut Tried, report: &mut Report) -> bool {
    if done.failed.iter().any(|test| test == OWN_GO_MOD) {
        let said = done.log.split_once(OWN_BUILD).map_or("", |(_, said)| said);
        let mut said = said.lines().filter(|l| !l.starts_with("exit status"));
        let why = match said.next() {
            Some(line) => line.trim_end_matches("; to add:").to_owned(),
            // The machine could not even try.
            None => format!("a module {NOT_DOWNLOADED}. {MODULES}"),
        };
        report.warn(
            &format!("go.mod of {realm}"),
            format!(
                "with the version of the provider that go.mod names, instead of its checkout, \
                 this does not build here, so nobody will notice if a patch forgets to raise \
                 that version: {why}"
            ),
        );
    }
    let messages = compiler_messages(done);
    for tests in [&mut done.tests, &mut done.failed] {
        tests.retain(|test| test != OWN_GO_MOD && test != COMPILES);
    }
    if let Some(messages) = messages {
        let first = messages.lines().next().unwrap_or_default();
        report.fail(
            what,
            format!(
                "it does not compile without any patch, so {} of {} tests cannot run or fail: \
                 {first}. Until it does here, no patch for this realm can pass",
                done.failed.len(),
                done.tests.len()
            ),
        );
        return true;
    }
    if done.tests.is_empty() {
        report.warn(
            what,
            "it compiles, but there are no tests. Of what a patch breaks, only what the compiler \
             finds will be noticed",
        );
        return true;
    }
    false
}

/// `whose` are the realm and the provider, whose policies say what may be skipped.
fn judge(
    what: &str,
    done: &Tried,
    whose: [&str; 2],
    policies: &BTreeMap<String, mas_trust::Policy>,
    report: &mut Report,
) {
    let (skipped, run) = (done.skipped.len(), done.tests.len());
    if !done.failed.is_empty() {
        report.fail(
            what,
            format!(
                "{} fail without any patch: {}. Until they pass here, no patch for this realm can",
                done.failed.len(),
                done.failed.join(", ")
            ),
        );
        return;
    }
    let strict = whose
        .into_iter()
        .filter_map(|r| Some((policies.get(r)?.non_vacuity.max_skipped, r)))
        .filter(|(most, _)| skipped > *most as usize)
        .min();
    match strict {
        Some((most, whose)) => report.fail(
            what,
            format!(
                "none fails, but {skipped} of {run} are skipped: {}. The policy of {whose} allows \
                 {most}, so no run of them counts. Either see that they run here, or let the \
                 owner of {whose} set max_skipped under [realms.policy] in the manifest and \
                 apply it",
                done.skipped.join(", ")
            ),
        ),
        None if skipped > 0 => report.ok(
            what,
            format!("{} run, none fails, {skipped} are skipped", run - skipped),
        ),
        None => report.ok(what, format!("{run} run, none fails")),
    }
}

/// Why it is not known what tests do, with what to do about it.
fn explained(e: &TrialError) -> String {
    let text = e.to_string();
    if !text.contains(NOT_DOWNLOADED) {
        return gist(&text);
    }
    // First comes what downloading said, and then what was missing for the build.
    let mut said = text.lines().skip(1);
    let why = said.find(|line| !line.starts_with(['#']) && !line.starts_with("go: downloading "));
    let why = why.unwrap_or("no reason given");
    format!("a module {NOT_DOWNLOADED}: {why}. {MODULES}")
}

/// The newest policy of each realm that has one.
async fn policies(
    p: &Participant,
    verifier: &Verifier,
) -> Result<BTreeMap<String, mas_trust::Policy>> {
    let template = Policy::template_in(&p.profile.space);
    let mut found = scan_pages(p.space(), &template, PAGE).await?.items;
    found.sort_by_key(|t| verifier.policy_version(&t.item.envelope, &t.realm, t.observed()));
    let mut newest = BTreeMap::new();
    for tuple in &found {
        let verified = tuple.verify(verifier).ok();
        if let Some(policy) = verified.as_ref().and_then(|v| v.get::<mas_trust::Policy>()) {
            newest.insert(tuple.realm.clone(), policy.clone());
        }
    }
    Ok(newest)
}

/// The first line of a message and the last, which with a Python traceback has the cause.
fn gist(message: &str) -> String {
    let mut lines = message.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or_default();
    lines
        .next_back()
        .map_or_else(|| first.to_owned(), |last| format!("{first} {last}"))
}
