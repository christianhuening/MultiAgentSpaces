//! What the vocabulary knows about a tuple.

use mas_core::Tuple;
use mas_vocab::kinds::*;
use mas_vocab::Kind;

use crate::{Error, Result};

/// Checks a tuple of one of the vocabulary's kinds and returns the key that keeps the space
/// from holding it twice. `None` if the kind has none or is not part of the vocabulary.
pub fn check(tuple: &Tuple) -> Result<Option<String>> {
    macro_rules! dispatch {
        ($($kind:ident),*) => {
            match tuple.kind.as_str() {
                $($kind::KIND => {
                    let item = $kind::from_tuple(tuple).map_err(Error::from)?;
                    // Finds what can be read but must not be written.
                    item.to_tuple(&tuple.space)?;
                    Ok(item.dedup_key())
                })*
                _ => Ok(None),
            }
        };
    }
    dispatch!(
        Realm,
        TrustPolicy,
        Policy,
        Delegation,
        Lineage,
        Change,
        Dependency,
        Obligation,
        Task,
        TestKit,
        Patch,
        VerifyRequest,
        Evidence,
        Verdict,
        MergeIntent,
        MergeRecord,
        Rejection,
        Question,
        Problem,
        Supersede,
        Capacity,
        Usage,
        Ticket,
        Job,
        Report,
        Tests,
        FollowUp
    )
}
