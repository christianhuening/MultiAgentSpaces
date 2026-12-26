//! What people are told before they start the bridge, or if it does nothing.

mod common;

use common::*;
use mas_github::fake::{Fault, Role};
use mas_github::{
    check, BridgeConfig, BridgeError, Check, GithubError, Repository, RepositoryCheck, Token,
};

impl Setup {
    async fn check(&self) -> Check {
        let found = check(&self.github.token(), &self.config()).await.unwrap();
        let requests = self.github.requests();
        // The GraphQL API has no other method, and is only asked for something.
        let mut others = requests.iter().filter(|r| r.method != "GET");
        assert!(others.all(|r| r.path == "/graphql"), "{requests:?}");
        found
    }

    /// What is found out about shop.
    async fn shop(&self) -> RepositoryCheck {
        let mut found = self.check().await;
        assert_eq!(found.repositories.len(), 2);
        assert_eq!(found.repositories[1].problem, None);
        found.repositories.remove(0)
    }
}

#[tokio::test]
async fn all_is_well() {
    let s = Setup::new().await;
    s.github.add_label(SHOP, "MAS");
    s.github.add_label(SHOP, "ask / mas?");
    s.github.set_scopes("read:org, repo");
    let config = BridgeConfig {
        answer_label: "ask / mas?".into(),
        ..s.config()
    };
    let found = check(&s.github.token(), &config).await.unwrap();
    assert_eq!(found.account, ACCOUNT);
    let good = RepositoryCheck {
        repository: SHOP.into(),
        realm: "shop".into(),
        problem: None,
        full_name: Some(SHOP.into()),
        issues_enabled: true,
        may_write_issues: Some(true),
        label: true,
        answer_label: true,
    };
    // A label that does not exist is no problem yet.
    let no_label = RepositoryCheck {
        repository: PRICING.into(),
        realm: "pricing".into(),
        full_name: Some(PRICING.into()),
        label: false,
        answer_label: false,
        ..good.clone()
    };
    assert_eq!(found.repositories, [good, no_label]);
}

#[tokio::test]
async fn trouble_with_one_repository_says_nothing_about_the_others() {
    for (trouble, says) in [
        ("missing", "no such thing, or that the token may not see it"),
        ("no issues", "issues are turned off"),
        ("archived", "is archived"),
        ("reader", "the role write"),
        ("triager", "the role write"),
        ("scopes", "the right to write issues"),
        ("unreadable", "Simulated failure"),
        ("broken", "status 500"),
        ("no GraphQL", "by GitHub's GraphQL API"),
    ] {
        let s = Setup::new().await;
        let g = &s.github;
        g.allow(PRICING, ACCOUNT, Role::Admin);
        match trouble {
            "missing" => g.fail("GET", "/repos/acme/shop", Fault::Status(404), 1),
            "no issues" => g.set_issues(SHOP, false),
            "archived" => g.set_archived(SHOP, true),
            "reader" => g.allow(SHOP, ACCOUNT, Role::Read),
            "triager" => g.allow(SHOP, ACCOUNT, Role::Triage),
            "unreadable" => g.fail("GET", "acme/shop/issues", Fault::Status(403), 1),
            "broken" => g.fail("GET", "/labels/", Fault::Status(500), 1),
            // This is about the token, so it is the same everywhere.
            "no GraphQL" => {
                g.allow_graphql(false);
                g.open_issue(SHOP, "sam", "x", "y");
                for r in s.check().await.repositories {
                    let problem = r.problem.unwrap();
                    assert!(problem.contains(says), "{problem}");
                }
                continue;
            }
            _ => {
                g.set_scopes("read:user");
                let found = s.check().await;
                for r in found.repositories {
                    assert_eq!(r.may_write_issues, Some(false));
                    assert!(r.problem.unwrap().contains(says));
                }
                continue;
            }
        }
        let shop = s.shop().await;
        let problem = shop.problem.unwrap();
        assert!(problem.contains(says), "{trouble}: {problem}");
        assert_eq!(
            shop.issues_enabled,
            !["missing", "no issues"].contains(&trouble)
        );
        if ["no issues", "archived", "reader"].contains(&trouble) {
            assert_eq!(shop.may_write_issues, Some(false), "{trouble}");
        }
    }
}

#[tokio::test]
async fn what_github_does_not_say_stays_open() {
    // A token of the newer sort.
    let s = Setup::new().await;
    assert_eq!(s.shop().await.may_write_issues, None);

    let s = Setup::app("mas-app[bot]").await;
    let with = |account: Option<&str>| BridgeConfig {
        account: account.map(str::to_owned),
        ..s.config()
    };
    let token = s.github.token();
    let found = check(&token, &with(Some("Mas-App[bot]"))).await.unwrap();
    assert_eq!(found.account, "mas-app[bot]");
    for r in found.repositories {
        assert_eq!((r.problem, r.may_write_issues), (None, None));
    }
    for (account, says) in [(None, "Enter the name"), (Some("mas-app"), "mas-app[bot]")] {
        match check(&token, &with(account)).await {
            Err(BridgeError::Config(why)) => assert!(why.contains(says), "{why}"),
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn a_repository_has_another_name_now() {
    let s = Setup::new().await;
    s.github.rename_repository(SHOP, "acme/store");
    let shop = s.shop().await;
    assert_eq!(shop.problem, None);
    assert_eq!(shop.full_name.as_deref(), Some("acme/store"));

    // Entered under both names.
    let mut config = s.config();
    let again = Repository::new("acme/store", "store").unwrap();
    config.repositories.push(again);
    let found = check(&s.github.token(), &config).await.unwrap();
    let problems = found.repositories.iter().map(|r| r.problem.as_deref());
    let problems: Vec<_> = problems.collect();
    assert_eq!(problems[..2], [None, None]);
    assert!(problems[2]
        .unwrap()
        .contains("same repository as acme/shop"));
}

#[tokio::test]
async fn nothing_works_with_a_bad_token() {
    let s = Setup::new().await;
    let token = Token::new("ghp_wrong").unwrap();
    let e = check(&token, &s.config()).await.unwrap_err();
    assert!(matches!(e, BridgeError::Github(GithubError::Unauthorized)));
    assert!(!format!("{e} {e:?}").contains("ghp_wrong"));
    // Neither does it without a repository.
    let none = BridgeConfig {
        repositories: vec![],
        ..s.config()
    };
    let e = check(&s.github.token(), &none).await.unwrap_err();
    assert!(matches!(e, BridgeError::Config(_)));
}
