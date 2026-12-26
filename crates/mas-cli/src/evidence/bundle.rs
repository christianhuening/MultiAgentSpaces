use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use mas_core::{EventKind, Space, Stored, Template};
use mas_trust::Verifier;
use mas_vocab::kinds::{
    Change, Delegation, Evidence, MergeRecord, Obligation, Patch, Policy, Realm, TestKit,
    TrustPolicy, Verdict,
};
use mas_vocab::{
    check_name, scan_pages, written_by_owner, Announced, Dependencies, Kind, SignedKind,
    TemplateOf, Typed,
};
use serde::{Deserialize, Serialize};

use crate::{Error, Participant, Result};

/// Says what the file is. A change of its meaning needs another name.
pub const FORMAT: &str = "mas-evidence/1";

/// Tuples read at once.
const PAGE: usize = 10_000;

/// Where in the hub's log a bundle was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exported {
    /// Revision of the space.
    pub rev: u64,
    /// Time of the export in milliseconds since 1970.
    pub at_ms: i64,
}

/// The tuples behind the merges for one contract or one ticket, as the hub has them, envelopes
/// included: trust policies, realms, realm policies, delegations, the change, dependencies,
/// obligations, test kits, patches, evidence, verdicts and merge records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    /// [`FORMAT`].
    pub format: String,
    /// Identifier of the space, which policies, delegations, evidence, verdicts and merge
    /// records name.
    pub space_id: String,
    /// The contract, or the id of the ticket.
    pub contract: String,
    /// When this was taken from the hub.
    pub exported: Exported,
    /// The tuples in the order the hub received them.
    pub tuples: Vec<Stored>,
}

impl Bundle {
    /// Reads a bundle. That it can be read says nothing about its contents.
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let bundle: Bundle = serde_json::from_slice(bytes)
            .map_err(|e| Error::new(format!("this is no evidence bundle: {e}")))?;
        if bundle.format != FORMAT {
            return Err(Error::new(format!(
                "this is no {FORMAT} bundle, but {:?}",
                bundle.format
            )));
        }
        for (what, name) in [("contract", &bundle.contract), ("space", &bundle.space_id)] {
            check_name(name).map_err(|why| {
                Error::new(format!(
                    "this is no evidence bundle: the name of its {what} {why}"
                ))
            })?;
        }
        Ok(bundle)
    }

    /// Reads a file, see [`Self::from_json`].
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(Error::io(path))?;
        Self::from_json(&bytes).map_err(|e| Error::new(format!("{}: {e}", path.display())))
    }

    /// The bundle as a file's contents.
    pub fn to_json(&self) -> Result<Vec<u8>> {
        let mut text = serde_json::to_vec_pretty(self)
            .map_err(|e| Error::new(format!("cannot write the bundle: {e}")))?;
        text.push(b'\n');
        Ok(text)
    }
}

/// Collects tuples for a bundle.
struct Collector<'a> {
    space: &'a mas_client::Client,
    verifier: &'a Verifier,
    tuples: Vec<Stored>,
    left_out: Vec<String>,
}

impl Collector<'_> {
    async fn all<T: Kind>(&mut self, template: TemplateOf<T>) -> Result<Vec<Typed<T>>> {
        let found = scan_pages(self.space, &template, PAGE).await?;
        for bad in found.malformed {
            let line = format!("{} tuple {}: {}", T::KIND, bad.stored.id(), bad.error);
            self.left_out.push(line);
        }
        Ok(found.items)
    }

    fn keep<T: Kind>(&mut self, items: &[Typed<T>]) -> Result<()> {
        for item in items {
            self.tuples.push(Stored {
                envelope: item.envelope.clone(),
                tuple: item.to_tuple(&item.space)?,
            });
        }
        Ok(())
    }

    /// Unsigned tuples of a kind.
    async fn plain<T: Kind>(&mut self, template: TemplateOf<T>) -> Result<()> {
        let items = self.all(template).await?;
        self.keep(&items)
    }

    /// Signed tuples of a kind, without those whose signature does not hold: anybody may
    /// have put them there, and in a bundle they would look like tampering.
    async fn signed<T: SignedKind>(&mut self, template: TemplateOf<T>) -> Result<Vec<Typed<T>>> {
        let items = self.all(template).await?;
        self.sift(items)
    }

    fn sift<T: SignedKind>(&mut self, items: Vec<Typed<T>>) -> Result<Vec<Typed<T>>> {
        let mut good = Vec::new();
        for item in items {
            match item.verify(self.verifier) {
                Ok(_) => good.push(item),
                Err(e) => {
                    let line = format!("{} tuple {}: {e}", T::KIND, item.id());
                    self.left_out.push(line);
                }
            }
        }
        self.keep(&good)?;
        Ok(good)
    }
}

