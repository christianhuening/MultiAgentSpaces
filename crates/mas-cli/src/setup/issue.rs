//! Keys, tokens, trust policy, server configuration and profiles.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use mas_core::Principal;
use mas_kernel::Config;
use mas_server::{ServerConfig, TokenEntry};
use mas_trust::{
    sign_statement, Audience, DsseEnvelope, KeyId, KeyPair, PublicKey, Revocation, Role, Statement,
    TrustPolicy, TrustedKey, Verifier,
};
use mas_vocab::{standard_rules, Framework, DEFAULT_SPACE};
use serde::Serialize;

use super::manifest::Part;
use super::{Identity, Manifest};
use crate::evidence::read_root_key;
use crate::files::{
    check_private, create_private, create_private_dir, private_temp_dir, random_token,
};
use crate::profile::{
    without_values, BridgeSettings, FlowTuning, MergeTuning, Profile, RunnerTuning, Token,
    WorkerTuning, INSTEAD_OF,
};
use crate::text::{indented, wrap};
use crate::{Error, Result};

/// Name of the file with the root-signed trust policy, beside the admin's profile.
pub const TRUST_POLICY_FILE: &str = "trust-policy.json";

const ROOT_KEY: &str = "root/root.json";
const ROOT_PUBLIC: &str = "root.pub.json";
const SERVER_CONFIG: &str = "hub/server.toml";
const HAND_OUT: &str = "HANDOUT.txt";
/// Before every line in it that is about a directory.
const INDENT: &str = "    ";

/// Whom [`reissue`] takes trust from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Revoke {
    /// Principals such as `agent-ben`, or ids of keys.
    pub who: Vec<String>,
    /// The first revision of the space at which nothing they have signed counts any more.
    /// 0 for nothing at all. Needed if any of them has a key.
    pub from_rev: Option<u64>,
}

/// What [`init`] or [`reissue`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Issued {
    /// Version of the trust policy in the directory.
    pub version: u64,
    /// What was made or changed. Empty if the directory was up to date.
    pub changes: Vec<String>,
    /// What people have to do before it takes effect.
    pub to_do: Vec<String>,
}

/// Makes everything a new space needs in `dir`, which must be missing or empty. All of it is
/// there afterwards or nothing. Signs with the root key in the file `root_key`, or with a new
/// one that ends up in the directory `root`.
pub fn init(manifest: &Manifest, dir: &Path, root_key: Option<&Path>) -> Result<Issued> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(Error::new(format!(
                    "{} is not empty, and nothing is ever overwritten. For a manifest that has \
                     changed, use mas reissue",
                    dir.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(dir)(e)),
    }
    let parent = match dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(parent).map_err(Error::io(parent))?;
    let draft = private_temp_dir(Some(parent), ".mas-init-")?;
    let place = draft.path();

    let root = match root_key {
        Some(path) => {
            check_private(path)?;
            KeyPair::load(path)?
        }
        None => {
            let key = KeyPair::generate();
            make_place(&place.join(ROOT_KEY))?;
            key.save(place.join(ROOT_KEY))?;
            key
        }
    };
    write_public_key(&place.join(ROOT_PUBLIC), &root.public())?;
    let trust = TrustPolicy {
        audience: Audience::new(&manifest.space_id),
        version: 0,
        trust_domain: manifest.trust_domain.clone(),
        keys: Vec::new(),
        revoked: Vec::new(),
    };
    let server = ServerConfig {
        listen: manifest.hub.listen,
        database: "space.sqlite".into(),
        blobs: "blobs".into(),
        tokens: Vec::new(),
        limits: Default::default(),
        kernel: Config {
            space_id: manifest.space_id.clone(),
            rules: standard_rules(DEFAULT_SPACE),
            ..Config::default()
        },
    };
    let desk = Desk {
        manifest,
        dir: place,
        root,
        root_is_here: root_key.is_none(),
        trust,
        server,
        replaced: BTreeSet::new(),
        moved: BTreeSet::new(),
        hub_moved: false,
        issued: Issued::default(),
    };
    let issued = desk.issue()?;
    // Replaces a directory that is empty and fails for one that is not.
    std::fs::rename(place, dir).map_err(Error::io(dir))?;
    // There is nothing left to remove.
    let _ = draft.keep();
    Ok(issued)
}

