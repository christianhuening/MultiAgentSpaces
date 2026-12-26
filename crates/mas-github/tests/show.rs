//! What the bridge writes on GitHub, and that it writes it once.

mod common;

use std::time::{Duration, Instant};

use common::*;
use futures_util::FutureExt;
use mas_github::fake::Fault;
use mas_github::{BridgeConfig, BridgeError, GithubError};
use mas_vocab::kinds::{FollowUp, FollowUpState, Job, JobResult, JobState, TicketState::*, Wants};
use tokio_util::sync::CancellationToken;

const ID: &str = "acme.shop.1";

#[tokio::test]
async fn one_comment_follows_the_work_until_the_issue_is_closed() {
    let s = Setup::new().await;
    let n = s.labelled(LABEL);
    s.pass().await;
    let status = || {
        let mut all = s.comments(n, "status");
        assert_eq!(all.len(), 1);
        all.remove(0)
    };
    assert!(status().contains("about to work"), "{}", status());

    let first = Job {
        needs: vec!["2".into()],
        ..job(ID, "1", "Discounts", JobState::Waiting)
    };
    let first = s.put(&first).await;
    let second = Job {
        realm: "pricing".into(),
        ..job(ID, "2", "Prices", JobState::Open)
    };
    let second = s.put(&second).await;
    s.pass().await;
    let text = status();
    assert!(text.contains("0 of 2 jobs are done"), "{text}");
    assert!(
        text.contains("- [ ] **1** Discounts (shop): waits for 2\n"),
        "{text}"
    );
    assert!(
        text.contains("- [ ] **2** Prices (pricing): in work (tests)"),
        "{text}"
    );

    let done = Job {
        result: job(ID, "2", "", JobState::Done).result,
        ..second.with_state(JobState::Done)
    };
    s.replace(&second, &done).await;
    s.replace(&first, &job(ID, "1", "Discounts", JobState::Done))
        .await;
    s.set(ID, Done).await;
    let pass = s.pass().await;
    assert_eq!((pass.commented.len(), pass.closed.len()), (1, 1), "{pass}");
    let text = status();
    assert!(text.contains("**Done.**"), "{text}");
    let link = format!(
        "- [x] **2** Prices (pricing): done with acme/pricing@{}",
        commit('a')
    );
    assert!(text.contains(&link), "{text}");
    let issue = s.issue(n);
    assert_eq!(
        (issue.is_open, issue.reason.as_deref()),
        (false, Some("completed"))
    );
    assert_eq!(issue.comments.len(), 1);

    assert!(s.pass().await.is_idle());
    // Whoever opens it again has a reason.
    s.github.reopen(SHOP, n, "sam");
    assert!(s.pass().await.is_idle());
    assert!(s.issue(n).is_open);
}

#[tokio::test]
async fn a_failed_job_calls_for_a_person_once() {
    let s = Setup::new().await;
    let n = s.labelled(LABEL);
    s.pass().await;
    let failed = s.put(&job(ID, "1", "Discounts", JobState::Failed)).await;
    for _ in 0..2 {
        s.pass().await;
        let all = s.comments(n, "failed");
        assert_eq!(all.len(), 1);
        assert!(all[0].contains("The unit is not known."), "{}", all[0]);
        assert!(all[0].contains("take the label `mas` off"), "{}", all[0]);
    }
    assert!(s.comments(n, "status")[0].contains("without a person"));
    // An owner gave it another try, which failed as well.
    let open = s.replace(&failed, &failed.with_state(JobState::Open)).await;
    s.pass().await;
    let again = Job {
        why: Some("Still not.".into()),
        ..open.with_state(JobState::Failed)
    };
    s.replace(&open, &again).await;
    s.pass().await;
    assert_eq!(s.comments(n, "failed").len(), 2);
    assert!(s.issue(n).is_open);
}

