//! The typed operations against a real kernel.

use std::time::Duration;

use mas_core::{Principal, Space, Step, Tuple};
use mas_kernel::{Config, Kernel};
use mas_vocab::kinds::*;
use mas_vocab::{
    out_kind, rd_kind, roles, scan_kind, standard_rules, transition, Kind, StepExt, DEFAULT_SPACE,
};

const NOW: Duration = Duration::ZERO;

fn obligation(realm: &str) -> Obligation {
    Obligation {
        contract: "inventory".into(),
        realm: realm.into(),
        target: "d1".into(),
        state: ObligationState::Open,
        round: 1,
    }
}

#[tokio::test]
async fn out_read_scan_and_transition() {
    let kernel = Kernel::in_memory(Config::open("hub")).unwrap();
    let space = kernel.handle("flow").unwrap();
    let b = obligation("B");
    assert!(out_kind(&space, DEFAULT_SPACE, &b).await.unwrap().created);
    // The kind's dedup key applies whatever the state is.
    let again = b.with_state(ObligationState::Stalled);
    assert!(
        !out_kind(&space, DEFAULT_SPACE, &again)
            .await
            .unwrap()
            .created
    );
    out_kind(&space, DEFAULT_SPACE, &obligation("C"))
        .await
        .unwrap();
    out_kind(&space, "elsewhere", &b).await.unwrap();

    let t = Obligation::template().realm("B");
    let old = rd_kind(&space, &t, NOW).await.unwrap().unwrap();
    assert_eq!(old.item, b);
    let commit = transition(&space, &old, &again, NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(commit.outs[0].created);
    assert_eq!(commit.outs[0].tuple.envelope.parents, [old.id()]);
    // The old state is gone, so the same transition cannot happen twice.
    let twice = transition(&space, &old, &again, NOW).await.unwrap();
    assert!(twice.is_none());

    // One malformed tuple does not spoil the scan.
    space
        .out(Tuple::new("dev", "obligation"), Default::default())
        .await
        .unwrap();
    let all = scan_kind(&space, &Obligation::template(), 100)
        .await
        .unwrap();
    let states: Vec<_> = all.items.iter().map(|o| o.state).collect();
    assert_eq!(states, [ObligationState::Open, ObligationState::Stalled]);
    assert_eq!(all.malformed.len(), 1);
    assert!(!all.truncated);
    assert!(rd_kind(&space, &Task::template(), NOW)
        .await
        .unwrap()
        .is_none());
}

/// Section 6 step 1, under the standard permissions, by the owner of the provider.
#[tokio::test]
async fn an_owner_can_propose_a_change_in_one_step() {
    let config = Config {
        space_id: "hub".into(),
        principals: vec![
            Principal::new("ann", roles::OWNER),
            Principal::new("bot", roles::AGENT),
        ],
        rules: standard_rules(DEFAULT_SPACE),
        ..Config::default()
    };
    let kernel = Kernel::in_memory(config).unwrap();
    let ann = kernel.handle("ann").unwrap();
    let lineage = |head: &str| Lineage {
        contract: "inventory".into(),
        head: head.into(),
    };
    out_kind(&ann, DEFAULT_SPACE, &lineage("d0")).await.unwrap();
    let old = rd_kind(&ann, &Lineage::template().head("d0"), NOW)
        .await
        .unwrap()
        .unwrap();
    let propose = |to: &str| {
        let change = Change {
            contract: "inventory".into(),
            from: "d0".into(),
            to: to.into(),
            realm: "A".into(),
            breaking: true,
            require: ChangeRequire::default(),
            description: String::new(),
            context: vec![],
        };
        let task = Task {
            realm: "A".into(),
            contract: "inventory".into(),
            target: to.into(),
            role: mas_trust::TaskRole::Expand,
            round: 1,
            open_to: OpenTo::Owner,
            obligation: None,
            brief: TaskBrief::default(),
            base_hint: None,
            fixture: None,
        };
        Step::new()
            .replace(&old, &lineage(to))
            .and_then(|s| s.out_kind(DEFAULT_SPACE, &change))
            .and_then(|s| s.out_kind(DEFAULT_SPACE, &task))
            .unwrap()
    };
    assert!(ann.step(&propose("d1"), NOW).await.unwrap().is_some());
    assert!(ann.step(&propose("d2"), NOW).await.unwrap().is_none());

    let bot = kernel.handle("bot").unwrap();
    let mine = Task::template().realm("A").open_to(OpenTo::Owner);
    let claimed = bot.claim(&mine, NOW, NOW).await.unwrap().unwrap();
    assert_eq!(
        Task::from_tuple(&claimed.tuple.tuple).unwrap().key(),
        "A/expand/inventory/d1/1"
    );
    assert!(out_kind(&bot, DEFAULT_SPACE, &lineage("d9")).await.is_err());
}
