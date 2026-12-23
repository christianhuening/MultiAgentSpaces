use mas_core::Space;
use mas_trust::{VerifiedStatement, Verifier};
use mas_vocab::kinds::VerifyRequest;
use mas_vocab::{out_kind, BlobStore};

use crate::{MergeActor, MergeError};

/// What there is on a list of requests.
pub(crate) struct Gathered<'a> {
    /// Everything that verifies.
    pub statements: Vec<VerifiedStatement>,
    /// Requests without any such statement. An answer that does not verify, because it is
    /// forged, about something else, or by a key distrusted since, is no answer: it can
    /// neither forestall a genuine one nor count against the patch.
    pub unproven: Vec<&'a VerifyRequest>,
}

impl Gathered<'_> {
    pub fn missing(&self) -> String {
        let missing: Vec<String> = self
            .unproven
            .iter()
            .map(|r| format!("{:?} of {} at {}", r.phase, r.realm, r.subject))
            .collect();
        format!("no valid evidence yet: {}", missing.join(", "))
    }
}

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// Reads the evidence there is at the moment.
    pub(crate) async fn gather<'a>(
        &self,
        verifier: &Verifier,
        requests: &'a [VerifyRequest],
    ) -> Result<Gathered<'a>, MergeError> {
        let mut found = Gathered {
            statements: Vec::new(),
            unproven: Vec::new(),
        };
        for request in requests {
            let before = found.statements.len();
            for answer in self.all(&request.evidence(&self.config.space)?).await? {
                match answer.verify(verifier) {
                    Ok(statement) => found.statements.push(statement),
                    Err(e) => tracing::warn!(id = answer.id(), "ignoring evidence: {e}"),
                }
            }
            if found.statements.len() == before {
                found.unproven.push(request);
            }
        }
        Ok(found)
    }

    /// Issues a request, unless it is out already.
    pub(crate) async fn ask(&self, request: &VerifyRequest) -> Result<(), MergeError> {
        out_kind(&self.space, &self.config.space, request).await?;
        Ok(())
    }
}
