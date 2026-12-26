//! What has been merged, and why.

use mas_core::EventKind;
use mas_trust::{Phase, TaskRole};
use mas_vocab::kinds::{Evidence, MergeRecord, Patch, Task, Verdict};
use mas_vocab::Typed;

use super::history::Seen;
use crate::evidence::named_statements;

/// A merge with everything that led to it.
pub(super) struct Merged {
    pub(super) record: Typed<MergeRecord>,
    pub(super) patch: Typed<Patch>,
    /// What the verdict relies on, in the order of publication.
    pub(super) evidence: Vec<Typed<Evidence>>,
    /// Attempts at the task of the merged patch, as principal and number.
    pub(super) claims: Vec<(String, u32)>,
}

impl Merged {
    /// The first in a realm for a role. `None` until everything about it has been seen.
    pub(super) fn find(seen: &Seen, realm: &str, role: TaskRole) -> Option<Self> {
        let record = seen.first::<MergeRecord>(|r| r.realm == realm && r.role == role)?;
        let patch = seen.first::<Patch>(|p| p.id() == record.patch)?;
        let verdict =
            seen.first::<Verdict>(|v| v.realm == realm && v.subject == record.candidate)?;
        let evidence: Vec<_> = named_statements(&verdict.evaluation)
            .iter()
            .map(|digest| seen.first::<Evidence>(|e| e.statement == *digest))
            .collect::<Option<_>>()?;
        let mut evidence = evidence;
        evidence.sort_by_key(Typed::id);
        let claims: Vec<_> = seen
            .of::<Task>(EventKind::Claimed, |t| t.key() == patch.task)
            .map(|(e, t)| {
                (
                    e.principal.clone().unwrap_or_default(),
                    t.envelope.attempt + 1,
                )
            })
            .collect();
        (!claims.is_empty()).then_some(Merged {
            record,
            patch,
            evidence,
            claims,
        })
    }

    /// `control FAILED (evidence 12), …`
    pub(super) fn proof(&self) -> String {
        let phase = |e: &Typed<Evidence>| match e.request.phase {
            Phase::ProviderVerify => format!("{} against the new a", e.request.realm),
            phase => format!("{phase:?}").to_lowercase(),
        };
        let runs = self.evidence.iter();
        let runs = runs.map(|e| format!("{} {} (evidence #{})", phase(e), e.result, e.id()));
        runs.collect::<Vec<_>>().join(", ")
    }

    pub(super) fn merge(&self) -> String {
        format!(
            "{} moved main of {} from {} to {} and signed merge record #{}",
            self.record.envelope.author,
            self.record.realm,
            self.record.base,
            self.record.candidate,
            self.record.id()
        )
    }
}
