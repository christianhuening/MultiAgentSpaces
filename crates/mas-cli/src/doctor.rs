//! Checks a participant's setup before anything depends on it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mas_trust::{Digest, KeyId, Role, Verifier};
use mas_vocab::kinds::{Delegation, Policy, Realm};
use mas_vocab::{
    realm_by_owner, roles, scan_pages, written_by_owner, BlobStore, Dependencies, Kind, Typed,
};
use serde::Serialize;

use crate::actors::API_BUDGET;
use crate::checkout::Checkout;
use crate::participant::Participant;
use crate::process::{command, run};
use crate::rehearsal::own_tests;
use crate::setup::{check_framework, is_loopback};
use crate::text::one_line;
use crate::{Error, Result};

/// Tuples read in one go.
const PAGE: usize = 1_000;
/// Longest time for a program to say its version, or for one repository.
const LIMIT: Duration = Duration::from_secs(60);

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
    programs(p, &role, &mut report).await;
    if role == roles::AGENT {
        look_for_agent(p, agent, &mut report).await;
    }
    if let Some(verifier) = verifier {
        if let Err(e) = repositories(p, &role, &verifier, &mut report).await {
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

async fn programs(p: &Participant, role: &str, report: &mut Report) {
    let works_with_git = [
        roles::RUNNER,
        roles::MERGE_ACTOR,
        roles::OWNER,
        roles::AGENT,
    ];
    if works_with_git.contains(&role) {
        match version(Path::new("git")).await {
            Ok(v) => report.ok("git", v),
            Err(e) => report.fail("git", e.to_string()),
        }
    }
    let python = match (&p.profile.runner.python, role) {
        (Some(python), roles::RUNNER) => python.clone(),
        _ => "python3".into(),
    };
    match (role, version(&python).await) {
        (roles::RUNNER | roles::OWNER | roles::AGENT, Ok(v)) => report.ok("python", v),
        (roles::RUNNER, Err(e)) => report.fail("python", e.to_string()),
        (roles::OWNER, Err(e)) => report.warn(
            "python",
            format!("{e}. You need it to publish test kits (mas kit publish)"),
        ),
        (roles::AGENT, Err(e)) => report.warn(
            "python",
            format!("{e}. Your agent cannot run the tests before it offers a patch"),
        ),
        _ => {}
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

async fn repositories(
    p: &Participant,
    role: &str,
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
        wanted.extend(all.iter().filter(provides).map(|r| r.realm.clone()));
    }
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
        if let Err(why) = check_framework(&tuple.framework) {
            report.fail(&what, why);
            continue;
        }
        let looked = tokio::time::timeout(LIMIT, fetched(tuple)).await;
        match looked.unwrap_or_else(|_| {
            Err(Error::new(format!(
                "no answer within {} s",
                LIMIT.as_secs()
            )))
        }) {
            Ok(checkout) => {
                let (url, branch, head) = (&tuple.repo_url, &tuple.branch, &checkout.head);
                let mut detail = format!("{url} fetched, {branch} at {head}");
                if role == roles::MERGE_ACTOR {
                    detail.push_str(". Whether you may push was not tried");
                }
                report.ok(&what, detail);
                checkouts.insert(realm, (tuple, checkout));
            }
            Err(e) => report.fail(
                &what,
                format!(
                    "{}: {e}. git runs without your configuration and credential helpers; what \
                     it uses is ~/.ssh and the ssh agent, or ~/.netrc",
                    tuple.repo_url
                ),
            ),
        }
    }
    if role == roles::RUNNER {
        tests(p, verifier, &checkouts, report).await?;
    }
    Ok(())
}

async fn fetched(realm: &Realm) -> Result<Checkout> {
    let checkout = Checkout::of(&realm.repo_url, &realm.branch).await?;
    if !checkout.root().join(realm.test_dir.as_str()).is_dir() {
        return Err(Error::new(format!(
            "there is no test directory {} at the head of {}",
            realm.test_dir, realm.branch
        )));
    }
    Ok(checkout)
}

/// Runs the tests of every realm that has to do with a contract, as they are now. If they
/// cannot run here, or fail without any patch, no patch for the realm can be judged.
async fn tests(
    p: &Participant,
    verifier: &Verifier,
    checkouts: &BTreeMap<String, (&Typed<Realm>, Checkout)>,
    report: &mut Report,
) -> Result<()> {
    let python = p.profile.runner.python.as_deref();
    let python = python.unwrap_or(Path::new("python3"));
    let name = &p.profile.space;
    let dependencies = Dependencies::read(p.space(), name, verifier, None).await?;
    // That of a provider also judges the tests of its consumers, when the old behaviour is
    // removed.
    let policies = policies(p, verifier).await?;
    for (provider, (tuple, provided)) in checkouts {
        for contract in &tuple.provides {
            let consumers = dependencies.in_force.iter();
            let consumers = consumers.filter(|d| d.contract == *contract);
            let consumers = consumers
                .map(|d| d.realm.as_str())
                .filter(|c| c != provider);
            for realm in std::iter::once(provider.as_str()).chain(consumers) {
                let Some((tuple, checkout)) = checkouts.get(realm) else {
                    continue;
                };
                let what = format!("tests of {realm} with {contract}");
                let (root, dir) = (checkout.root(), &tuple.test_dir);
                match own_tests(python, root, dir, provided.root()).await {
                    Ok(done) if done.failed.is_empty() => {
                        let (skipped, run) = (done.skipped.len(), done.tests.len());
                        let strict = [realm, provider.as_str()]
                            .into_iter()
                            .filter_map(|r| Some((policies.get(r)?.non_vacuity.max_skipped, r)))
                            .filter(|(most, _)| skipped > *most as usize)
                            .min();
                        match strict {
                            Some((most, whose)) => report.fail(
                                &what,
                                format!(
                                    "none fails, but {skipped} of {run} are skipped: {}. The \
                                     policy of {whose} allows {most}, so no run of them counts. \
                                     Either see that they run here, or let the owner of {whose} \
                                     set max_skipped under [realms.policy] in the manifest and \
                                     apply it",
                                    done.skipped.join(", ")
                                ),
                            ),
                            None if skipped > 0 => report.ok(
                                &what,
                                format!("{} run, none fails, {skipped} are skipped", run - skipped),
                            ),
                            None => report.ok(&what, format!("{run} run, none fails")),
                        }
                    }
                    Ok(done) => report.fail(
                        &what,
                        format!(
                            "{} fail without any patch: {}. Until they pass here, no patch for \
                             this realm can",
                            done.failed.len(),
                            done.failed.join(", ")
                        ),
                    ),
                    Err(e) => report.fail(&what, gist(&e.to_string())),
                }
            }
        }
    }
    Ok(())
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
