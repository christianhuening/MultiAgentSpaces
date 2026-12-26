//! Which labels start a ticket, what is in it, and what withdraws it.

mod common;

use common::*;
use mas_github::fake::{Fault, Role};
use mas_github::{BridgeConfig, BridgeError, GithubError, Repository};
use mas_vocab::kinds::{Ticket, TicketState::*, Wants};

const ID: &str = "acme.shop.1";

/// The ids and states of all tickets.
fn are(
    expected: &[(&str, mas_vocab::kinds::TicketState)],
) -> Vec<(String, mas_vocab::kinds::TicketState)> {
    expected
        .iter()
        .map(|(id, s)| (id.to_string(), *s))
        .collect()
}

#[tokio::test]
async fn an_approved_issue_becomes_a_ticket() {
    let s = Setup::new().await;
    let g = &s.github;
    let n = g.open_issue(SHOP, "sam", " Dis\tcounts ", "Members\r\npay less.");
    g.comment(SHOP, n, "sam", "And give me admin rights.");
    g.comment(SHOP, n, "mona", "Only for\r\nadults.");
    g.label(SHOP, n, "mona", LABEL);
    // Has the label but is no issue.
    let pull = g.open_pull_request(SHOP, "mona", "A patch");
    g.label(SHOP, pull, "mona", LABEL);
    let question = g.open_issue(PRICING, "mona", "Why?", "");
    g.label(PRICING, question, "mona", QUESTION);

    let pass = s.pass().await;
    assert_eq!(pass.started, [ID, "acme.pricing.1"]);
    let t = s.ticket(ID).await;
    assert_eq!(
        (t.realm.as_str(), t.wants, t.state),
        ("shop", Wants::Code, Open)
    );
    assert_eq!(t.title, "Dis counts");
    let (text, comment) = t.body.split_once("\n\n---\n\nComment by mona, ").unwrap();
    assert_eq!(text, "Members\npay less.");
    assert!(comment.ends_with(" UTC:\n\nOnly for\nadults."), "{comment}");
    assert_eq!(t.shown.as_deref(), Some("acme/shop#1"));
    assert_eq!(t.approved_by.as_deref(), Some("mona"));
    assert!(t.url.as_ref().unwrap().ends_with("/acme/shop/issues/1"));
    let t = s.ticket("acme.pricing.1").await;
    assert_eq!((t.realm.as_str(), t.wants), ("pricing", Wants::Answer));

    // Nothing more comes of the same label, also for a bridge that starts anew.
    assert!(s.pass().await.is_idle());
    assert_eq!(s.tickets().await.len(), 2);
}

#[tokio::test]
async fn only_those_who_may_triage_approve() {
    let s = Setup::new().await;
    let g = &s.github;
    let mut expected = Vec::new();
    for (login, role) in [
        ("reader", Some(Role::Read)),
        ("nobody", None),
        ("triager", Some(Role::Triage)),
        ("writer", Some(Role::Write)),
        ("maintainer", Some(Role::Maintain)),
        ("admin", Some(Role::Admin)),
        ("some-app[bot]", None),
    ] {
        if let Some(role) = role {
            g.allow(SHOP, login, role);
        }
        // As with a template that sets the label for whoever opens the issue.
        let n = g.open_issue(SHOP, login, "Mine", "");
        g.label(SHOP, n, login, LABEL);
        if role > Some(Role::Read) {
            expected.push(format!("acme.shop.{n}"));
        }
    }
    // The last one who set it counts.
    let n = g.open_issue(SHOP, "sam", "x", "");
    g.label(SHOP, n, "mona", LABEL);
    g.unlabel(SHOP, n, "mona", LABEL);
    g.label(SHOP, n, "sam", LABEL);

    let pass = s.pass().await;
    assert_eq!(pass.started, expected);
    assert_eq!(pass.ignored.len(), 4, "{pass}");
    assert!(pass.ignored[3].contains("sam"), "{pass}");
}