/// Brings the directory of [`init`] up to date with a manifest that has changed, and takes
/// trust from keys. Keeps all other keys and tokens. Whose files have been handed over and
/// removed from the directory is told apart by the trust policy and the hub's configuration
/// in it, which therefore have to stay. Harmless to repeat.
pub fn reissue(
    manifest: &Manifest,
    dir: &Path,
    root_key: Option<&Path>,
    revoke: &Revoke,
) -> Result<Issued> {
    check_kept(dir)?;
    let public = read_root_key(&dir.join(ROOT_PUBLIC))?;
    let own = dir.join(ROOT_KEY);
    let path = root_key.unwrap_or(&own);
    if !path.exists() {
        return Err(Error::new(format!(
            "the root key is not at {}. It is needed to sign the new trust policy; say where it \
             is with --root-key",
            path.display()
        )));
    }
    check_private(path)?;
    let root = KeyPair::load(path)?;
    if root.public() != public {
        return Err(Error::new(format!(
            "{} is not the root key of {}",
            path.display(),
            dir.display()
        )));
    }

    let server_file = dir.join(SERVER_CONFIG);
    check_private(&server_file)?;
    // Not with `ServerConfig::load`, which resolves the paths in it.
    let text = std::fs::read_to_string(&server_file).map_err(Error::io(&server_file))?;
    let server: ServerConfig = toml::from_str(&text).map_err(|e| {
        let why = without_values(e.message());
        Error::new(format!("{}: {why}", server_file.display()))
    })?;
    let policy_file = dir.join("operator").join(TRUST_POLICY_FILE);
    let space_id = &server.kernel.space_id;
    let trust = Verifier::new(public, space_id, &read_envelope(&policy_file)?)
        .map_err(|e| Error::new(format!("{}: {e}", policy_file.display())))?
        .trust_policy()
        .clone();
    for (what, before, now) in [
        ("trust_domain", &trust.trust_domain, &manifest.trust_domain),
        ("space_id", &server.kernel.space_id, &manifest.space_id),
    ] {
        if before != now {
            return Err(Error::new(format!(
                "{what} was {before:?} and is {now:?} now. Everything signed so far names it, \
                 so it cannot change; begin a new space with mas init"
            )));
        }
    }

    let mut desk = Desk {
        manifest,
        dir,
        root,
        root_is_here: own.exists(),
        trust,
        server,
        replaced: BTreeSet::new(),
        moved: BTreeSet::new(),
        hub_moved: false,
        issued: Issued::default(),
    };
    desk.revoke(revoke)?;
    desk.issue()
}

/// Refuses a directory without what tells [`reissue`] how things stand, and says who else has it.
fn check_kept(dir: &Path) -> Result<()> {
    let policy = format!("operator/{TRUST_POLICY_FILE}");
    let missing: Vec<String> = [
        (ROOT_PUBLIC, "everybody who checks evidence has it"),
        (SERVER_CONFIG, "it is on the machine of the hub"),
        (&policy, "whoever runs the space has it"),
    ]
    .into_iter()
    .map(|(file, who)| (dir.join(file), who))
    .filter(|(file, _)| !file.exists())
    .map(|(file, who)| format!("{} ({who})", file.display()))
    .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(Error::new(format!(
        "mas reissue needs what mas init or the last mas reissue wrote, and this is not there: {}. \
         Put a copy back in its place",
        missing.join(", ")
    )))
}

/// Reads a root-signed trust policy as `mas init` writes it.
pub(super) fn read_envelope(path: &Path) -> Result<DsseEnvelope> {
    let text = std::fs::read(path).map_err(Error::io(path))?;
    serde_json::from_slice(&text).map_err(|e| Error::new(format!("{}: {e}", path.display())))
}

/// Creates the directory of a file, with all that are missing above it, so that only the
/// owner may enter any of them.
fn make_place(file: &Path) -> Result<()> {
    let mut missing = Vec::new();
    let mut dir = file.parent();
    while let Some(d) = dir.filter(|d| !d.as_os_str().is_empty() && !d.exists()) {
        missing.push(d);
        dir = d.parent();
    }
    missing.into_iter().rev().try_for_each(create_private_dir)
}

fn write_public_key(path: &Path, key: &PublicKey) -> Result<()> {
    let json = serde_json::json!({ "key_id": key.key_id(), "public": key });
    create_private(path, format!("{json:#}\n").as_bytes())
}

/// Replaces a file with secrets, or creates it. Whoever reads it meanwhile gets the old
/// content or the new, never a part.
fn replace_private(path: &Path, contents: &[u8]) -> Result<()> {
    make_place(path)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(Error::io(path))?;
    file.write_all(contents)
        .and_then(|()| file.as_file().sync_all())
        .map_err(Error::io(path))?;
    file.persist(path).map_err(|e| Error::io(path)(e.error))?;
    Ok(())
}

/// Where the key of a participant comes from.
enum KeyPlan {
    /// It signs nothing.
    None,
    /// It exists, here or with its holder.
    Known(PublicKey),
    New,
}

/// The work on one directory.
struct Desk<'a> {
    manifest: &'a Manifest,
    dir: &'a Path,
    root: KeyPair,
    root_is_here: bool,
    trust: TrustPolicy,
    server: ServerConfig,
    /// Whose key and token have to be new.
    replaced: BTreeSet<Identity>,
    /// People whose realms are not those of their last profile.
    moved: BTreeSet<String>,
    /// Whether the hub has another address than in the profiles.
    hub_moved: bool,
    issued: Issued,
}