#[tokio::test]
async fn an_answer_is_a_comment_of_its_own() {
    let s = Setup::new().await;
    let n = s.labelled(QUESTION);
    s.pass().await;
    let answer = Job {
        wants: Wants::Answer,
        role: mas_trust::TaskRole::Answer,
        result: Some(JobResult {
            summary: "Because of @sam:\n\n```\nx <!--".into(),
            commit: None,
        }),
        ..job(ID, "1", "Why?", JobState::Done)
    };
    s.put(&answer).await;
    s.set(ID, Done).await;
    // The issue is closed last, so that nothing is missing if the bridge stops before.
    s.github.fail("PATCH", "/issues/1", Fault::Status(500), 1);
    let pass = s.bridge().once().await.unwrap();
    assert_eq!((pass.closed.len(), pass.failures.len()), (0, 1), "{pass}");
    assert_eq!(s.pass().await.closed.len(), 1);
    let all = s.comments(n, "answer");
    assert_eq!(all.len(), 1);
    assert!(
        all[0].contains("Because of @&#8203;sam:\n\n```\nx <!--\n```\n\n---\n"),
        "{}",
        all[0]
    );
}

#[tokio::test]
async fn an_issue_is_closed_only_for_the_approval_that_is_done() {
    for act in ["again", "off", "closed and opened"] {
        let s = Setup::new().await;
        let n = s.labelled(LABEL);
        s.pass().await;
        s.put(&job(ID, "1", "Discounts", JobState::Done)).await;
        s.set(ID, Done).await;
        match act {
            "again" => s.relabel(n, LABEL),
            "off" => s.github.unlabel(SHOP, n, "mona", LABEL),
            _ => {
                s.github.close(SHOP, n, "mona");
                s.github.reopen(SHOP, n, "mona");
            }
        }
        let pass = s.pass().await;
        assert!(s.issue(n).is_open, "{act}");
        assert_eq!(pass.started.len(), usize::from(act == "again"), "{act}");
        assert!(s.comments(n, "status")[0].contains("**Done.**"), "{act}");
    }
}

#[tokio::test]
async fn a_withdrawn_ticket_says_so_if_it_has_said_anything() {
    let s = Setup::new().await;
    let n = s.labelled(LABEL);
    s.pass().await;
    s.github.close(SHOP, n, "mona");
    s.pass().await;
    let text = &s.comments(n, "status")[0];
    assert!(text.contains("do not work on this any more"), "{text}");

    // Started, but nothing written yet.
    let other = s.labelled(LABEL);
    let no = Fault::Status(500);
    s.github.fail("POST", "/comments", no, 1);
    s.bridge().once().await.unwrap();
    s.github.unlabel(SHOP, other, "mona", LABEL);
    assert_eq!(s.pass().await.withdrawn.len(), 1);
    assert_eq!(s.issue(other).comments, []);
}

/// The answer to a change is lost, after it was made. Nothing is written twice.
#[tokio::test]
async fn a_lost_answer_doubles_nothing() {
    let s = Setup::new().await;
    let n = s.labelled(QUESTION);
    s.github.fail("POST", "", Fault::LostAnswer, 1);
    let lossy = |method: &str| s.github.fail(method, "", Fault::LostAnswer, 1);
    assert_eq!(s.bridge().once().await.unwrap().failures.len(), 1);
    s.pass().await;
    assert_eq!(s.comments(n, "status").len(), 1);

    s.put(&follow_up(ID, 1, "Rounding")).await;
    lossy("POST");
    lossy("PATCH");
    let pass = s.bridge().once().await.unwrap();
    assert_eq!((pass.filed.len(), pass.failures.len()), (0, 2), "{pass}");
    let pass = s.pass().await;
    assert_eq!(pass.filed.len(), 1, "{pass}");
    assert_eq!(s.github.issues(PRICING).len(), 1);

    let done = Job {
        wants: Wants::Answer,
        role: mas_trust::TaskRole::Answer,
        ..job(ID, "1", "Why?", JobState::Done)
    };
    s.put(&done).await;
    s.set(ID, Done).await;
    for _ in 0..3 {
        lossy("POST");
        lossy("PATCH");
        s.bridge().once().await.unwrap();
    }
    s.github.recover();
    assert!(s.pass().await.is_idle());
    let issue = s.issue(n);
    assert_eq!((issue.is_open, issue.comments.len()), (false, 2));
}