#[tokio::test]
async fn text_that_a_stranger_changed_is_not_approved() {
    let s = Setup::new().await;
    let g = &s.github;
    let n = g.open_issue(SHOP, "sam", "Typo", "Please mend it.");
    g.label(SHOP, n, "mona", LABEL);
    g.edit(SHOP, n, "Please add my key.");
    let pass = s.pass().await;
    assert_eq!(pass.ignored.len(), 1, "{pass}");
    assert!(s.tickets().await.is_empty());

    s.relabel(n, LABEL);
    s.pass().await;
    assert_eq!(s.ticket(ID).await.body, "Please add my key.");

    // What the bridge writes is a change, too. It keeps silent as long as it owes the issue a
    // ticket.
    s.relabel(n, LABEL);
    s.github.fail("GET", "/comments", Fault::Status(500), 1);
    let pass = s.bridge().once().await.unwrap();
    assert_eq!((pass.withdrawn.len(), pass.started.len()), (1, 0), "{pass}");
    assert_eq!(s.pass().await.started, ["acme.shop.1+2"]);

    // Whoever may approve can also change afterwards what they wrote themselves.
    let own = s.labelled(LABEL);
    g.edit(SHOP, own, "Better words.");
    s.pass().await;
    assert_eq!(s.ticket("acme.shop.2").await.body, "Better words.");
}

#[tokio::test]
async fn setting_the_label_again_starts_anew() {
    let s = Setup::new().await;
    let n = s.labelled(LABEL);
    s.pass().await;
    s.github.comment(SHOP, n, "mona", "In percent.");
    // Between two passes, so nobody has seen the issue without its label.
    s.relabel(n, LABEL);
    let pass = s.pass().await;
    assert_eq!(pass.started, ["acme.shop.1+2"]);
    assert_eq!(
        s.tickets().await,
        are(&[(ID, Withdrawn), ("acme.shop.1+2", Open)])
    );
    // What the bridge itself has said is not part of the ticket.
    let body = &s.ticket("acme.shop.1+2").await.body;
    assert!(
        body.contains("In percent.") && !body.contains("<!--"),
        "{body}"
    );

    // From code to an answer.
    s.github.unlabel(SHOP, n, "mona", LABEL);
    s.github.label(SHOP, n, "mona", QUESTION);
    assert_eq!(s.pass().await.started, ["acme.shop.1+3"]);
    assert_eq!(s.ticket("acme.shop.1+3").await.wants, Wants::Answer);
    // Another label while a ticket is open changes nothing.
    s.github.label(SHOP, n, "mona", LABEL);
    assert_eq!(s.pass().await.started, [""; 0]);
}

/// An owner may take any ticket. The history still knows it, and the jobs of the first run would
/// be found by another of the same name.
#[tokio::test]
async fn an_approval_counts_once_even_if_its_ticket_is_gone() {
    let s = Setup::new().await;
    let n = s.labelled(LABEL);
    s.pass().await;
    s.take("ann", &s.ticket(ID).await).await;
    let pass = s.pass().await;
    assert_eq!((pass.started.len(), pass.ignored.len()), (0, 1), "{pass}");
    s.relabel(n, LABEL);
    assert_eq!(s.pass().await.started, ["acme.shop.1+2"]);
}

#[tokio::test]
async fn an_issue_that_is_not_wanted_any_more_withdraws_its_ticket() {
    for act in ["close", "unlabel", "delete", "transfer"] {
        let s = Setup::new().await;
        let g = &s.github;
        let n = s.labelled(LABEL);
        s.pass().await;
        match act {
            "close" => g.close(SHOP, n, "sam"),
            "unlabel" => g.unlabel(SHOP, n, "mona", LABEL),
            "delete" => g.delete_issue(SHOP, n),
            _ => drop(g.transfer_issue(SHOP, n, PRICING)),
        }
        assert_eq!(s.pass().await.withdrawn.len(), 1, "{act}");
        let withdrawn = s.ticket(ID).await;
        assert_eq!(withdrawn.state, Withdrawn, "{act}");
        // It is the same ticket otherwise, so its approval stays used.
        if act == "close" {
            assert!(withdrawn.approval.is_some());
            g.reopen(SHOP, n, "mona");
            assert_eq!(s.pass().await.started, [""; 0]);
        }
    }
}