impl Desk<'_> {
    fn is_revoked(&self, key: &KeyId) -> bool {
        self.trust.revoked.iter().any(|r| r.key_id == *key)
    }

    /// Lets the hub allow what it had no need to when it was set up, by an older version. What
    /// it allows besides stays.
    fn new_rules(&mut self) -> bool {
        let rules = &mut self.server.kernel.rules;
        let before = rules.len();
        for rule in standard_rules(DEFAULT_SPACE) {
            if !rules.contains(&rule) {
                rules.push(rule);
            }
        }
        let are_new = rules.len() > before;
        if are_new {
            self.issued.changes.push(
                "hub: its permissions have what this version of mas needs besides, such as that the \
                 flow rules may write the jobs of tickets"
                    .into(),
            );
        }
        are_new
    }

    /// The keys in the trust policy that still sign for somebody.
    fn active(&self, identity: &Identity) -> Vec<&TrustedKey> {
        let Some((role, subject)) = identity.signs_as() else {
            return Vec::new();
        };
        let keys = self.trust.keys.iter();
        keys.filter(|k| k.role == role && k.subject == subject && !self.is_revoked(&k.key_id))
            .collect()
    }

    /// Adds the revocations to the trust policy in memory. Whoever is named by the id of a key
    /// that is not in use any more keeps the one that is.
    fn revoke(&mut self, revoke: &Revoke) -> Result<()> {
        for who in &revoke.who {
            let by_id = self.trust.keys.iter().find(|k| k.key_id.as_str() == who);
            let by_id = by_id.cloned();
            let identity = match &by_id {
                Some(key) => Identity::of_key(key.role, &key.subject),
                None => {
                    let keys = self.trust.keys.iter();
                    let named = keys.filter_map(|k| Identity::of_key(k.role, &k.subject));
                    let mut all = named.chain([Identity::Admin, Identity::Flow, Identity::Bridge]);
                    all.find(|i| i.to_string() == *who)
                }
            };
            let Some(identity) = identity else {
                return Err(Error::new(format!(
                    "there is no {who} to revoke. Give a principal such as agent-NAME, \
                     owner-NAME, merge-REALM, runner or bridge, or the id of a key"
                )));
            };
            let keys: Vec<KeyId> = match by_id {
                Some(key) => vec![key.key_id],
                None => {
                    let active = self.active(&identity).into_iter();
                    active.map(|k| k.key_id.clone()).collect()
                }
            };
            if keys.is_empty() && identity.signs_as().is_some() {
                return Err(Error::new(format!(
                    "{who} is revoked already. If a key of theirs was in other hands before \
                     that, give its id with an earlier --from-rev"
                )));
            }
            let mut in_use = identity.signs_as().is_none();
            for key_id in keys {
                let distrust_from_rev = revoke.from_rev.ok_or_else(|| {
                    Error::new(
                        "from which revision on? Give --from-rev. What the key signed before \
                         stays valid. \"mas info\" shows the current revision; 0 distrusts all \
                         it ever signed",
                    )
                })?;
                let what = format!(
                    "{identity}: key {key_id} is not trusted from revision {distrust_from_rev} on"
                );
                let mut revoked = self.trust.revoked.iter_mut();
                let Some(before) = revoked.find(|r| r.key_id == key_id) else {
                    self.issued.changes.push(what);
                    self.trust.revoked.push(Revocation {
                        key_id,
                        distrust_from_rev,
                    });
                    in_use = true;
                    continue;
                };
                let was = before.distrust_from_rev;
                if was <= distrust_from_rev {
                    return Err(Error::new(format!(
                        "{who} is revoked already, from revision {was} on"
                    )));
                }
                before.distrust_from_rev = distrust_from_rev;
                self.issued
                    .changes
                    .push(format!("{what}, instead of {was}"));
            }
            if let (Identity::Owner(_), Some(rev)) = (&identity, revoke.from_rev) {
                self.issued.to_do.push(format!(
                    "{identity}: mas apply publishes the realms and signs the policies again \
                     that no longer count. Changes, test kits and delegations from revision {rev} \
                     on do not count either; a change under way that is one of them or pins such \
                     a kit cannot be finished. Propose it again, with another name for the new \
                     version (--to)"
                ));
                self.issued.to_do.push(format!(
                    "whoever owns the realms of {identity} from now on: apply them before old \
                     behaviour of a contract that they consume is removed (mas apply, or mas \
                     apply --withdraw for what they consume no longer). Until then the \
                     dependencies stay in force as they were declared, and the removal waits"
                ));
            }
            if !in_use {
                continue;
            }
            if self.replaced.insert(identity.clone()) && identity.signs_as().is_none() {
                self.issued
                    .changes
                    .push(format!("{identity}: its token is withdrawn"));
            }
        }
        Ok(())
    }

    /// Finds everything that cannot be done before anything is written.
    fn plan(&self, parts: &[Part]) -> Result<Vec<KeyPlan>> {
        let mut problems = Vec::new();
        let mut plans = Vec::new();
        for part in parts {
            match self.plan_key(part) {
                Ok(plan) => plans.push(plan),
                Err(e) => problems.push(e.to_string()),
            }
        }
        for key in &self.trust.keys {
            let known = Identity::of_key(key.role, &key.subject);
            let Some(identity) = known.filter(|_| !self.is_revoked(&key.key_id)) else {
                continue;
            };
            if !parts.iter().any(|p| p.identity == identity) {
                let first = match identity {
                    Identity::Owner(_) => format!(
                        ", but have its realms that nobody takes over taken out of the space \
                         first, which takes its profile: mas apply with --withdraw, as in mas \
                         --profile {} apply MANIFEST --withdraw",
                        self.dir.join(identity.profile_file()).display()
                    ),
                    _ => String::new(),
                };
                problems.push(format!(
                    "{identity} has no place in the manifest any more, but its key is trusted. \
                     Add --revoke {identity} --from-rev REVISION{first}"
                ));
            }
            let moved = key.realms.iter().filter_map(|r| self.manifest.realm(r));
            for realm in moved.filter(|r| key.role == Role::Owner && r.owner != key.subject) {
                problems.push(format!(
                    "realm {} belongs to {} now, but the key of {identity} still speaks for it. \
                     Add --revoke {identity} --from-rev REVISION; what it signed before stays \
                     valid",
                    realm.name, realm.owner
                ));
            }
        }
        if problems.is_empty() {
            return Ok(plans);
        }
        Err(Error::new(problems.join("\n  ")))
    }

    fn plan_key(&self, part: &Part) -> Result<KeyPlan> {
        let identity = &part.identity;
        if identity.signs_as().is_none() {
            return Ok(KeyPlan::None);
        }
        let active = self.active(identity);
        let other = |key: &PublicKey| active.iter().find(|k| k.public != *key);
        if let Some(source) = &part.key {
            let id = source.public.key_id();
            if self.is_revoked(&id) {
                return Err(Error::new(format!(
                    "the manifest names a key of {identity} that is revoked: {id}. Its holder \
                     has to make a new one with mas key new"
                )));
            }
            if let Some(other) = other(&source.public) {
                return Err(Error::new(format!(
                    "the manifest has a new key for {identity}, but {} is still trusted. To \
                     replace it, add --revoke {identity} --from-rev REVISION",
                    other.key_id
                )));
            }
            return Ok(KeyPlan::Known(source.public.clone()));
        }
        let path = self.dir.join(identity.key_file());
        if path.exists() {
            check_private(&path)?;
            let public = KeyPair::load(&path)?.public();
            if self.is_revoked(&public.key_id()) {
                return Ok(KeyPlan::New);
            }
            if let Some(other) = other(&public) {
                return Err(Error::new(format!(
                    "{} is not the key that the trust policy has for {identity}, {}",
                    path.display(),
                    other.key_id
                )));
            }
            // Also one that an earlier call made before it was interrupted.
            return Ok(KeyPlan::Known(public));
        }
        Ok(match active.first() {
            Some(key) => KeyPlan::Known(key.public.clone()),
            None => KeyPlan::New,
        })
    }

    fn issue(mut self) -> Result<Issued> {
        let parts = self.manifest.parts();
        let plans = self.plan(&parts)?;
        let first = self.trust.version == 0;
        let server_before = self.server.clone();
        let new_rules = self.new_rules();

        // The trust policy is written last. If this is interrupted, the next call finds the
        // old one and does the same again with the files that are there.
        let next = self.trust.version + 1;
        self.set_revoked_aside(next)?;
        for (part, plan) in parts.iter().zip(plans) {
            self.key(part, plan)?;
        }
        for part in &parts {
            self.profile(part)?;
        }
        self.principals(&parts);

        let server_changed = first || self.server != server_before;
        if server_changed {
            let text = toml::to_string(&self.server)
                .map_err(|e| Error::new(format!("cannot write the hub's configuration: {e}")))?;
            replace_private(&self.dir.join(SERVER_CONFIG), text.as_bytes())?;
        }
        let policy_file = self.dir.join("operator").join(TRUST_POLICY_FILE);
        let trust_changed = first || {
            let now = Statement::new(self.trust.clone())?.digest()?;
            now != read_envelope(&policy_file)?.statement_digest()?
        };
        if trust_changed {
            self.trust.version = next;
            let envelope = sign_statement(&Statement::new(self.trust.clone())?, &self.root)?;
            let mut text = serde_json::to_vec_pretty(&envelope)
                .map_err(|e| Error::new(format!("cannot write the trust policy: {e}")))?;
            text.push(b'\n');
            replace_private(&policy_file, &text)?;
            self.issued.changes.push(format!(
                "trust policy version {next}, signed with the root key"
            ));
        }
        self.issued.version = self.trust.version;
        if !first {
            self.say_what_comes_first(server_changed, trust_changed, new_rules);
        }
        let hand_out = self.dir.join(HAND_OUT);
        let table = self.manifest.bridge().as_ref().map(bridge_table);
        let table = table.transpose()?;
        if let Some(table) = &table {
            self.bridge_elsewhere(
                table,
                &std::fs::read_to_string(&hand_out).unwrap_or_default(),
            );
        }
        let text = self.hand_out(&parts, table.as_deref());
        replace_private(&hand_out, text.as_bytes())?;
        Ok(self.issued)
    }

    /// Takes away the files and the tokens of all whose keys are revoked, also of those who
    /// have no place in the manifest any more: they must not get the old token back when
    /// they return.
    fn set_revoked_aside(&mut self, version: u64) -> Result<()> {
        for identity in &self.replaced {
            let name = identity.to_string();
            self.server.tokens.retain(|t| t.principal != name);
            let key = identity.signs_as().map(|_| identity.key_file());
            for file in key.into_iter().chain([identity.profile_file()]) {
                let path = self.dir.join(file);
                if path.exists() {
                    set_aside(&path, version)?;
                }
            }
        }
        Ok(())
    }

    /// Sees to a participant's key file and its entry in the trust policy.
    fn key(&mut self, part: &Part, plan: KeyPlan) -> Result<()> {
        let identity = &part.identity;
        let Some((role, subject)) = identity.signs_as() else {
            return Ok(());
        };
        let path = self.dir.join(identity.key_file());
        let public = match plan {
            KeyPlan::None => return Ok(()),
            KeyPlan::Known(public) => public,
            KeyPlan::New => {
                let key = KeyPair::generate();
                make_place(&path)?;
                key.save(&path)?;
                key.public()
            }
        };
        let speaks_for: Vec<&str> = part.speaks_for.iter().map(String::as_str).collect();
        let key_id = public.key_id();
        match self.trust.keys.iter_mut().find(|k| k.key_id == key_id) {
            Some(known) if known.role == role && known.subject == subject => {
                let same = known.realms.len() == speaks_for.len()
                    && speaks_for
                        .iter()
                        .all(|r| known.realms.iter().any(|k| k == r));
                if role == Role::Owner && !same {
                    self.moved.insert(subject.clone());
                }
                // Realms that are gone stay: what was signed for them stays valid.
                let new = speaks_for.iter();
                let new: Vec<String> = new
                    .filter(|r| !known.realms.iter().any(|k| k == *r))
                    .map(|r| r.to_string())
                    .collect();
                if !new.is_empty() {
                    self.issued.changes.push(format!(
                        "{identity}: its key speaks for {} too",
                        new.join(", ")
                    ));
                    known.realms.extend(new);
                }
            }
            Some(known) => {
                return Err(Error::new(format!(
                    "{identity} has the key of the {} {}; a key has one role only",
                    known.role, known.subject
                )))
            }
            None => {
                let entry = TrustedKey::new(public, role, &subject, &speaks_for);
                let whose = match part.key {
                    Some(_) => "made by its holder",
                    None => "new",
                };
                self.issued
                    .changes
                    .push(format!("{identity}: key {key_id}, {whose}"));
                self.trust.keys.push(entry);
            }
        }
        Ok(())
    }

    /// Sees to a participant's profile and token.
    fn profile(&mut self, part: &Part) -> Result<()> {
        let identity = &part.identity;
        let name = identity.to_string();
        let path = self.dir.join(identity.profile_file());
        let bridge = match identity {
            Identity::Bridge => self.manifest.bridge(),
            _ => None,
        };
        let key = identity.signs_as().map(|_| match &part.key {
            Some(source) => source
                .file
                .clone()
                .unwrap_or_else(|| identity.key_name().into()),
            None => PathBuf::from(identity.key_name()),
        });
        let entry = self.server.tokens.iter().any(|t| t.principal == name);
        if path.exists() {
            check_private(&path)?;
            // Not with `Profile::load`, which resolves the key's path.
            let text = std::fs::read_to_string(&path).map_err(Error::io(&path))?;
            let old: Profile = toml::from_str(&text).map_err(|e| {
                let why = without_values(e.message());
                Error::new(format!("{}: {why}", path.display()))
            })?;
            let new = Profile {
                url: self.manifest.hub.url.clone(),
                key,
                realms: part.realms.clone(),
                bridge,
                ..old.clone()
            };
            self.hub_moved |= new.url != old.url;
            if new != old {
                replace_private(&path, to_toml(identity, &new)?.as_bytes())?;
                self.issued.changes.push(format!("{name}: profile changed"));
                self.issued.to_do.push(format!(
                    "{name}: replace its profile by {} and start it again",
                    path.display()
                ));
            }
            if !entry {
                let token = TokenEntry::new(&name, new.token.reveal());
                self.server.tokens.push(token);
            }
            return Ok(());
        }
        if entry {
            let moved = identity.person().is_some_and(|p| {
                // Nothing here tells since when others let this one work on their realms.
                self.moved.contains(p) || self.manifest.owned_by(p) != part.realms
            });
            if moved || self.hub_moved {
                self.issued.to_do.push(format!(
                    "{name}: its profile is not here any more. Its holder has to see to it that \
                     it says url = {:?} and realms = {:?}, and start it again",
                    self.manifest.hub.url, part.realms
                ));
            }
            return Ok(());
        }
        let token = random_token()?;
        self.server.tokens.push(TokenEntry::new(&name, &token));
        let profile = Profile {
            url: self.manifest.hub.url.clone(),
            token: Token::new(token),
            principal: name.clone(),
            person: identity.person().map(Into::into),
            space_id: self.manifest.space_id.clone(),
            space: DEFAULT_SPACE.into(),
            key,
            root: self.root.public(),
            realms: part.realms.clone(),
            worker: WorkerTuning::default(),
            runner: RunnerTuning::default(),
            merge: MergeTuning::default(),
            flow: FlowTuning::default(),
            bridge,
        };
        replace_private(&path, to_toml(identity, &profile)?.as_bytes())?;
        self.issued
            .changes
            .push(format!("{name}: profile with a new token"));
        self.issued.to_do.push(format!(
            "{name}: hand over {}",
            path.parent().unwrap_or(&path).display()
        ));
        Ok(())
    }

    /// Brings the hub's list of principals up to date. Those that somebody has added by hand
    /// under other names stay.
    fn principals(&mut self, parts: &[Part]) {
        self.server.listen = self.manifest.hub.listen;
        let wanted: BTreeSet<String> = parts.iter().map(|p| p.identity.to_string()).collect();
        let stays = |name: &str| !Identity::is_ours(name) || wanted.contains(name);
        let mut gone = Vec::new();
        self.server.kernel.principals.retain(|p| {
            let stays = stays(&p.name);
            if !stays {
                gone.push(format!("{}: the hub does not know it any more", p.name));
            }
            stays
        });
        self.issued.changes.extend(gone);
        self.server.tokens.retain(|t| stays(&t.principal));
        for part in parts {
            let name = part.identity.to_string();
            let principals = &mut self.server.kernel.principals;
            if !principals.iter().any(|p| p.name == name) {
                let principal = Principal::new(name, part.identity.role());
                principals.push(match part.identity.person() {
                    Some(person) => principal.owner(person),
                    None => principal,
                });
            }
        }
    }

    /// `new_rules`: whether the setup is from an older version, as are its policies in the space.
    fn say_what_comes_first(&mut self, server_changed: bool, trust_changed: bool, new_rules: bool) {
        let mut first = Vec::new();
        if server_changed {
            first.push(format!(
                "hub: replace its server.toml by {} and start it again. Until then it refuses \
                 new tokens and still accepts withdrawn ones",
                self.dir.join(SERVER_CONFIG).display()
            ));
        }
        if trust_changed {
            first.push(
                "publish the trust policy and what else has changed: mas apply. The flow rules, \
                 the runner, the merge actors and the workers follow a new trust policy by \
                 themselves"
                    .into(),
            );
        }
        if new_rules {
            first.push(
                "publish the policies as this version of mas makes them: every owner runs mas apply \
                 with the manifest, or you do with --dir if the files are still here. Until then, \
                 nothing is merged for tickets in the realms of that owner. Every actor and worker \
                 has to be of this version, too"
                    .into(),
            );
        }
        self.issued.to_do.splice(0..0, first);
    }

    /// Says what the profile of the bridge has to have if it is not here any more. Only the list
    /// of who gets what tells what it had when it was handed over.
    fn bridge_elsewhere(&mut self, table: &str, before: &str) {
        let is_here = self.dir.join(Identity::Bridge.profile_file()).exists();
        if is_here || before.contains(&indented(table, INDENT)) {
            return;
        }
        self.issued.to_do.push(format!(
            "bridge: its profile is not here any more. Its holder has to put the table [bridge] \
             from {} in the place of the one it has, and start it again",
            self.dir.join(HAND_OUT).display()
        ));
    }

    /// Who gets what. `bridge` is the table in the profile of the bridge, if there is one.
    fn hand_out(&self, parts: &[Part], bridge: Option<&str>) -> String {
        let manifest = self.manifest;
        let mut text = format!(
            "Who gets what for space {} (trust policy version {})\n\n\
             Every profile (.toml except hub/server.toml) holds a token, and every .json file\n\
             but root.pub.json and trust-policy.json a private key: hand each directory to its\n\
             receiver over a channel you trust, with mode 0600 for the files, and to nobody\n\
             else. Paths in the files are relative to them, so keep the files of a directory\n\
             together.\n\n\
             What is handed out can be removed here, but for hub/server.toml, operator/ and\n\
             root.pub.json: mas reissue and mas apply need these, and the manifest, when somebody\n\
             joins or leaves.\n\n",
            manifest.space_id, self.trust.version
        );
        let mut say = |what: &str, lines: &[String]| {
            text.push_str(what);
            text.push('\n');
            for line in lines {
                // What has lines of its own is to be copied as it is.
                let line = match line.contains('\n') {
                    true => indented(line, INDENT),
                    false => wrap(line, 80, INDENT),
                };
                text.push_str(&line);
                text.push('\n');
            }
            text.push('\n');
        };
        let root = if self.root_is_here {
            "THE ROOT KEY. Move it to a medium that is not connected to anything, and remove it \
             here. Whoever has it can make the group trust any key. It is needed only to sign a \
             new trust policy: when somebody joins or leaves, or a key is revoked."
        } else {
            "The root key is not in this directory, as it should be."
        };
        say("root/", &[root.into()]);
        say(
            ROOT_PUBLIC,
            &[
                "The public half, which every profile pins. For everybody who checks evidence \
               bundles."
                    .into(),
            ],
        );
        say(
            "hub/",
            &[
                "The machine of the hub. Holds hashes of the tokens, no token and no key.".into(),
                "mas serve --config server.toml".into(),
            ],
        );
        say(
            "operator/",
            &[
                "Whoever runs the space: admin.toml publishes the trust policy, flow.toml runs \
                 the flow rules."
                    .into(),
                "mas --profile flow.toml run flow".into(),
            ],
        );
        let mut runner = vec![
            "A machine of its own that all owners trust, since its key signs the test \
             results. It must be able to fetch all repositories and runs the code in them, \
             so nothing else belongs there."
                .to_owned(),
        ];
        let go = Framework::GoTest.name();
        if manifest.realms.iter().any(|realm| realm.framework == go) {
            runner.push(
                "For the repositories in Go it needs Go, and access to the modules they need. For \
                 private ones, GOPRIVATE goes into go_env in the table [runner] of the profile, \
                 and what gives access to their host into ~/.netrc or the ssh agent. For ssh, \
                 ~/.gitconfig has to have this besides, since Go knows the https address only:"
                    .into(),
            );
            runner.push(INSTEAD_OF.into());
        }
        runner.push("mas --profile runner.toml doctor".into());
        runner.push("mas --profile runner.toml run runner".into());
        say("runner/", &runner);
        if let (Some(github), Some(table)) = (&manifest.github, bridge) {
            let token = &github.token_env;
            let repositories: Vec<String> = manifest.repositories().into_values().collect();
            say(
                "bridge/",
                &[
                    format!(
                        "Whoever runs the space: bridge.toml turns the issues with the label {} or \
                         {} into tickets, and writes on the issues what becomes of them. It needs a \
                         token for GitHub that may read and write the issues of {}, and nothing \
                         else.",
                        github.label,
                        github.answer_label,
                        repositories.join(", ")
                    ),
                    format!(
                        "The token is in no file here. The environment variable {token} has it \
                         where the bridge runs. No agent may get it."
                    ),
                    "mas --profile bridge.toml doctor".into(),
                    "mas --profile bridge.toml run bridge".into(),
                    "What the profile has from the manifest:".into(),
                    table.into(),
                ],
            );
        }
        for realm in &manifest.realms {
            let line = format!(
                "Whoever may push to {} of {}: the owner {}, or the operator if the group \
                 prefers one place for all merges.",
                realm.branch, realm.repo, realm.owner
            );
            say(
                &format!("merge/{}/", realm.name),
                &[line, "mas --profile merge.toml run merge".into()],
            );
        }
        for person in &manifest.people {
            let owned = manifest.owned_by(&person.name);
            let mut lines = Vec::new();
            if !owned.is_empty() {
                lines.push(format!(
                    "owner.toml: {} as the owner of {}, for mas apply, ticket, kit publish, propose, \
                     delegate, close and problem.",
                    person.name,
                    owned.join(", ")
                ));
            }
            lines.push(format!(
                "agent.toml: the worker that drives {}'s own coding agent, on their machine and \
                 their account.",
                person.name
            ));
            for part in parts {
                let its = part.identity.person() == Some(&person.name);
                let Some(key) = part.key.as_ref().filter(|_| its) else {
                    continue;
                };
                let file = match &key.file {
                    Some(file) => file.display().to_string(),
                    None => format!("{}, beside the profile", part.identity.key_name()),
                };
                lines.push(format!(
                    "The key of {} is not here. {} made it and keeps it at {file}.",
                    part.identity, person.name
                ));
            }
            lines.push("mas --profile agent.toml doctor".into());
            lines.push("mas --profile agent.toml run worker --harness claude".into());
            say(&format!("people/{}/", person.name), &lines);
        }
        text
    }
}

