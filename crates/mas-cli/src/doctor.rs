//! Checks a participant's setup before anything depends on it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use mas_github::RepositoryCheck;
use mas_go::{Answer, Go, COMPILES, FROM_PROVIDER, NOT_DOWNLOADED, NOT_IN_GO_MOD};
use mas_runner::{Trial, TrialConfig, TrialError, TrialRun, Tried};
use mas_trust::{Digest, KeyId, OnOff, Role, Verifier};
use mas_vocab::kinds::{Delegation, Policy, Realm};
use mas_vocab::{
    realm_by_owner, roles, scan_pages, takes_tickets, written_by_owner, BlobStore, Dependencies,
    Framework, Kind, Missing, TestFiles, Typed,
};
use serde::Serialize;

use crate::actors::{bridge_settings, WorkDir, API_BUDGET};
use crate::checkout::{about_missing, without_tests, Checkout};
use crate::participant::Participant;
use crate::process::{command, run};
use crate::profile::INSTEAD_OF;
use crate::rehearsal::{is_about_the_module, trial, ENVIRONMENT, LINES, SHORT};
use crate::setup::{is_loopback, test_files};
use crate::text::{beginning, block, ending, one_line};
use crate::tickets::APPLY;
use crate::{Error, Result};

/// Tuples read in one go.
const PAGE: usize = 1_000;
/// Longest time for a program to say its version, or for fetching one repository. Its tests
/// have longer.
const LIMIT: Duration = Duration::from_secs(60);

/// Most tests or files that are named in one line.
const NAMED: usize = 10;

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
    /// What a compiler or some tests have printed about it, of which this is the part that
    /// matters most.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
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
    /// Whether nothing has to be mended.
    pub fn is_healthy(&self) -> bool {
        self.checks.iter().all(|c| c.finding != Finding::Failed)
    }
}

/// What there is to say while the checks are being made.
#[derive(Debug, Clone, Copy)]
pub enum News<'a> {
    /// This check begins, and can take minutes.
    Begins(&'a str),
    /// This one is done.
    Done(&'a Check),
}

/// A report that is being written.
struct Desk<'a> {
    report: Report,
    tell: &'a mut dyn FnMut(News<'_>),
}

impl Desk<'_> {
    /// `output` is what was printed about it, if that is not empty.
    fn add(&mut self, what: &str, finding: Finding, detail: String, output: String) {
        let check = Check {
            what: what.into(),
            finding,
            // Some of it comes from the hub or a program.
            detail: one_line(&detail),
            output: (!output.is_empty()).then(|| block(&output)),
        };
        (self.tell)(News::Done(&check));
        self.report.checks.push(check);
    }

    fn begins(&mut self, what: &str) {
        (self.tell)(News::Begins(what));
    }

    fn ok(&mut self, what: &str, detail: impl Into<String>) {
        self.add(what, Finding::Ok, detail.into(), String::new());
    }

    fn warn(&mut self, what: &str, detail: impl Into<String>) {
        self.add(what, Finding::Warning, detail.into(), String::new());
    }

    fn fail(&mut self, what: &str, detail: impl Into<String>) {
        self.fail_with(what, detail, String::new());
    }

    fn fail_with(&mut self, what: &str, detail: impl Into<String>, output: String) {
        self.add(what, Finding::Failed, detail.into(), output);
    }
}