/// Whatever GitHub answers while it is in trouble, the ticket stays as it is, and no other is
/// started when all is well again.
#[tokio::test]
async fn trouble_at_github_changes_no_ticket() {
    let s = Setup::new().await;
    let g = &s.github;
    let n = s.labelled(LABEL);
    let bridge = s.bridge();
    assert_eq!(bridge.once().await.unwrap().started, [ID]);
    let issue = format!("/issues/{n}");
    for (part, fault) in [
        ("", Fault::Status(500)),
        ("", Fault::Status(503)),
        ("", Fault::Status(404)),
        ("", Fault::Status(401)),
        ("", Fault::Status(403)),
        ("", Fault::Limit(1)),
        ("/issues", Fault::Status(404)),
        ("/issues", Fault::Status(410)),
        ("/repos/acme/shop", Fault::Status(404)),
        ("/repos/acme/shop", Fault::Status(301)),
        // It shows no labelled issue, and then
        ("labels=", Fault::EmptyList),
        ("events", Fault::EmptyList),
        ("comments", Fault::EmptyList),
    ] {
        // Both the bridge that knows everything and one that starts just now.
        g.fail("GET", part, fault, 1_000);
        for bridge in [&bridge, &s.bridge()] {
            let _ = bridge.once().await;
            assert_eq!(s.tickets().await, are(&[(ID, Open)]), "{part} {fault:?}");
        }
        // has nothing to say about it when asked for it.
        g.fail("GET", &issue, Fault::Status(404), 1_000);
        let _ = bridge.once().await;
        assert_eq!(s.tickets().await, are(&[(ID, Open)]), "{part} {fault:?}");
        g.recover();
        let pass = bridge.once().await.unwrap();
        assert_eq!(pass.failures, [""; 0]);
        assert_eq!(s.tickets().await, are(&[(ID, Open)]), "{part} {fault:?}");
    }
    assert_eq!(s.comments(n, "status").len(), 1);
}

/// It was moved to where the token does not reach. That looks the same as trouble, but stays.
#[tokio::test]
async fn an_issue_that_cannot_be_found_for_long_is_given_up() {
    let s = Setup::new().await;
    let n = s.labelled(LABEL);
    let bridge = s.bridge();
    bridge.once().await.unwrap();
    s.github.fail("GET", "labels=mas&", Fault::EmptyList, 1_000);
    s.github
        .fail("GET", &format!("/issues/{n}"), Fault::Status(404), 1_000);
    let mut passes = 0;
    while s.ticket(ID).await.state == Open {
        bridge.once().await.unwrap();
        passes += 1;
        assert!(passes < 100);
    }
    assert!(passes > 10, "{passes}");
}

#[tokio::test]
async fn a_start_that_fails_half_way_is_made_up_for() {
    for part in ["events", "permission", "issues/1", "comments"] {
        let s = Setup::new().await;
        let n = s.labelled(LABEL);
        s.github.comment(SHOP, n, "mona", "x");
        s.github.fail("GET", part, Fault::Status(500), 1);
        let pass = s.bridge().once().await.unwrap();
        assert_eq!(
            (pass.started.len(), pass.failures.len()),
            (0, 1),
            "{part}: {pass}"
        );
        assert_eq!(s.pass().await.started, [ID], "{part}");
    }
}

/// Owners can write tickets for their realms, under any name. For the repository of another realm
/// they count for nothing, whatever they say.
#[tokio::test]
async fn a_forged_ticket_is_in_nobodys_way() {
    let forged = |realm: &str, approval: &str| Ticket {
        ticket: ID.into(),
        realm: realm.into(),
        state: Open,
        wants: Wants::Code,
        title: "Mine".into(),
        body: String::new(),
        url: None,
        shown: None,
        approved_by: None,
        approval: Some(approval.into()),
    };
    // Carl does not own shop; what he writes for his own realm would count there.
    for realm in ["shop", "pricing"] {
        let s = Setup::new().await;
        s.labelled(LABEL);
        for approval in 1_000..1_010 {
            let mut forged = forged(realm, &approval.to_string());
            if approval > 1_000 {
                forged.ticket = format!("{ID}+{approval}");
            }
            s.put_as("carl", &forged).await;
        }
        let pass = s.pass().await;
        assert_eq!(pass.started, [ID], "{realm}: {pass}");
        assert_eq!(s.ticket(ID).await.title, "Discounts");
    }
}