/// Renames a file of a key or token that is revoked, so that a new one can take its place.
fn set_aside(path: &Path, version: u64) -> Result<()> {
    for n in 0..1_000 {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".revoked-v{version}"));
        if n > 0 {
            name.push(format!("-{n}"));
        }
        let to = PathBuf::from(name);
        if !to.exists() {
            return std::fs::rename(path, &to).map_err(Error::io(path));
        }
    }
    Err(Error::new(format!(
        "there are too many revoked versions of {}",
        path.display()
    )))
}

/// What an agent's profile says about the table `[worker]` as long as it sets nothing there.
const WORKER: &str = "
# Limits for each task that the agent works on. Without this table a task may take an hour,
# and nothing limits its turns or its cost; with --harness api it may take 100 turns.
# max_budget_usd is for --harness claude: with --harness api a worker that has it does not start.
# go is where Go is, if it is not in PATH. The tests that the agent runs with ../check/run in
# repositories in Go get no variable of your shell; what they need of this machine is in test_env.
# A run of them that takes longer than run_timeout is cut off: give it at least as much as the
# runner has.
# [worker]
# max_wall_clock = \"60m\"
# run_timeout = \"5m\"
# max_turns = 100
# max_budget_usd = 5.0
# go = \"/usr/local/go/bin/go\"
# test_env = { KUBEBUILDER_ASSETS = \"/path/to/assets\" }
";