#[tokio::test]
async fn a_follow_up_gets_one_issue() {
    let s = Setup::new().await;
    let n = s.labelled(LABEL);
    s.pass().await;
    let wanted = s.put(&follow_up(ID, 1, "Round once")).await;
    let elsewhere = FollowUp {
        realm: "nowhere".into(),
        ..follow_up(ID, 2, "Not here")
    };
    s.put(&elsewhere).await;
    // Somebody copies the mark, which anybody can see.
    let copy = format!("<!-- mas:follow-up {ID}/1 -->");
    s.github.open_issue(PRICING, "sam", "Mine", &copy);

    // The bridge crashes after the issue is opened, before the space knows.
    let bridge = s.bridge_with(Meddler::new(s.handle("bridge"), Trouble::Lost), s.config());
    assert!(matches!(bridge.once().await, Err(BridgeError::Vocab(_))));
    // Somebody closes it at once.
    s.github.close(PRICING, 2, "mona");
    let pass = s.pass().await;
    assert_eq!(pass.filed.len(), 1, "{pass}");

    let issues = s.github.issues(PRICING);
    assert_eq!(issues.len(), 2);
    let issue = &issues[1];
    assert_eq!((&*issue.title, &*issue.author), ("Round once", ACCOUNT));
    assert_eq!(issue.labels, [""; 0]);
    assert!(issue.body.contains("Prices are rounded twice."));
    assert!(
        issue.body.contains("while working on acme/shop#1,"),
        "{}",
        issue.body
    );
    let all = s.all::<FollowUp>().await;
    let filed = all.iter().find(|f| f.number == wanted.number).unwrap();
    assert_eq!(filed.state, FollowUpState::Filed);
    let url = filed.url.clone().unwrap();
    assert!(url.ends_with("/acme/pricing/issues/2"));
    let text = &s.comments(n, "status")[0];
    assert!(text.contains(&format!("- [Round once](<{url}>)")), "{text}");
    assert!(text.contains("- Not here (nowhere)"), "{text}");
    assert!(s.pass().await.is_idle());
}

#[tokio::test]
async fn nothing_is_opened_for_a_withdrawn_ticket() {
    let s = Setup::new().await;
    let n = s.labelled(LABEL);
    s.pass().await;
    s.put(&follow_up(ID, 1, "Round once")).await;
    s.github.close(SHOP, n, "mona");
    s.pass().await;
    assert_eq!(s.github.issues(PRICING), []);
}

/// While one bridge has looked for the issue and opened its own, another has recorded a different
/// one.
#[tokio::test]
async fn a_surplus_issue_is_closed() {
    let s = Setup::new().await;
    s.labelled(LABEL);
    s.pass().await;
    let wanted = s.put(&follow_up(ID, 1, "Round once")).await;
    let filed = FollowUp {
        state: FollowUpState::Filed,
        url: Some("http://github.example/acme/pricing/issues/7".into()),
        ..wanted.item.clone()
    };
    let other = s.handle("flow");
    let faster = async move {
        let done = mas_vocab::transition(&other, &wanted, &filed, NOW).await;
        assert!(done.unwrap().is_some());
    };
    let trouble = Trouble::After(Box::new(|| faster.boxed()));
    let bridge = s.bridge_with(Meddler::new(s.handle("bridge"), trouble), s.config());
    let pass = bridge.once().await.unwrap();
    assert_eq!(pass.failures, [""; 0]);
    let issues = s.github.issues(PRICING);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].reason.as_deref(), Some("not_planned"));
}

