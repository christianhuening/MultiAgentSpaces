//! Sets up a group for the story of a ticket, in the way that people do it: with a manifest and
//! "mas init", and then "mas serve" and "mas apply".

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use mas_demo::Language;
use mas_vocab::{BranchName, Git};
use serde::Serialize;

use super::stage::{args, Files, Mas, Stage};
use super::Setting;
use crate::files::{create_private, create_private_dir};
use crate::profile::{MergeTuning, RunnerTuning, WorkerTuning};
use crate::setup::Identity;
use crate::{Error, Result};

/// Where the shop is, on GitHub and as a realm.
pub(super) const SHOP: Repository = Repository {
    realm: "shop",
    owner: "ann",
    github: "acme/shop",
};
/// Where the prices are.
pub(super) const PRICING: Repository = Repository {
    realm: "pricing",
    owner: "ben",
    github: "acme/pricing",
};
pub(super) const REPOSITORIES: [Repository; 2] = [SHOP, PRICING];
/// Has no repository, but may work on the prices.
pub(super) const GUEST: &str = "cleo";
/// Label for issues that agents are to work on.
pub(super) const LABEL: &str = "mas";

const MANIFEST: &str = "space.toml";
const SETUP: &str = "setup";

pub(super) struct Repository {
    pub(super) realm: &'static str,
    pub(super) owner: &'static str,
    pub(super) github: &'static str,
}

/// The commands that have set up the group, in order, and what each is for. They are relative to
/// the directory of the demo.
pub(super) const COMMANDS: [(&str, &str); 3] = [
    (
        "mas init space.toml --out setup",
        "makes keys, tokens and profiles",
    ),
    (
        "mas serve --config setup/hub/server.toml",
        "runs the hub, which has the space",
    ),
    (
        "mas apply space.toml --dir setup",
        "publishes the repositories and their policies",
    ),
];

/// A text as a value in TOML.
fn quoted(text: impl ToString) -> String {
    toml::Value::String(text.to_string()).to_string()
}

/// What the operator of the space writes by hand. `api` is where GitHub is.
fn manifest(setting: &Setting, dir: &Path, api: &str) -> Result<String> {
    let mut text = format!(
        "# The group of the demo. A real one has this in a file of its own as well.
space_id = \"acme-dev\"
trust_domain = \"acme\"
people = [{{ name = {} }}, {{ name = {} }}, {{ name = {} }}]

[hub]
url = {}
listen = {}

[github]
label = {}
# The simulated one. Without this line it is the real one.
api = {}
poll = \"500ms\"
",
        quoted(SHOP.owner),
        quoted(PRICING.owner),
        quoted(GUEST),
        quoted(format!("http://{}", setting.listen)),
        quoted(setting.listen),
        quoted(LABEL),
        quoted(api),
    );
    for repository in REPOSITORIES {
        let repo = dir.join("git").join(format!("{}.git", repository.realm));
        let repo = repo
            .to_str()
            .ok_or_else(|| Error::new(format!("{} is not UTF-8", repo.display())))?;
        text += &format!(
            "
[[realms]]
name = {}
owner = {}
repo = {}
github = {}
framework = {}
",
            quoted(repository.realm),
            quoted(repository.owner),
            quoted(repo),
            quoted(repository.github),
            quoted(setting.code.language().framework().name()),
        );
    }
    // The last realm is that of the prices.
    text += &format!("[realms.policy]\npatch_from = [{}]\n", quoted(GUEST));
    Ok(text)
}

/// Everybody who takes part.
fn everybody() -> Vec<Identity> {
    let mut all = vec![
        Identity::Admin,
        Identity::Flow,
        Identity::Runner,
        Identity::Bridge,
        Identity::Agent(GUEST.into()),
    ];
    for Repository { realm, owner, .. } in REPOSITORIES {
        all.push(Identity::Merge(realm.into()));
        all.push(Identity::Owner(owner.into()));
        all.push(Identity::Agent(owner.into()));
    }
    all
}

/// Adds a table to the profile that "mas init" has made for somebody, as people do by hand.
fn tune(profile: &Path, table: &str, settings: &impl Serialize) -> Result<()> {
    let text = toml::to_string(&BTreeMap::from([(table, settings)]))
        .map_err(|e| Error::new(format!("cannot write [{table}]: {e}")))?;
    let mut file = std::fs::File::options()
        .append(true)
        .open(profile)
        .map_err(Error::io(profile))?;
    let text = format!("\n# So that nobody has to wait long in the demo.\n{text}");
    file.write_all(text.as_bytes()).map_err(Error::io(profile))
}