/// Checks everything the participant needs. Changes nothing, runs no model and does not look
/// at anybody's login. Goes on after a failed check as far as that makes sense. `tell` hears of
/// each check at once: with large repositories, the last ones can take many minutes.
pub async fn examine(p: &Participant, agent: &Agent, tell: &mut dyn FnMut(News<'_>)) -> Report {
    let mut report = Desk {
        report: Report::default(),
        tell,
    };
    let accepted_as = hub(p, &mut report).await;
    let accepted = accepted_as.is_some();
    // Without the hub, the name still tells what the machine has to have.
    let role = accepted_as.unwrap_or_else(|| {
        let name = p.profile.principal.as_str();
        let known = [
            ("runner", roles::RUNNER),
            ("bridge", roles::BRIDGE),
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
    if role == roles::BRIDGE {
        github(p, &mut report).await;
    }
    if let Some(verifier) = verifier {
        if let Err(e) = tickets(p, &role, &verifier, &mut report).await {
            report.fail("tickets", e.to_string());
        }
        if let Err(e) = repositories(p, &role, agent, &verifier, &mut report).await {
            report.fail("repositories", e.to_string());
        }
    }
    report.report
}

/// The caller's role, if the hub accepts it.
async fn hub(p: &Participant, report: &mut Desk<'_>) -> Option<String> {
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
fn key_file(p: &Participant, role: &str, report: &mut Desk<'_>) -> Option<(Role, KeyId)> {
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
async fn trust(p: &Participant, report: &mut Desk<'_>) -> Option<Verifier> {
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
fn listed(p: &Participant, verifier: &Verifier, role: Role, id: &KeyId, report: &mut Desk<'_>) {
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

async fn blobs(p: &Participant, report: &mut Desk<'_>) {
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

async fn git(role: &str, report: &mut Desk<'_>) {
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

/// What tests with a framework need to run at all. The answer says whether it is there.
async fn language(
    p: &Participant,
    role: &str,
    agent: &Agent,
    framework: Framework,
    report: &mut Desk<'_>,
) -> bool {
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
            let found = found.map(|go| {
                let found = format!("{}, {}", go.version(), go.program().display());
                match role {
                    roles::AGENT => format!(
                        "{found}. No tests were run with it. What they need besides, such as \
                         KUBEBUILDER_ASSETS, takes test_env in the table [worker] of the profile"
                    ),
                    _ => found,
                }
            });
            ("go", found.map_err(|e| Error::new(e.to_string())))
        }
    };
    let is_there = found.is_ok();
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
    is_there
}

/// Warns if tests in Go cannot listen on a socket for no other reason than where they are run.
fn long_paths(p: &Participant, role: &str, report: &mut Desk<'_>) {
    let (dir, table, who) = match role {
        roles::AGENT => (&p.profile.worker.work_dir, "worker", "your agent"),
        roles::OWNER => (&p.profile.runner.work_dir, "runner", "mas kit publish"),
        _ => (&p.profile.runner.work_dir, "runner", "the runner"),
    };
    let dir = dir.clone().unwrap_or_else(std::env::temp_dir);
    if WorkDir::length_below(&dir) > SHORT {
        report.warn(
            "work directory",
            format!(
                "{} is a long path. Tests in Go that listen on a socket in a directory of their \
                 own, as t.TempDir() makes it, may fail for that reason alone when {who} runs them. A \
                 short one, such as /srv/mas, can be given as work_dir in the table [{table}] of the \
                 profile",
                dir.display()
            ),
        );
    }
}

async fn look_for_agent(p: &Participant, agent: &Agent, report: &mut Desk<'_>) {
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

/// Whether the bridge could work with its token and settings.
async fn github(p: &Participant, report: &mut Desk<'_>) {
    let (config, token) = match bridge_settings(p) {
        Ok(settings) => settings,
        Err(e) => return report.fail("GitHub", e.to_string()),
    };
    let api = &config.api;
    let checked = tokio::time::timeout(LIMIT, mas_github::check(&token, &config)).await;
    let found = match checked {
        Ok(Ok(found)) => found,
        Ok(Err(e)) => return report.fail("GitHub", format!("{api}: {e}")),
        Err(_) => {
            let seconds = LIMIT.as_secs();
            return report.fail("GitHub", format!("{api} did not answer within {seconds} s"));
        }
    };
    let account = &found.account;
    report.ok(
        "GitHub",
        format!("{api} accepts the token. The comments will be from {account}"),
    );
    for repository in &found.repositories {
        let RepositoryCheck {
            repository: name,
            realm,
            ..
        } = repository;
        let what = format!("issues of {name}");
        if let Some(why) = &repository.problem {
            report.fail(&what, format!("{why}. It has the tickets of realm {realm}"));
            continue;
        }
        let mut detail = format!("can be read, for realm {realm}");
        if repository.may_write_issues != Some(true) {
            detail.push_str(
                ". GitHub does not say whether this token may write there; the first comment will \
                 show it",
            );
        }
        if let Some(now) = repository.full_name.as_ref().filter(|now| *now != name) {
            detail.push_str(&format!(". It is called {now} now, which does no harm"));
        }
        report.ok(&what, detail);
        let labels = [
            (repository.label, &config.label, "worked on"),
            (repository.answer_label, &config.answer_label, "answered"),
        ];
        for (_, label, what_for) in labels.into_iter().filter(|(exists, ..)| !exists) {
            report.warn(
                &format!("labels of {name}"),
                format!(
                    "there is no label {label} yet. Create it there: an issue that gets it is \
                     {what_for}"
                ),
            );
        }
    }
}

/// Warns of realms whose policy lets nothing through that is done for tickets.
async fn tickets(
    p: &Participant,
    role: &str,
    verifier: &Verifier,
    report: &mut Desk<'_>,
) -> Result<()> {
    let everywhere = [roles::RUNNER, roles::FLOW].contains(&role);
    for (realm, policy) in policies(p, verifier).await? {
        if !everywhere && !p.profile.realms.contains(&realm) {
            continue;
        }
        if let Err(why) = takes_tickets(&policy) {
            report.warn(
                &format!("tickets for {realm}"),
                format!("nothing can be merged for them: {why}. If its owner wants them, {APPLY}"),
            );
        }
    }
    Ok(())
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
    report: &mut Desk<'_>,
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
        if wanted.is_empty() {
            if let Some(why) = nothing_to_do(p, verifier).await? {
                report.fail("repositories", why);
            }
            return Ok(());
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
    // Without what they need there is nothing to add about any tests.
    let mut missing = BTreeSet::new();
    if role != roles::MERGE_ACTOR {
        let named = |realm| Framework::named(&realm_by_owner(verifier, &all, realm)?.framework);
        let frameworks: BTreeSet<Framework> = wanted.iter().filter_map(|r| named(r)).collect();
        for framework in frameworks {
            if !language(p, role, agent, framework, report).await {
                missing.insert(framework);
            }
            if framework == Framework::GoTest {
                long_paths(p, role, report);
            }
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
        if let Some((why, hint)) = without_tests(&tests, &checkout) {
            report.fail(&what, format!("{url}: {why} at the head of {branch}{hint}"));
            continue;
        }
        let mut detail = format!("{url} fetched, {branch} at {}", checkout.head);
        if role == roles::MERGE_ACTOR {
            detail.push_str(". Whether you may push was not tried");
        }
        let missing = &checkout.missing;
        // Many repositories have some, and it is no trouble unless tests need what is in there.
        if !missing.submodules.is_empty() {
            let submodules = named(&missing.submodules);
            detail.push_str(&format!(". Empty, since they are submodules: {submodules}"));
        }
        report.ok(&what, detail);
        let links = Missing {
            links: missing.links.clone(),
            ..Missing::default()
        };
        if let Some(why) = about_missing(&links) {
            report.warn(&format!("links of {realm}"), why);
        }
        let fetched = Fetched {
            realm: tuple,
            tests,
            checkout,
        };
        checkouts.insert(realm, fetched);
    }
    if role == roles::RUNNER {
        checkouts.retain(|_, fetched| !missing.contains(&fetched.tests.framework()));
        run_tests(p, verifier, &checkouts, report).await?;
    }
    Ok(())
}

/// Runs the tests of every realm, as they are now: with each provider of a contract that it uses,
/// and by themselves, as for tickets. If they cannot run here, or fail without any patch, no patch
/// for the realm can be judged.
async fn run_tests(
    p: &Participant,
    verifier: &Verifier,
    checkouts: &BTreeMap<String, Fetched<'_>>,
    report: &mut Desk<'_>,
) -> Result<()> {
    let name = &p.profile.space;
    let dependencies = Dependencies::read(p.space(), name, verifier, None).await?;
    let limit = p.profile.runner.run_timeout.map(Duration::from);
    let mut runs = Runs {
        checkouts,
        // That of a provider also judges the tests of its consumers, when the old behaviour is
        // removed.
        policies: policies(p, verifier).await?,
        limit: limit.unwrap_or(TrialConfig::default().run_timeout),
        trial: trial(&p.profile.runner)?,
        looked_into: BTreeSet::new(),
        repositories: BTreeSet::new(),
    };
    let (mut alone, mut consumers) = (BTreeSet::new(), BTreeSet::new());
    for (provider, provided) in checkouts {
        for contract in &provided.realm.provides {
            let of_contract = dependencies.in_force.iter();
            let of_contract = of_contract.filter(|d| d.contract == *contract);
            let of_contract = of_contract
                .map(|d| d.realm.as_str())
                .filter(|c| c != provider);
            for realm in std::iter::once(provider.as_str()).chain(of_contract) {
                let what = format!("tests of {realm} with {contract}");
                runs.run(&what, realm, provider, report).await;
                match realm == provider {
                    true => alone.insert(realm),
                    false => consumers.insert(realm),
                };
            }
        }
    }
    for realm in checkouts.keys().filter(|r| !alone.contains(r.as_str())) {
        if consumers.contains(realm.as_str()) {
            let takes = |policy| takes_tickets(policy).is_ok();
            if runs.policies.get(realm).is_some_and(takes) {
                runs.without_provider(realm, report).await;
            }
            continue;
        }
        let what = format!("tests of {realm}");
        runs.run(&what, realm, realm, report).await;
    }
    Ok(())
}

/// What the runs of all realms' tests have in common.
struct Runs<'a> {
    checkouts: &'a BTreeMap<String, Fetched<'a>>,
    policies: BTreeMap<String, mas_trust::Policy>,
    limit: Duration,
    trial: Trial,
    /// Realms and repositories in Go of which it is known what nobody runs there.
    looked_into: BTreeSet<String>,
    repositories: BTreeSet<String>,
}

impl Runs<'_> {
    /// Runs the tests of a realm with the checkout of `provider`, which can be the realm itself.
    async fn run(&mut self, what: &str, realm: &str, provider: &str, report: &mut Desk<'_>) {
        let checkouts = self.checkouts;
        let (Some(fetched), Some(provided)) = (checkouts.get(realm), checkouts.get(provider))
        else {
            return;
        };
        let framework = fetched.tests.framework();
        report.begins(what);
        let begun = report.report.checks.len();
        match self.trial.run(&own_tests(fetched, provided)).await {
            Ok(done) => {
                for note in &done.notes {
                    report.ok("settings of Go", note);
                }
                let whose = [realm, provider];
                judge(what, &done, whose, framework, &self.policies, report);
                if near(done.took, self.limit) {
                    report.warn(what, too_slow(done.took, self.limit));
                }
                // Whoever cannot tell what the tests are knows nothing of the rest either.
                if framework == Framework::GoTest && !done.tests_unknown {
                    if self.looked_into.insert(realm.to_owned()) {
                        let url = &fetched.realm.repo_url;
                        let same = checkouts.values().filter(|f| f.realm.repo_url == *url);
                        let same: Vec<&str> = match self.repositories.insert(url.to_string()) {
                            true => same.map(|f| f.realm.test_dir.as_str()).collect(),
                            false => Vec::new(),
                        };
                        not_run(realm, &done, &same, report);
                    }
                    let provider_in_go = provided.tests.framework() == framework;
                    if realm != provider && provider_in_go {
                        of_the_provider(realm, provider, &done, report);
                    }
                }
            }
            Err(e) => {
                let (why, output) = explained(&e, framework);
                report.fail_with(what, why, output);
            }
        }
        let mut now = report.report.checks[begun..].iter();
        if now.any(|check| check.finding == Finding::Failed) {
            let submodules = Missing {
                submodules: fetched.checkout.missing.submodules.clone(),
                ..Missing::default()
            };
            if let Some(why) = about_missing(&submodules) {
                report.warn(&format!("submodules of {realm}"), why);
            }
        }
    }

    /// Runs the tests of a consumer as for a ticket, when no provider is there. Changes of the
    /// contract do not need that to work.
    async fn without_provider(&self, realm: &str, report: &mut Desk<'_>) {
        let Some(fetched) = self.checkouts.get(realm) else {
            return;
        };
        let what = format!("tests of {realm} for tickets");
        report.begins(&what);
        let (why, output) = match self.trial.run(&own_tests(fetched, fetched)).await {
            Ok(done) if done.failed.is_empty() && done.broken.is_none() => {
                let run = done.tests.len();
                return report.ok(&what, format!("{run} run without a provider, none fails"));
            }
            Ok(done) => {
                let why = match &done.broken {
                    Some(messages) => format!("nothing can be built: {}", first_of(messages)),
                    None => format!("{} fail: {}", done.failed.len(), named(&done.failed)),
                };
                let output = done.reasons.first().map_or(&done.log, |r| &r.text);
                (why, ending(output, LINES))
            }
            Err(e) => explained(&e, fetched.tests.framework()),
        };
        report.add(
            &what,
            Finding::Warning,
            format!(
                "work for tickets has no provider beside it, and without one {why}. Until its tests \
                 do without, tickets for this realm get nowhere. Changes of contracts are not \
                 affected"
            ),
            output,
        );
    }
}

/// A run of the tests that a realm has.
fn own_tests<'a>(fetched: &'a Fetched<'_>, provided: &'a Fetched<'_>) -> TrialRun<'a> {
    TrialRun {
        tests: &fetched.tests,
        go: &fetched.realm.go,
        kit: None,
        checkout: fetched.checkout.root(),
        provider: provided.checkout.root(),
        old_path: OnOff::On,
    }
}

/// Whether a run could well take longer than it may the next time.
fn near(took: Duration, limit: Duration) -> bool {
    took * 3 > limit * 2
}

fn too_slow(took: Duration, limit: Duration) -> String {
    format!(
        "they took {} s, and a run may take {} s. One that takes longer is cut off and shows \
         nothing: raise run_timeout in the table [runner] of the profile",
        took.as_secs(),
        limit.as_secs()
    )
}

/// Warns of files with tests that nobody looks at. `of_repository` has the directories of the
/// realms in the same repository, or is empty if somebody has said this for another of them.
fn not_run(realm: &str, done: &Tried, of_repository: &[&str], report: &mut Desk<'_>) {
    let mut nested = done.nested.clone();
    nested.retain(|dir| !of_repository.is_empty() && !of_repository.contains(&dir.as_str()));
    if !nested.is_empty() {
        report.warn(
            &format!("other modules of {realm}"),
            format!(
                "there are tests in {}, with a go.mod of its own. They are neither compiled nor \
                 run, so nobody will notice what a change breaks there. Tests that are to count \
                 need a realm of their own in the manifest, whose test_dir is that directory",
                named(&nested)
            ),
        );
    }
    if !done.ignored.is_empty() {
        report.warn(
            &format!("files of {realm}"),
            format!(
                "build constraints leave out {}. The tests in there are neither compiled nor run, \
                 so nobody will notice what a change breaks in them. A build tag that every build \
                 should have belongs into the manifest: go = {{ build_tags = [\"TAG\"] }} for this \
                 realm",
                named(&done.ignored)
            ),
        );
    }
}

/// What to do about modules that could not be downloaded, after what was said of them.
fn about_downloads(messages: &str) -> String {
    let hint = match about_go_work(messages) {
        // No access to a host helps, as nobody publishes that module.
        Some(hint) => format!("{hint}. If it is another module: "),
        None => String::new(),
    };
    format!(
        "{hint}Modules are downloaded by the user who runs this. A private one takes GOPRIVATE, from \
         the environment or from go_env in the table [runner] of the profile, and access to its host \
         by ~/.netrc or by ssh. For ssh, ~/.gitconfig has to have {INSTEAD_OF} too, since Go knows \
         the https address only"
    )
}

/// What the adapter says if something is only there with a go.work, without the full stop.
fn about_go_work(messages: &str) -> Option<&str> {
    let mut lines = messages.lines();
    let hint = lines.find(|line| line.starts_with(NO_GO_WORK))?;
    Some(hint.trim_end_matches('.'))
}

/// Warns if a consumer in Go has less to do with its provider than one might think.
fn of_the_provider(realm: &str, provider: &str, done: &Tried, report: &mut Desk<'_>) {
    let go_mod = format!("go.mod of {realm}");
    if !done
        .tests
        .iter()
        .any(|test| test.starts_with(FROM_PROVIDER))
    {
        report.warn(
            &go_mod,
            format!(
                "it requires no module of {provider}, so its tests get nothing from there but \
                 MAS_FIXTURE_DIR. If none of them uses that, they cannot tell the old behaviour \
                 from the new, and no patch for {realm} will be merged. Have a test import a package \
                 of {provider}, or start the provider from that directory"
            ),
        );
        return;
    }
    if done.reaches_provider == Some(false) {
        report.warn(
            &format!("tests of {realm}"),
            format!(
                "no package with tests uses {provider}. Of what a change of the contract breaks, \
                 only what does not compile will be noticed, and a patch counts as proven as soon as \
                 it compiles. A test of the code that uses {provider} would tell more"
            ),
        );
    }
    let Some(alone) = &done.alone else { return };
    let first = first_of(&alone.text);
    let modules: Vec<String> = done.missing.iter().map(ToString::to_string).collect();
    let (finding, why) = match alone.answer {
        Answer::Yes if alone.vendor_differs => {
            report.warn(
                &go_mod,
                "vendor/ is not known to be what \"go mod vendor\" makes of it, so nobody will \
                 notice if a patch forgets to renew that. See whether that command changes anything",
            );
            return;
        }
        Answer::Yes if alone.text.is_empty() => return,
        Answer::Yes => (
            "this builds, but nobody can tell here whether its tests do",
            first.to_owned(),
        ),
        Answer::No => ("this does not build", first.to_owned()),
        Answer::Unknown => (
            "nobody can tell here whether this builds",
            match alone.text.contains(NOT_DOWNLOADED) {
                true if modules.is_empty() => {
                    format!(
                        "a module {NOT_DOWNLOADED}. {}",
                        about_downloads(&alone.text)
                    )
                }
                true => format!("{}. {}", named(&modules), about_downloads(&alone.text)),
                false => first.to_owned(),
            },
        ),
    };
    report.add(
        &go_mod,
        Finding::Warning,
        format!(
            "with the version of the provider that go.mod names, instead of its checkout, \
             {finding}, so nobody will notice if a patch forgets to raise that version: {why}"
        ),
        match alone.text.lines().count() {
            0 | 1 => String::new(),
            _ => beginning(&alone.text, LINES),
        },
    );
}

/// Says what tests did without any patch. `whose` are the realm and the provider, whose policies
/// say what may be skipped.
fn judge(
    what: &str,
    done: &Tried,
    whose: [&str; 2],
    framework: Framework,
    policies: &BTreeMap<String, mas_trust::Policy>,
    report: &mut Desk<'_>,
) {
    let of_people = |tests: &[String]| -> Vec<String> {
        let own = tests.iter().filter(|test| !is_about_the_module(test));
        own.cloned().collect()
    };
    let (failed, run) = (of_people(&done.failed), of_people(&done.tests).len());
    if let Some(messages) = &done.broken {
        let how = match done.failed.iter().any(|test| test == COMPILES) {
            _ if done.tests_unknown => "it cannot be built",
            true => "it does not compile",
            false => "its tests do not compile, or go vet objects,",
        };
        let count = match failed.len() {
            0 => String::new(),
            n => format!(", so {n} of {run} tests cannot run or fail"),
        };
        let hint = match about_go_work(messages) {
            Some(hint) => format!(". {hint}"),
            None if GO_MOD_LACKS.iter().any(|text| messages.contains(text)) => {
                ". Perhaps \"go mod tidy\" mends it".into()
            }
            None => String::new(),
        };
        let first = first_of(messages);
        let whose = match done.broken_alone {
            Some(Answer::Yes) => format!(
                ". With the version of {} that its own go.mod names everything is in order, so \
                 something that {0} has merged since breaks it",
                whose[1]
            ),
            _ => String::new(),
        };
        report.fail_with(
            what,
            format!(
                "{how} without any patch{count}: {first}{hint}{whose}. Until that is mended, no \
                 patch for this realm can pass"
            ),
            match messages.lines().count() {
                0 | 1 => String::new(),
                _ => beginning(messages, LINES),
            },
        );
        return;
    }
    // Nobody has written the others, but they count as well.
    let failed = match failed.is_empty() {
        true => done.failed.clone(),
        false => failed,
    };
    if run == 0 && failed.is_empty() {
        report.warn(
            what,
            "it compiles, but there are no tests. Of what a patch breaks, only what the compiler \
             finds will be noticed",
        );
        return;
    }
    if !failed.is_empty() {
        // That of the first is most likely what the others fail for, too.
        let output = done.reasons.first().map_or(&done.log, |r| &r.text);
        let output = ending(output, LINES);
        let mut hint = ENVIRONMENT.to_owned();
        if NO_ENVTEST
            .iter()
            .any(|text| output.contains(text) || done.log.contains(text))
        {
            hint.push_str(
                ". The programs of envtest are missing: KUBEBUILDER_ASSETS in test_env has to be \
                 their directory",
            );
        }
        if framework == Framework::GoTest {
            hint.push_str(
                ". Packages whose tests can only be run elsewhere, such as in a cluster, can be left \
                 out: go = { skip_packages = [\"./test/e2e/...\"] } for this realm in the manifest",
            );
        }
        report.fail_with(
            what,
            format!(
                "{} fail without any patch: {}. Until they pass here, no patch for this realm can. \
                 {hint}",
                failed.len(),
                named(&failed)
            ),
            output,
        );
        return;
    }
    let skipped = done.skipped.len();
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
                named(&done.skipped)
            ),
        ),
        None if skipped > 0 => report.ok(
            what,
            format!("{} run, none fails, {skipped} are skipped", run - skipped),
        ),
        None => report.ok(what, format!("{run} run, none fails")),
    }
}

/// The first line of what a compiler says. The go command adds a remedy, which takes others.
fn first_of(messages: &str) -> &str {
    let first = messages.lines().next().unwrap_or_default();
    let cut = first.strip_suffix("; to add it:");
    cut.or(first.strip_suffix("; to add:")).unwrap_or(first)
}

/// What the go command says if go.mod or go.sum is not up to date.
const GO_MOD_LACKS: [&str; 4] = [
    NOT_IN_GO_MOD,
    "no required module provides package ",
    "missing go.sum entry",
    "updates to go.mod needed",
];

/// How the adapter begins what it says if something is only there with a go.work.
const NO_GO_WORK: &str = "go.work is not used here";

/// What envtest says if it does not find etcd and the API server.
const NO_ENVTEST: [&str; 2] = ["kubebuilder/bin", "unable to start control plane"];

/// The first of some names, and how many there are besides.
fn named(names: &[String]) -> String {
    let (shown, others) = names.split_at(names.len().min(NAMED));
    match others.len() {
        0 => shown.join(", "),
        n => format!("{} and {n} more", shown.join(", ")),
    }
}

/// Why it is not known what tests do, with what to do about it, and what they have printed.
fn explained(e: &TrialError, framework: Framework) -> (String, String) {
    let go = framework == Framework::GoTest;
    match e {
        TrialError::TooLong {
            step,
            limit,
            setting,
            output,
        } => (
            format!(
                "{step} was not done within {} s, which is what {setting} in the table [runner] of \
                 the profile allows",
                limit.as_secs()
            ),
            output.clone(),
        ),
        TrialError::Incomplete(output) if go && output.contains(NOT_DOWNLOADED) => {
            // First comes what downloading said, and then what was missing for the build.
            let why = output
                .lines()
                .find(|line| !line.starts_with("go: downloading "));
            let why = why.unwrap_or("no reason given");
            let why = format!(
                "a module {NOT_DOWNLOADED}: {why}. {}",
                about_downloads(output)
            );
            (why, String::new())
        }
        // The adapter's last word is why it gives up.
        TrialError::Incomplete(output) if go => (
            format!(
                "they cannot be run here: {}",
                output.lines().next_back().unwrap_or_default()
            ),
            match output.lines().count() {
                0 | 1 => String::new(),
                _ => output.clone(),
            },
        ),
        TrialError::NotImportable { output, .. }
        | TrialError::Incomplete(output)
        | TrialError::NotCounted { output, .. } => (gist(&e.to_string()), output.clone()),
        TrialError::NotRun(_) | TrialError::NoTests => (gist(&e.to_string()), String::new()),
    }
}

/// Why the worker of this person finds nothing to do, if that is so: it looks into no realm whose
/// policy accepts the person, and nobody has delegated anything.
pub(crate) async fn nothing_to_do(p: &Participant, verifier: &Verifier) -> Result<Option<String>> {
    let person = p.person()?;
    let delegated = Delegation::template_in(&p.profile.space).grantee(person);
    let delegated = scan_pages(p.space(), &delegated, PAGE).await?.items;
    let mut delegated = delegated.iter();
    if delegated
        .any(|d| written_by_owner(verifier, &d.envelope, &d.realm) && d.verify(verifier).is_ok())
    {
        return Ok(None);
    }
    let policies = policies(p, verifier).await?;
    // One without a policy has not been published yet.
    let may = |realm: &String| {
        let policy = policies.get(realm);
        policy.map_or(true, |p| p.patch_from.iter().any(|name| name == person))
    };
    if p.profile.realms.iter().any(may) {
        return Ok(None);
    }
    let open: Vec<String> = policies.keys().filter(|r| may(r)).cloned().collect();
    Ok(Some(if open.is_empty() {
        format!(
            "no repository has {person} in patch_from, so your worker finds nothing to do. An \
             owner enters {person} there in space.toml; then mas reissue, which makes a new \
             agent.toml for you, and mas apply"
        )
    } else {
        format!(
            "your profile names no realm that accepts patches of {person}, so your worker finds \
             nothing to do. These do: {}. Add them to realms in your profile, or take the \
             agent.toml that mas reissue has made last",
            named(&open)
        )
    }))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_that_nearly_takes_too_long_is_pointed_out() {
        let limit = Duration::from_secs(300);
        assert!(!near(Duration::from_secs(200), limit));
        assert!(near(Duration::from_secs(201), limit));
        let says = "they took 201 s, and a run may take 300 s. One that takes longer is cut off";
        assert!(too_slow(Duration::from_secs(201), limit).starts_with(says));
    }

    #[test]
    fn long_lists_and_messages_are_cut() {
        let names: Vec<String> = (0..12).map(|n| n.to_string()).collect();
        assert_eq!(named(&names[..2]), "0, 1");
        assert_eq!(named(&names), "0, 1, 2, 3, 4, 5, 6, 7, 8, 9 and 2 more");
        let first = "a.go:1:8: no required module provides package b";
        for messages in [first.into(), format!("{first}; to add it:\n\tgo get b")] {
            assert_eq!(first_of(&messages), first);
        }
    }
}