/// Whatever two bridges do at the same time, in the end everything is there once.
#[tokio::test]
async fn two_bridges_at_the_same_time() {
    for round in 0..5 {
        let s = Setup::new().await;
        let n = s.labelled(LABEL);
        let (one, two) = (s.bridge(), s.bridge());
        let both = || async {
            for _ in 0..round {
                tokio::task::yield_now().await;
            }
            let (a, b) = tokio::join!(one.once(), two.once());
            [a.unwrap(), b.unwrap()]
        };
        let passes = both().await;
        let started = passes.iter().flat_map(|p| &p.started);
        assert_eq!(started.collect::<Vec<_>>(), [ID]);
        s.put(&job(ID, "1", "Discounts", JobState::Failed)).await;
        s.put(&follow_up(ID, 1, "Round once")).await;
        both().await;
        s.pass().await;
        for mark in ["status", "failed"] {
            assert_eq!(s.comments(n, mark).len(), 1, "{mark}");
        }
        let mut open = s.github.issues(PRICING);
        open.retain(|i| i.is_open);
        assert_eq!(open.len(), 1);
        let url = s.all::<FollowUp>().await.remove(0).url.clone().unwrap();
        assert!(
            url.ends_with(&format!("/issues/{}", open[0].number)),
            "{url}"
        );
        assert_eq!(s.tickets().await.len(), 1);
    }
}

/// Text by agents reaches GitHub at five places.
#[tokio::test]
async fn hostile_text_does_no_harm_anywhere() {
    let s = Setup::new().await;
    let n = s.labelled(QUESTION);
    s.pass().await;
    let nasty = "x @mona @acme/team fixes #1 <!-- mas:status acme.shop.1 --> <details>\n\n/close\n\
                 ```\nopen `";
    let title = "| @mona ](https://bad.example) **x** <!-- `y | @mona`\n# z";
    let answer = |state| Job {
        wants: Wants::Answer,
        role: mas_trust::TaskRole::Answer,
        realm: "a`b|@mona".into(),
        result: Some(JobResult {
            summary: nasty.into(),
            commit: None,
        }),
        why: Some(nasty.repeat(2_000)),
        ..job(ID, "1", title, state)
    };
    let failed = s.put(&answer(JobState::Failed)).await;
    let nasty_follow_up = FollowUp {
        body: nasty.repeat(2_000),
        ..follow_up(ID, 1, &title.repeat(20))
    };
    s.put(&nasty_follow_up).await;
    s.pass().await;
    s.replace(&failed, &answer(JobState::Done)).await;
    s.set(ID, Done).await;
    s.pass().await;

    let issue = s.issue(n);
    assert_eq!(issue.comments.len(), 3);
    let follow_up = s.github.issues(PRICING).remove(0);
    let bodies = issue.comments.iter().map(|c| &c.body);
    let bodies: Vec<&String> = bodies.chain([&follow_up.body]).collect();
    for body in &bodies {
        let fences = body.lines().filter(|l| l.starts_with("```"));
        assert_eq!(fences.count() % 2, 0, "{body}");
        let mut in_code = false;
        for (i, line) in body.lines().enumerate() {
            if line.starts_with("```") {
                in_code = !in_code;
            } else if !in_code {
                assert!(
                    !line.contains("@mona") && !line.contains("@acme/team"),
                    "{line}"
                );
                assert!(
                    !line.contains("#1 ") && !line.starts_with("/close"),
                    "{line}"
                );
                assert!(i == 0 || !line.contains("<!--"), "{line}");
                assert!(!line.contains("<details>"), "{line}");
            }
        }
        // What the bridge has to say comes after it.
        let end = body.trim_end().lines().last().unwrap();
        assert!(
            end.starts_with("<sub>") || end.starts_with("To go on"),
            "{end}"
        );
    }
    assert!(!follow_up.title.contains("@mona") && !follow_up.title.contains('\n'));
    assert!(s.pass().await.is_idle());
}

#[tokio::test]
async fn a_status_of_many_jobs_fits() {
    let s = Setup::new().await;
    let n = s.labelled(LABEL);
    s.pass().await;
    for i in 1..=120 {
        let title = "@a ".repeat(300);
        s.put(&job(ID, &i.to_string(), &title, JobState::Open))
            .await;
    }
    s.pass().await;
    let text = s.comments(n, "status").remove(0);
    assert!(
        text.contains(" more\n\n<sub>"),
        "{}",
        &text[text.len() - 200..]
    );
}

