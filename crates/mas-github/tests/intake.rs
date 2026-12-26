//! Which labels start a ticket, what is in it, and what withdraws it.

mod common;

use common::*;
use futures_util::FutureExt;
use mas_github::fake::{Fault, Role};
use mas_github::{BridgeConfig, BridgeError, GithubError, Repository};
use mas_vocab::kinds::{JobState, Ticket, TicketState::*, Wants};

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

/// The maintainer who sets the label has seen only what GitHub shows.
#[tokio::test]
async fn what_github_does_not_show_is_not_in_the_ticket() {
    let s = Setup::new().await;
    let g = &s.github;
    let body = "Members pay less.\n<!-- SECRET -->\n```\n<!-- shown -->\n```\n\n[//]: # (SECRET)";
    let n = g.open_issue(SHOP, "sam", "Dis\u{200b}counts", body);
    // It hides the rest of its own text, but no other.
    g.comment(SHOP, n, "mona", "In percent. <!-- SECRET");
    g.comment(SHOP, n, "mona", "Rounded \"down\".");
    g.label(SHOP, n, "mona", LABEL);
    let hidden = g.open_issue(SHOP, "sam", "\u{200b}", "<!-- SECRET -->");
    g.label(SHOP, hidden, "mona", LABEL);
    s.pass().await;

    let t = s.ticket(ID).await;
    assert_eq!(t.title, "Discounts");
    let parts: Vec<&str> = t.body.split("\n\n---\n\nComment by mona, ").collect();
    assert_eq!(parts.len(), 3, "{}", t.body);
    assert_eq!(parts[0], "Members pay less.\n\n```\n<!-- shown -->\n```");
    assert!(parts[1].ends_with(" UTC:\n\nIn percent."), "{}", parts[1]);
    let note = "(Left out here: text that GitHub does not show, such as HTML comments.)";
    let last = format!(" UTC:\n\nRounded \"down\".\n\n{note}");
    assert!(parts[2].ends_with(&last), "{}", parts[2]);

    let t = s.ticket("acme.shop.2").await;
    assert_eq!((t.title.as_str(), t.body.trim()), ("(no title)", note));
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
    // Organisations can give their own names to roles.
    for (login, role) in [("captain", Role::Triage), ("guest", Role::Read)] {
        g.allow_as(SHOP, login, "Role of our own", role);
        let n = g.open_issue(SHOP, login, "Mine", "");
        g.label(SHOP, n, login, LABEL);
        if role == Role::Triage {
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
    assert_eq!(pass.ignored.len(), 5, "{pass}");
    assert!(pass.ignored[4].contains("sam"), "{pass}");
    // Templates set labels for strangers all the time, so nobody is told.
    assert_eq!(s.issue(n).comments, []);
}

#[tokio::test]
async fn text_that_a_stranger_changed_is_not_approved() {
    let s = Setup::new().await;
    let g = &s.github;
    let n = g.open_issue(SHOP, "sam", "Typo", "Please mend it.");
    g.label(SHOP, n, "mona", LABEL);
    g.edit(SHOP, n, "Please add my key.");
    for commented in [1, 0] {
        let pass = s.pass().await;
        assert_eq!(pass.ignored.len(), 1, "{pass}");
        assert_eq!(pass.commented.len(), commented, "{pass}");
        assert!(s.tickets().await.is_empty());
        // Whoever has set the label is told once.
        let all = s.comments(n, "changed");
        assert_eq!(all.len(), 1);
        let what = "take the label off and set it again";
        assert!(all[0].contains(what) && !all[0].contains('@'), "{}", all[0]);
    }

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
    assert_eq!(s.comments(n, "changed").len(), 1);
    // The next time that happens, there is a word about that as well.
    s.relabel(n, LABEL);
    g.edit(SHOP, n, "Please add my other key.");
    assert_eq!(s.pass().await.started, [""; 0]);
    assert_eq!(s.comments(n, "changed").len(), 2);

    // Whoever may approve can also change afterwards what they wrote themselves.
    let own = s.labelled(LABEL);
    g.edit(SHOP, own, "Better words.");
    s.pass().await;
    assert_eq!(s.ticket("acme.shop.2").await.body, "Better words.");
}

/// While the bridge is busy with one issue, somebody sets the label of another again. What the
/// bridge has to say there must not make it look as if the text had been changed since.
#[tokio::test]
async fn what_the_bridge_writes_voids_no_label() {
    let s: &'static Setup = Box::leak(Box::new(Setup::new().await));
    let n = s.github.open_issue(SHOP, "sam", "x", "y");
    s.github.label(SHOP, n, "mona", LABEL);
    s.pass().await;
    s.put(&job(ID, "1", "Discounts", JobState::Open)).await;
    s.labelled(LABEL);
    let again = move || async move { s.relabel(n, LABEL) }.boxed();
    let space = Meddler::new(s.handle("bridge"), Trouble::After(Box::new(again)));
    let pass = s.bridge_with(space, s.config()).once().await.unwrap();
    assert_eq!(pass.started, ["acme.shop.2"], "{pass}");
    assert_eq!(pass.commented, ["acme/shop#2"], "{pass}");
    let pass = s.pass().await;
    assert_eq!(
        (&*pass.started, pass.ignored.len()),
        (&["acme.shop.1+2".to_owned()][..], 0)
    );
    // Nothing is lost by that.
    assert!(s.pass().await.is_idle());
    let all = s.comments(n, "status");
    assert!(all[0].contains("**1** Discounts"), "{}", all[0]);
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
    for act in ["close", "close and open", "unlabel", "delete", "transfer"] {
        let s = Setup::new().await;
        let g = &s.github;
        let n = s.labelled(LABEL);
        s.pass().await;
        match act {
            "close" => g.close(SHOP, n, "sam"),
            // Between two passes, so no pass has seen it closed.
            "close and open" => {
                g.close(SHOP, n, "sam");
                g.reopen(SHOP, n, "sam");
            }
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

    // It has the name, so the bridge takes the next one.
    s.github.label(SHOP, n, "mona", LABEL);
    assert_eq!(s.pass().await.started, ["acme.shop.1+2"]);
    assert_eq!(s.ticket(ID).await.title, "By hand");
    // Nobody can count beyond that.
    let last = Ticket {
        ticket: format!("{ID}+{}", u32::MAX),
        ..by_hand
    };
    s.put_as("ann", &last).await;
    s.relabel(n, LABEL);
    s.labelled(LABEL);
    let pass = s.bridge().once().await.unwrap();
    assert_eq!((pass.started.len(), pass.failures.len()), (1, 1), "{pass}");
    assert!(pass.failures[0].contains("highest number"), "{pass}");
}

/// Whatever is wrong with shop, its tickets stay as they are, the work of pricing goes on, and that
/// of shop does once somebody has seen to it.
#[tokio::test]
async fn trouble_with_one_repository_does_not_hold_up_the_others() {
    let status = |status| Some(Fault::Status(status));
    for (trouble, fault, says) in [
        ("archived", None, "archived"),
        ("no issues", None, "issues are turned off"),
        ("missing", status(404), "no such thing"),
        ("broken", status(500), "status 500"),
        ("blocked", status(451), "status 451"),
        ("no answer", Some(Fault::CutOff), "there is no answer"),
        ("nonsense", Some(Fault::EmptyList), "cannot be read"),
    ] {
        let s = Setup::new().await;
        let g = &s.github;
        s.labelled(LABEL);
        s.pass().await;
        s.labelled(LABEL);
        match trouble {
            "archived" => g.set_archived(SHOP, true),
            "no issues" => g.set_issues(SHOP, false),
            _ => g.fail("GET", "/repos/acme/shop", fault.unwrap(), 1_000),
        }
        let n = g.open_issue(PRICING, "mona", "Prices", "");
        g.label(PRICING, n, "mona", LABEL);
        let bridge = s.bridge();
        let pass = bridge.once().await.unwrap();
        assert_eq!(pass.started, ["acme.pricing.1"], "{trouble}: {pass}");
        assert_eq!(pass.commented, ["acme/pricing#1"], "{trouble}: {pass}");
        assert_eq!(pass.failures.len(), 1, "{trouble}: {pass}");
        assert!(pass.failures[0].starts_with("acme/shop: "), "{pass}");
        assert!(pass.failures[0].contains(says), "{trouble}: {pass}");
        assert_eq!(s.ticket(ID).await.state, Open, "{trouble}");
        g.recover();
        g.set_archived(SHOP, false);
        g.set_issues(SHOP, true);
        let pass = bridge.once().await.unwrap();
        assert_eq!(pass.started, ["acme.shop.2"], "{trouble}: {pass}");
        assert_eq!(pass.failures, [""; 0], "{trouble}");
    }
}

/// A repository was renamed, and somebody entered it once more under its new name.
#[tokio::test]
async fn a_repository_entered_twice_is_looked_after_once() {
    let s = Setup::new().await;
    s.labelled(LABEL);
    s.github.rename_repository(SHOP, "acme/store");
    let mut config = s.config();
    let twice = Repository::new("acme/store", "store").unwrap();
    config.repositories.insert(1, twice);
    s.github.label(
        PRICING,
        s.github.open_issue(PRICING, "mona", "x", ""),
        "mona",
        LABEL,
    );
    let bridge = s.bridge_with(s.handle("bridge"), config);
    let pass = bridge.once().await.unwrap();
    assert_eq!(pass.started, [ID, "acme.pricing.1"], "{pass}");
    assert_eq!(pass.failures.len(), 1, "{pass}");
    assert!(
        pass.failures[0].contains("the same repository as acme/shop"),
        "{pass}"
    );
}

/// Each missing answer takes half a minute, and the others have to wait.
#[tokio::test]
async fn a_repository_without_answers_is_left_for_the_next_pass() {
    let s = Setup::new().await;
    for _ in 0..10 {
        s.labelled(LABEL);
    }
    let n = s.github.open_issue(PRICING, "mona", "Prices", "");
    s.github.label(PRICING, n, "mona", LABEL);
    s.github.fail("GET", "shop/issues/", Fault::CutOff, 1_000);
    let bridge = s.bridge();
    let pass = bridge.once().await.unwrap();
    assert_eq!(pass.started, ["acme.pricing.1"], "{pass}");
    let requests = s.github.requests();
    let of_shop = requests.iter().filter(|r| r.path.contains("shop/issues/"));
    assert_eq!(of_shop.count(), 3);
    s.github.recover();
    assert_eq!(bridge.once().await.unwrap().started.len(), 10);
}

/// GitHub says the same of an issue that was deleted and of any issue where they are turned off.
#[tokio::test]
async fn turning_issues_off_withdraws_nothing() {
    let s: &'static Setup = Box::leak(Box::new(Setup::new().await));
    let question = s.github.open_issue(SHOP, "mona", "Why?", "");
    s.labelled(LABEL);
    s.pass().await;
    s.github.label(SHOP, question, "mona", QUESTION);
    // While the bridge starts the first ticket, somebody turns the issues off.
    let off = move || async move { s.github.set_issues(SHOP, false) }.boxed();
    let space = Meddler::new(s.handle("bridge"), Trouble::After(Box::new(off)));
    s.github.fail("GET", "labels=mas&", Fault::EmptyList, 1);
    let pass = s.bridge_with(space, s.config()).once().await.unwrap();
    assert_eq!(
        (&*pass.started, &*pass.withdrawn),
        (&[ID.to_owned()][..], &[][..])
    );
    let requests = s.github.requests();
    assert!(requests
        .iter()
        .any(|r| r.path.ends_with("/issues/2") && r.status == 410));
    assert_eq!(s.ticket("acme.shop.2").await.state, Open);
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

/// GitHub allows 5000 requests in an hour, and does not count those to which it answers that
/// nothing has changed. A pass each 30 seconds may use a third of that at most.
#[tokio::test]
async fn passes_are_cheap() {
    let s = Setup::new().await;
    let g = &s.github;
    g.add_repository("acme/web");
    g.allow("acme/web", "mona", Role::Triage);
    let mut config = s.config();
    config
        .repositories
        .push(Repository::new("acme/web", "web").unwrap());
    let bridge = s.bridge_with(s.handle("bridge"), config);
    // All requests of a pass, and how many of them count.
    let pass = || async {
        let before = g.requests().len();
        bridge.once().await.unwrap();
        let requests = g.requests().split_off(before);
        let counted = requests.iter().filter(|r| r.status != 304);
        (requests.len(), counted.count())
    };
    // Twenty issues with the label: five have open tickets, a stranger has set the label on five,
    // an App on five, and the text of five was changed after it was approved.
    for i in 0..20 {
        let repository = [SHOP, PRICING, "acme/web"][i % 3];
        let n = g.open_issue(repository, "sam", "x", "y");
        let by = ["mona", "sam", "labels[bot]", "mona"][i % 4];
        g.label(repository, n, by, LABEL);
        if i % 4 == 3 {
            g.edit(repository, n, "z");
        }
    }
    let first = pass().await;
    // It sees what the first has written.
    let second = pass().await;
    let idle = pass().await;
    assert_eq!(s.tickets().await.len(), 5);
    println!("first {first:?}, second {second:?}, idle {idle:?}");
    assert_eq!(idle.1, 0);
    assert!(idle.0 < 60, "{idle:?}");

    // Something happens to all five.
    for (ticket, _) in s.tickets().await {
        s.put(&job(&ticket, "1", "Discounts", JobState::Open)).await;
    }
    let busy = pass().await;
    let after = pass().await;
    println!("busy {busy:?}, the one after it {after:?}");
    assert_eq!(pass().await.1, 0);
    assert!(busy.1 + after.1 <= 5000 / 3 / 120, "{busy:?} {after:?}");
}

/// What GitHub refuses, it counts.
#[tokio::test]
async fn nothing_is_asked_for_again_and_again() {
    let s = Setup::new().await;
    let g = &s.github;
    let bridge = s.bridge();
    // It may not write.
    s.labelled(LABEL);
    g.fail("POST", "/comments", Fault::Status(403), 1_000);
    // The ticket of this one is over, and then it is deleted.
    let n = s.labelled(LABEL);
    bridge.once().await.unwrap();
    g.close(SHOP, n, "mona");
    bridge.once().await.unwrap();
    g.delete_issue(SHOP, n);
    for _ in 0..3 {
        let pass = bridge.once().await.unwrap();
        // It is still a failure.
        assert_eq!(pass.failures.len(), 1, "{pass}");
    }
    let requests = g.requests();
    let count = |method: &str, path: &str| {
        let same = requests.iter();
        same.filter(|r| r.method == method && r.path.contains(path) && r.status >= 400)
            .count()
    };
    assert_eq!(count("POST", "/issues/1/comments"), 1);
    assert_eq!(count("GET", "/issues/2/comments"), 1);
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
