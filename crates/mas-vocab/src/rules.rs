//! The default permission table.

use mas_core::{Rule, Verb};

/// Role names of kernel principals. (Key roles in the trust policy are separate; the hub's
/// permissions keep order, they are not evidence.)
pub mod roles {
    /// Operator who installs the root-signed trust policy.
    pub const ADMIN: &str = "admin";
    /// Owner of one or more realms or contracts.
    pub const OWNER: &str = "owner";
    /// A person's coding agent (worker).
    pub const AGENT: &str = "agent";
    /// Trusted test runner.
    pub const RUNNER: &str = "runner";
    /// A realm's merge actor.
    pub const MERGE_ACTOR: &str = "merge-actor";
    /// The deterministic flow rules.
    pub const FLOW: &str = "flow";
    /// The bridge to where tickets come from.
    pub const BRIDGE: &str = "bridge";
    /// All of them.
    pub const ALL: [&str; 7] = [ADMIN, OWNER, AGENT, RUNNER, MERGE_ACTOR, FLOW, BRIDGE];
}

/// Who may do what in `space`: the "Written by" columns of sections 5 and 14.3 and the loops of
/// sections 6 and 11.5 to 11.7.
///
/// Every role may read everything and raise questions and problems. The kernel knows
/// roles, not realms: these rules do not stop an owner or merge actor from writing or
/// taking another realm's tuples. Whoever acts on a tuple has to find out what it is worth:
///
/// - Of signed kinds, a tuple is worth what [`crate::Typed::verify`] says, whoever wrote it.
///   What it does not cover is the word of the writer: the fields in
///   [`crate::SignedKind::UNBOUND`], such as contract and target of a verdict that names no
///   obligation, and the payload beside the envelope. A merge actor can republish another
///   realm's genuine merge record with another `patch` or `task`.
/// - `realm`, `change`, `obligation`, `task` and `dependency` are not signed, and yet
///   something is decided by them. Realms and changes count if [`crate::written_by_owner`]
///   and [`crate::check_change`] say so, obligations and tasks if [`crate::in_charge`] does.
///   An obligation is no evidence: every state but `proven` holds back the removal of the old
///   behaviour, and `proven` counts only together with a valid merge record of the realm. A
///   dependency goes by the space's history, see [`crate::Dependencies`]: that somebody else
///   took it withdraws nothing.
/// - Nor are those about tickets. [`crate::ticket_counts`], [`crate::job_counts`],
///   [`crate::follow_up_counts`], [`crate::answered_task`] and [`crate::tests_in_force`] say
///   which count. Nobody claims any of them: whoever acts on one replaces or takes it in the
///   step that does so.
/// - A tuple that is taken by somebody whose business it is not is gone all the same. The
///   flow rules put obligations and tasks back that disappeared like that. An open problem
///   holds up a removal only as long as no owner, merge actor or flow takes it; what the tests of a
///   realm show is not dismissed by that, which takes an owner concerned.
pub fn standard_rules(space: &str) -> Vec<Rule> {
    use roles::*;
    use Verb::{Claim, Out, Take};

    let table: &[(&str, &[Verb], &[&str])] = &[
        (ADMIN, &[Out], &["trust-policy"]),
        // Versioned, or records that others rely on: only ever added.
        (
            OWNER,
            &[Out],
            &["policy", "change", "test-kit", "supersede"],
        ),
        // Replaced or withdrawn by taking the old state.
        (
            OWNER,
            &[Out, Take],
            &["realm", "delegation", "lineage", "dependency"],
        ),
        // Another attempt at an adaptation whose rounds are used up.
        (OWNER, &[Out, Take], &["obligation"]),
        // Proposing a change outs the provider's expand task in the same step (section 6).
        (OWNER, &[Out], &["task"]),
        // Answering and settling.
        (OWNER, &[Take], &["question", "problem"]),
        (AGENT, &[Claim], &["task"]),
        (AGENT, &[Out], &["patch", "usage"]),
        (AGENT, &[Out, Take], &["capacity"]),
        (RUNNER, &[Claim], &["verify-request"]),
        (RUNNER, &[Out], &["evidence", "test-kit"]),
        (MERGE_ACTOR, &[Claim], &["patch"]),
        (
            MERGE_ACTOR,
            &[Out],
            &[
                "verify-request",
                "verdict",
                "merge-record",
                "rejection",
                "task",
            ],
        ),
        // The reconciler withdraws an intent whose merge did not happen.
        (MERGE_ACTOR, &[Out, Take], &["merge-intent", "obligation"]),
        // It closes what it raised about a runner once the runner has answered, and puts what
        // it raised in better words.
        (MERGE_ACTOR, &[Take], &["problem"]),
        // It takes back what it has asked for once nobody waits for the answer any more.
        (MERGE_ACTOR, &[Take], &["verify-request"]),
        (FLOW, &[Out, Take], &["obligation", "task"]),
        (FLOW, &[Out], &["verify-request"]),
        // Tickets. Each of the three brings their state further.
        (BRIDGE, &[Out, Take], &["ticket", "follow-up"]),
        (OWNER, &[Out, Take], &["ticket"]),
        (FLOW, &[Out, Take], &["ticket", "job", "follow-up"]),
        // It closes what it raised about a job once the ticket is withdrawn.
        (FLOW, &[Take], &["problem"]),
        (AGENT, &[Out], &["report"]),
        (FLOW, &[Take], &["report"]),
        (MERGE_ACTOR, &[Out], &["tests"]),
    ];

    let mut rules = Vec::new();
    for role in roles::ALL {
        rules.push(Rule::role(role, space, "*", [Verb::Read]));
        for kind in ["question", "problem"] {
            rules.push(Rule::role(role, space, kind, [Out]));
        }
    }
    for (role, verbs, kinds) in table {
        for kind in *kinds {
            rules.push(Rule::role(*role, space, *kind, *verbs));
        }
    }
    rules
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds;
    use mas_core::Principal;

    /// Kind, then the roles that may out, take and claim it.
    type Row = (
        &'static str,
        &'static [&'static str],
        &'static [&'static str],
        &'static [&'static str],
    );

    /// Per kind: who may out, take and claim it. Mirrors sections 5, 11.2 and 14.3.
    #[test]
    fn every_kind_has_exactly_the_intended_writers() {
        use roles::*;
        let any: &'static [&'static str] = &ALL;
        let want: &[Row] = &[
            ("realm", &[OWNER], &[OWNER], &[]),
            ("trust-policy", &[ADMIN], &[], &[]),
            ("policy", &[OWNER], &[], &[]),
            ("delegation", &[OWNER], &[OWNER], &[]),
            ("lineage", &[OWNER], &[OWNER], &[]),
            ("change", &[OWNER], &[], &[]),
            ("dependency", &[OWNER], &[OWNER], &[]),
            (
                "obligation",
                &[OWNER, MERGE_ACTOR, FLOW],
                &[OWNER, MERGE_ACTOR, FLOW],
                &[],
            ),
            ("task", &[OWNER, MERGE_ACTOR, FLOW], &[FLOW], &[AGENT]),
            ("test-kit", &[OWNER, RUNNER], &[], &[]),
            ("patch", &[AGENT], &[], &[MERGE_ACTOR]),
            (
                "verify-request",
                &[MERGE_ACTOR, FLOW],
                &[MERGE_ACTOR],
                &[RUNNER],
            ),
            ("evidence", &[RUNNER], &[], &[]),
            ("verdict", &[MERGE_ACTOR], &[], &[]),
            ("merge-intent", &[MERGE_ACTOR], &[MERGE_ACTOR], &[]),
            ("merge-record", &[MERGE_ACTOR], &[], &[]),
            ("rejection", &[MERGE_ACTOR], &[], &[]),
            ("question", any, &[OWNER], &[]),
            ("problem", any, &[OWNER, MERGE_ACTOR, FLOW], &[]),
            ("supersede", &[OWNER], &[], &[]),
            ("capacity", &[AGENT], &[AGENT], &[]),
            ("usage", &[AGENT], &[], &[]),
            (
                "ticket",
                &[OWNER, FLOW, BRIDGE],
                &[OWNER, FLOW, BRIDGE],
                &[],
            ),
            ("job", &[FLOW], &[FLOW], &[]),
            ("report", &[AGENT], &[FLOW], &[]),
            ("tests", &[MERGE_ACTOR], &[], &[]),
            ("follow-up", &[FLOW, BRIDGE], &[FLOW, BRIDGE], &[]),
        ];
        assert_eq!(want.iter().map(|w| w.0).collect::<Vec<_>>(), kinds::ALL);

        let rules = standard_rules("dev");
        for (kind, out, take, claim) in want {
            for (verb, who) in [
                (Verb::Read, any),
                (Verb::Out, *out),
                (Verb::Take, *take),
                (Verb::Claim, *claim),
            ] {
                let may = |role: &&str| {
                    let p = Principal::new("p", *role);
                    rules.iter().any(|r| r.permits(&p, verb, "dev", kind))
                };
                let got: Vec<&str> = ALL.iter().copied().filter(may).collect();
                assert_eq!(got, *who, "{verb} {kind}");
            }
        }
    }

    #[test]
    fn other_roles_and_spaces_get_nothing() {
        let rules = standard_rules("dev");
        let may = |role, verb, space| {
            let p = Principal::new("p", role);
            rules.iter().any(|r| r.permits(&p, verb, space, "task"))
        };
        assert!(!may("anon", Verb::Read, "dev"));
        assert!(!may(roles::OWNER, Verb::Read, "other"));
        assert!(may(roles::OWNER, Verb::Read, "dev"));
    }
}