/// Collects what is behind the merges for `contract`, which can be the id of a ticket. The second part of the result names
/// the tuples left out because they are malformed or not validly signed.
pub async fn export(p: &Participant, contract: &str) -> Result<(Bundle, Vec<String>)> {
    let verifier = p.require_verifier().await?;
    let name = &p.profile.space;
    let mut c = Collector {
        space: p.space(),
        verifier: &verifier,
        tuples: Vec::new(),
        left_out: Vec::new(),
    };

    let trust = c.all(TrustPolicy::template_in(name)).await?;
    let (root, space_id) = (&p.profile.root, &p.profile.space_id);
    let mut good = Vec::new();
    for t in trust {
        match Verifier::new(root.clone(), space_id, &t.item.envelope) {
            Ok(_) => good.push(t),
            Err(why) => c
                .left_out
                .push(format!("trust-policy tuple {}: {why}", t.id())),
        }
    }
    c.keep(&good)?;

    c.plain(Realm::template_in(name)).await?;
    c.plain(Change::template_in(name).contract(contract))
        .await?;
    // Those in force, even if somebody else has taken the tuple out of the space.
    let dependencies = Dependencies::read(p.space(), name, &verifier, Some(contract)).await?;
    c.keep(&dependencies.in_force)?;
    for d in dependencies.foreign {
        let why = "was not written by an owner of the realm";
        c.left_out
            .push(format!("dependency tuple {} {why}", d.id()));
    }
    c.plain(Obligation::template_in(name).contract(contract))
        .await?;
    c.signed(Policy::template_in(name)).await?;
    // From the log, since a merge stays allowed when its delegation is withdrawn later.
    let template = Delegation::template_in(name).contract(contract);
    let mut since = 0;
    loop {
        let batch = p
            .space()
            .events(&template, since, PAGE, Duration::ZERO)
            .await?;
        if batch.events.is_empty() {
            break;
        }
        since = batch.next_rev;
        for event in batch.events {
            if event.kind != EventKind::Out {
                continue;
            }
            let line = format!("delegation tuple {}", event.tuple.id());
            match Typed::<Delegation>::try_from(event.tuple) {
                Ok(d) if written_by_owner(&verifier, &d.envelope, &d.realm) => {
                    c.sift(vec![d])?;
                }
                Ok(_) => {
                    let why = "was not written by an owner of the realm";
                    c.left_out.push(format!("{line} {why}"));
                }
                Err(e) => c.left_out.push(format!("{line}: {e}")),
            }
        }
    }
    let evidence = c
        .signed(Evidence::template_in(name).contract(contract))
        .await?;
    let kits: BTreeSet<_> = evidence.iter().map(|e| e.kit_manifest.clone()).collect();
    for kit in kits {
        c.signed(TestKit::template_in(name).digest(kit)).await?;
    }
    c.signed(Verdict::template_in(name).contract(contract))
        .await?;
    let records = c
        .signed(MergeRecord::template_in(name).contract(contract))
        .await?;
    // They tell when a merge was decided on, however often it was put on record since.
    for merge in Announced::read(p.space(), name, &verifier, None).await? {
        let first = merge.first;
        let mut merged = records.iter();
        if merged.any(|r| (&r.realm, &r.candidate) == (&first.realm, &first.candidate)) {
            c.keep(&[first])?;
        }
    }

    // A merged patch has been consumed, so only the log still has it.
    let patches: BTreeSet<u64> = records.iter().map(|r| r.patch).collect();
    for id in patches {
        let template = Template::from(Patch::template_in(name)).id(id);
        let batch = c.space.events(&template, 0, 1, Duration::ZERO).await?;
        let first = batch.events.into_iter().next();
        match first.filter(|e| e.kind == EventKind::Out) {
            Some(event) => {
                let patch = Typed::<Patch>::try_from(event.tuple)?;
                c.sift(vec![patch])?;
            }
            None => c
                .left_out
                .push(format!("patch tuple {id}: the log does not have it")),
        }
    }

    let Collector {
        mut tuples,
        left_out,
        ..
    } = c;
    tuples.sort_by_key(Stored::id);
    let info = p.space().info().await?;
    let bundle = Bundle {
        format: FORMAT.into(),
        space_id: info.space_id,
        contract: contract.into(),
        exported: Exported {
            rev: info.rev,
            at_ms: chrono::Utc::now().timestamp_millis(),
        },
        tuples,
    };
    Ok((bundle, left_out))
}