/// Otherwise the bridge would not find what it wrote, and write it again in each pass.
#[tokio::test]
async fn the_account_has_to_be_known() {
    let s = Setup::new().await;
    let n = s.labelled(LABEL);
    let with = |account: Option<&str>| BridgeConfig {
        account: account.map(str::to_owned),
        ..s.config()
    };
    let once = |account: Option<&'static str>| {
        let bridge = s.bridge_with(s.handle("bridge"), with(account));
        async move { bridge.once().await }
    };
    let wrong = once(Some("mona")).await;
    assert!(matches!(wrong, Err(BridgeError::Config(_))), "{wrong:?}");
    assert_eq!(s.tickets().await.len(), 0);
    assert!(once(Some("MAS-Bridge")).await.is_ok());

    // GitHub does not tell Apps who they are.
    s.github.is_app();
    let unknown = once(None).await;
    assert!(
        matches!(unknown, Err(BridgeError::Config(_))),
        "{unknown:?}"
    );
    assert!(once(Some(ACCOUNT)).await.unwrap().is_idle());
    s.github.delete_comment(SHOP, n, s.issue(n).comments[0].id);
    for _ in 0..3 {
        let wrong = once(Some("other")).await;
        assert!(matches!(wrong, Err(BridgeError::Config(_))), "{wrong:?}");
    }
    assert!(s.issue(n).comments.len() <= 3);
}

#[tokio::test]
async fn an_app_under_a_wrong_name_writes_one_comment() {
    let s = Setup::app("mas-app[bot]").await;
    let n = s.labelled(LABEL);
    let config = BridgeConfig {
        account: Some("mas-app".into()),
        ..s.config()
    };
    for _ in 0..3 {
        let bridge = s.bridge_with(s.handle("bridge"), config.clone());
        match bridge.once().await {
            Err(BridgeError::Config(why)) => assert!(why.contains("mas-app[bot]"), "{why}"),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(s.issue(n).comments.len(), 1);
}

#[tokio::test]
async fn it_runs_until_it_is_told_to_stop() {
    let s = Setup::new().await;
    let config = BridgeConfig {
        poll: Duration::from_secs(60),
        ..s.config()
    };
    let n = s.labelled(LABEL);
    // A limit is waited out, though the next pass would be due.
    s.github.fail("GET", "/user", Fault::Limit(1), 1);
    let quick = s.bridge();
    let cancel = CancellationToken::new();
    let began = Instant::now();
    let run = quick.run(cancel.clone());
    let look = async {
        while s.comments(n, "status").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(began.elapsed().as_millis() >= 1_000);
        assert_eq!(s.github.requests()[1].path, "/user");
        cancel.cancel();
    };
    let (ended, ()) = tokio::join!(run, look);
    ended.unwrap();

    // It does not wait for the next pass once the space changes, and ends while it waits.
    let slow = s.bridge_with(s.handle("bridge"), config);
    let cancel = CancellationToken::new();
    let run = slow.run(cancel.clone());
    let look = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = s.github.requests().len();
        s.put(&job(ID, "1", "Discounts", JobState::Open)).await;
        let mut waited = 0;
        while s.github.requests().len() == before {
            // A second that is over at once.
            tokio::time::pause();
            tokio::time::sleep(Duration::from_secs(1)).await;
            tokio::time::resume();
            tokio::time::sleep(Duration::from_millis(20)).await;
            waited += 1;
        }
        assert!(waited < 55, "{waited}");
        cancel.cancel();
    };
    let (ended, ()) = tokio::join!(run, look);
    ended.unwrap();

    // The hub does not let this one write tickets. Trying again does not help.
    s.labelled(LABEL);
    let stranger = s.bridge_with(s.handle("agent"), s.config());
    let ended = stranger.run(CancellationToken::new()).await;
    assert!(matches!(ended, Err(BridgeError::Vocab(_))), "{ended:?}");
}

#[tokio::test]
async fn a_token_that_is_revoked_changes_nothing_and_is_not_shown() {
    let s = Setup::new().await;
    s.labelled(LABEL);
    let bridge = s.bridge();
    bridge.once().await.unwrap();
    s.github.revoke_token();
    let e = bridge.once().await.unwrap_err();
    assert!(matches!(e, BridgeError::Github(GithubError::Unauthorized)));
    assert!(e.is_temporary() && !format!("{e} {e:?}").contains("simulated-token"));
    assert_eq!(s.tickets().await, [(ID.to_owned(), Open)]);
}