/// Makes the repositories, and all files that the group needs.
async fn prepare(setting: &Setting, dir: &Path, mas: &Mas, api: &str) -> Result<Files> {
    let main = BranchName::new("main").map_err(|e| Error::new(e.to_string()))?;
    for Repository { realm, .. } in REPOSITORIES {
        let (from, to) = (
            setting.fixtures.join(realm),
            dir.join("git").join(format!("{realm}.git")),
        );
        let made = Git::new().init_bare_from_dir(&from, &to, &main).await;
        made.map_err(|e| Error::new(format!("the repository of {realm}: {e}")))?;
    }
    let (file, setup) = (dir.join(MANIFEST), dir.join(SETUP));
    create_private(&file, manifest(setting, dir, api)?.as_bytes())?;
    let mut init = args(["init"]);
    init.extend([file.into(), "--out".into(), setup.clone().into()]);
    mas.run(init).await?;

    let everybody = everybody();
    let (lease, poll) = (Some(setting.pace.lease), Some(setting.pace.poll));
    for who in &everybody {
        let profile = setup.join(who.profile_file());
        match who {
            Identity::Agent(_) => {
                let settings = WorkerTuning {
                    lease,
                    poll,
                    ..setting.worker.clone()
                };
                tune(&profile, "worker", &settings)?;
            }
            Identity::Runner => {
                let settings = RunnerTuning {
                    lease,
                    poll,
                    ..RunnerTuning::default()
                };
                tune(&profile, "runner", &settings)?;
            }
            Identity::Merge(_) => {
                let settings = MergeTuning {
                    lease,
                    poll,
                    retry_after: poll,
                    ..MergeTuning::default()
                };
                tune(&profile, "merge", &settings)?;
            }
            _ => {}
        }
    }
    let profiles = everybody.iter();
    Ok(Files {
        dir: dir.to_owned(),
        server_config: setup.join("hub/server.toml"),
        database: setup.join("hub/space.sqlite"),
        repositories: dir.join("git"),
        root_key: setup.join("root.pub.json"),
        profiles: profiles
            .map(|who| (who.to_string(), setup.join(who.profile_file())))
            .collect(),
    })
}

/// Fails if the story cannot be played with these directories. Makes nothing.
pub(super) fn check(setting: &Setting) -> Result<()> {
    let (dir, fixtures) = (&setting.dir, &setting.fixtures);
    let is_there = |name: &str| fixtures.join(name).is_dir();
    if !(is_there(SHOP.realm) && is_there(PRICING.realm) && is_there("agents")) {
        let name = match setting.code.language() {
            Language::Python => "demo/tickets",
            Language::Go => "demo/tickets-go",
        };
        return Err(Error::new(format!(
            "the repositories of this story, {} and {}, and its agents are not in {}. They are \
             part of the source code; name the directory {name} of a checkout with --fixtures",
            SHOP.realm,
            PRICING.realm,
            fixtures.display()
        )));
    }
    if std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(Error::new(format!("{} is not empty", dir.display())));
    }
    Ok(())
}

/// The group with its hub running and everything in the space that the manifest says, once
/// [`check`] has found nothing. `api` is where GitHub is.
pub(super) async fn open(setting: &Setting, api: &str) -> Result<Stage> {
    create_private_dir(&setting.dir)?;
    // Other processes get to know it, too.
    let dir = std::fs::canonicalize(&setting.dir).map_err(Error::io(&setting.dir))?;
    let mas = Mas::new(dir.join("tmp"))?;
    let files = prepare(setting, &dir, &mas, api).await?;
    let mut stage = Stage::new(files, mas, setting.patience, setting.cancel.clone())?;
    stage.start_hub().await?;
    let mut apply = args(["apply"]);
    apply.extend([
        dir.join(MANIFEST).into(),
        "--dir".into(),
        dir.join(SETUP).into(),
    ]);
    stage.command(None, apply).await?;
    stage.follow(setting.verbose).await?;
    Ok(stage)
}

/// The profile of somebody, relative to the directory of the demo.
pub(super) fn profile(who: &Identity) -> PathBuf {
    Path::new(SETUP).join(who.profile_file())
}