/// The same for a runner and the table `[runner]`.
const RUNNER: &str = "
# Tests get no variable of this machine's environment: test_path is their PATH, and test_env has
# what else they need. A run that takes longer than run_timeout is cut off and shows nothing.
# For repositories in Go, go is where Go is, if it is not in PATH, and go_env has what it takes to
# download modules, such as private ones. No secret belongs into either table. If a patch needs a
# version of a module that does not exist, the runner looks again for version_patience, in case it
# was published a moment ago, and only then counts that against the patch.
# [runner]
# run_timeout = \"5m\"
# version_patience = \"30m\"
# test_path = \"/usr/local/bin:/usr/bin:/bin\"
# test_env = { KUBEBUILDER_ASSETS = \"/path/to/assets\" }
# go = \"/usr/local/go/bin/go\"
# go_env = { GOPRIVATE = \"git.example.com/group\" }
";

/// The same for a merge actor and the table `[merge]`.
const MERGE: &str = "
# After max_rounds patches that did not pass, a task waits for a person. The table [flow] of the
# profile for the flow rules has to have the same number. If the runners have given
# back what a patch waits for at least stuck_tries times, over a time of stuck_after, a problem says
# so, with their reason; merges do not wait for it, and it closes itself.
# [merge]
# max_rounds = 3
# stuck_after = \"5m\"
# stuck_tries = 3
";

