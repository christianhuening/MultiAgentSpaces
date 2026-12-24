use std::path::Path;
use std::time::Duration;

use mas_core::{Commit, Space, Step, Tuple};
use mas_trust::TaskRole;
use mas_vocab::kinds::{Change, Lineage, Task};
use mas_vocab::{rd_kind, Kind, StepExt};
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

const NOW: Duration = Duration::ZERO;

/// A change to a contract, as its owner proposes it, with the provider's first task.
///
/// The file is JSON with two tuples in the form of the specification's section 3.2:
/// `{"change": {"space", "kind", "fields", "payload"}, "task": {…}}`.
#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    /// What changes, from which version to which.
    pub change: Change,
    /// The task to make the provider serve both versions.
    pub task: Task,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    change: Tuple,
    task: Tuple,
}

impl Proposal {
    /// Reads a proposal and checks that its parts belong together.
    pub fn load(path: &Path) -> Result<Self> {
        let bad = |e: String| Error::new(format!("{}: {e}", path.display()));
        let text = std::fs::read(path).map_err(Error::io(path))?;
        let file: File = serde_json::from_slice(&text).map_err(|e| bad(e.to_string()))?;
        let proposal = Proposal {
            change: Change::from_tuple(&file.change).map_err(|e| bad(e.to_string()))?,
            task: Task::from_tuple(&file.task).map_err(|e| bad(e.to_string()))?,
        };
        let (change, task) = (&proposal.change, &proposal.task);
        if task.role != TaskRole::Expand {
            return Err(bad("the task must have the role expand".into()));
        }
        for (what, one, other) in [
            ("contract", &change.contract, &task.contract),
            ("realm", &change.realm, &task.realm),
            ("version aimed at", &change.to, &task.target),
        ] {
            if one != other {
                return Err(bad(format!(
                    "change and task disagree about the {what}: {one:?} and {other:?}"
                )));
            }
        }
        if change.from == change.to {
            return Err(bad("the change leads to the version it starts from".into()));
        }
        Ok(proposal)
    }

    /// Writes a new file.
    pub fn save(&self, path: &Path, space: &str) -> Result<()> {
        let file = File {
            change: self.change.to_tuple(space)?,
            task: self.task.to_tuple(space)?,
        };
        let mut text = serde_json::to_vec_pretty(&file)
            .map_err(|e| Error::new(format!("cannot write a proposal: {e}")))?;
        text.push(b'\n');
        crate::files::create_private(path, &text)
    }

    /// Moves the contract's lineage to the new version and puts out change and task, all or
    /// nothing. To be made as an owner of the provider's realm. Fails if the contract is not
    /// at the version the change starts from.
    pub async fn submit(&self, space: &(impl Space + ?Sized), name: &str) -> Result<Commit> {
        let contract = &self.change.contract;
        let current = Lineage::template_in(name).contract(contract);
        let step = Step::new()
            .take(current.clone().head(&self.change.from).into())
            .out_kind(
                name,
                &Lineage {
                    contract: contract.clone(),
                    head: self.change.to.clone(),
                },
            )?
            .out_kind(name, &self.change)?
            .out_kind(name, &self.task)?;
        if let Some(commit) = space.step(&step, NOW).await? {
            return Ok(commit);
        }
        Err(match rd_kind(space, &current, NOW).await? {
            Some(at) => Error::new(format!(
                "contract {contract} is at version {}, but the change starts from {}",
                at.head, self.change.from
            )),
            None => Error::new(format!("there is no contract {contract}")),
        })
    }
}