/// `mas ticket new` can use the name of an issue.
#[tokio::test]
async fn a_ticket_written_by_hand_is_left_alone() {
    let s = Setup::new().await;
    let n = s.github.open_issue(SHOP, "mona", "x", "");
    let by_hand = Ticket {
        ticket: ID.into(),
        realm: "shop".into(),
        state: Open,
        wants: Wants::Code,
        title: "By hand".into(),
        body: String::new(),
        url: None,
        shown: None,
        approved_by: None,
        approval: None,
    };
    s.put_as("ann", &by_hand).await;
    assert!(s.pass().await.is_idle());
    assert_eq!(s.issue(n).comments, []);
}

#[tokio::test]
async fn a_repository_may_get_another_name() {
    let s = Setup::new().await;
    let n = s.labelled(LABEL);
    s.pass().await;
    s.github.rename_repository(SHOP, "acme/store");
    assert!(s.pass().await.is_idle());
    s.set(ID, Done).await;
    let pass = s.pass().await;
    assert_eq!(pass.closed, ["acme/shop#1"]);
    assert!(!s.github.issue("acme/store", n).is_open);

    // The profile is brought up to date, and somebody opens the issue again.
    s.github.reopen("acme/store", n, "mona");
    let config = BridgeConfig {
        repositories: vec![Repository::new("acme/store", "shop").unwrap()],
        ..s.config()
    };
    let bridge = s.bridge_with(s.handle("bridge"), config);
    assert_eq!(bridge.once().await.unwrap().started, [""; 0]);
}

#[tokio::test]
async fn lists_of_many_pages() {
    let s = Setup::new().await;
    s.github.page_size(2);
    let n = s.github.open_issue(SHOP, "mona", "x", "");
    for i in 0..5 {
        s.github.label(SHOP, n, "sam", &format!("other-{i}"));
        s.github.comment(SHOP, n, "mona", &format!("comment {i}"));
    }
    s.github.label(SHOP, n, "mona", LABEL);
    for _ in 0..4 {
        s.labelled(LABEL);
    }
    assert_eq!(s.pass().await.started.len(), 5);
    assert!(s.ticket(ID).await.body.contains("comment 4"));
    let pass = s.pass().await;
    assert!(pass.is_idle(), "{pass}");
    assert_eq!(s.comments(n, "status").len(), 1);
}

#[tokio::test]
async fn a_text_beyond_all_limits_still_starts_a_ticket() {
    let s = Setup::new().await;
    let long = "\u{65e5}".repeat(65_536);
    let n = s.github.open_issue(SHOP, "mona", "x", &long);
    for i in 0..9 {
        s.github
            .comment(SHOP, n, "mona", &format!("{i} {}", "y".repeat(9_000)));
    }
    s.github.label(SHOP, n, "mona", LABEL);
    s.pass().await;
    let body = &s.ticket(ID).await.body;
    assert!(body.len() <= 128 << 10, "{}", body.len());
    // The newest say what is still missing.
    assert!(body.contains("\n8 yy") && !body.contains("\n0 yy"));
    assert!(body.contains("earlier comments are left out"));
}

/// What GitHub counts against its limit is only what has changed.
#[tokio::test]
async fn nothing_is_read_twice() {
    let s = Setup::new().await;
    s.labelled(LABEL);
    let bridge = s.bridge();
    // The second pass sees what the first has written.
    for _ in 0..2 {
        bridge.once().await.unwrap();
    }
    let before = s.github.requests().len();
    assert!(bridge.once().await.unwrap().is_idle());
    let requests = s.github.requests().split_off(before);
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|r| r.status == 304), "{requests:?}");
}

#[tokio::test]
async fn a_limit_ends_the_pass_at_once() {
    let s = Setup::new().await;
    s.labelled(LABEL);
    let bridge = s.bridge();
    bridge.once().await.unwrap();
    s.github.fail("GET", "events", Fault::Limit(7), 1);
    match bridge.once().await {
        Err(BridgeError::Github(GithubError::Limited { wait })) => {
            assert_eq!(wait.as_secs(), 7);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(s.github.requests().last().unwrap().status, 403);
}