/// The same for the flow rules and the table `[flow]`.
const FLOW: &str = "
# How far the work on a ticket goes before a person has to look at it: its jobs, how many of them can
# lead to another one by one after the first, its follow-ups in other repositories, and the rounds
# of a job. max_rounds has to be the same in the table [merge] of every merge actor.
# [flow]
# max_jobs = 20
# max_depth = 3
# max_follow_ups = 10
# max_rounds = 3
";

/// What the bridge's profile says about the token.
const BRIDGE: &str = "
# The token for GitHub is not in here: the environment variable that token_env names has it where the
# bridge runs, and it goes to api and nowhere else. The table [bridge] is from the manifest. Change it
# there; mas reissue writes it here again.
";

/// The table `[bridge]` of a profile, by itself.
fn bridge_table(settings: &BridgeSettings) -> Result<String> {
    #[derive(Serialize)]
    struct Only<'a> {
        bridge: &'a BridgeSettings,
    }
    toml::to_string(&Only { bridge: settings })
        .map_err(|e| Error::new(format!("cannot write the profile of the bridge: {e}")))
}

fn to_toml(identity: &Identity, profile: &Profile) -> Result<String> {
    let mut text = toml::to_string(profile).map_err(|e| {
        let why = without_values(&e.to_string());
        Error::new(format!("cannot write a profile: {why}"))
    })?;
    match identity {
        Identity::Agent(_) if profile.worker == WorkerTuning::default() => text.push_str(WORKER),
        Identity::Runner if profile.runner == RunnerTuning::default() => text.push_str(RUNNER),
        Identity::Merge(_) if profile.merge == MergeTuning::default() => text.push_str(MERGE),
        Identity::Flow if profile.flow == FlowTuning::default() => text.push_str(FLOW),
        Identity::Bridge => text.push_str(BRIDGE),
        _ => {}
    }
    Ok(text)
}
