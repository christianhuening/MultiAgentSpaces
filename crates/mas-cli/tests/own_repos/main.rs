//! A group with repositories of its own, from an empty directory to the finished removal:
//! every step is a command as somebody would type it, every actor a process of its own.
//!
//! The provider `catalog` and the consumer `invoice` belong to ann, the consumer `shop` to
//! ben, who made his keys himself. The contract is `price`, whose field `cents` gives way to
//! `amount`.
#![cfg(unix)]

mod go;
mod group;
mod links;
mod stuck;
mod tickets;
mod whole;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use group::{code, own_files, said, Group, A_MINUTE};
use mas_cli::setup::Manifest;
use mas_cli::{evidence, Participant, Profile};
use mas_core::{OutOpts, Step, Template, Tuple};
use mas_trust::{sign_statement, Audience, DsseEnvelope, KeyPair, Statement, TaskRole, Verifier};
use mas_vocab::kinds::{IssueState, OpenTo, Problem, Task, TaskBrief, TrustPolicy};
use mas_vocab::{Dependencies, Kind};

const PROPOSE: [&str; 9] = [
    "propose",
    "--contract",
    "price",
    "--place",
    "contract/price.json",
    "--expand-kit",
    "price-new",
    "--expand-kit",
    "price-old",
];

impl Group {
    fn publish_kits(&self) {
        self.publish_kits_as("");
    }

    /// The same with something after their names.
    fn publish_kits_as(&self, version: &str) {
        for (name, role) in [
            ("price-old", "old-shape"),
            ("price-new", "new-shape"),
            ("price-cents-gone", "removal"),
        ] {
            let dir = self.given("kits").join(name);
            let kit = [
                "kit",
                "publish",
                dir.to_str().unwrap(),
                "--realm",
                "catalog",
                "--name",
                &format!("{name}{version}"),
                "--role",
                role,
            ];
            let kit = self.json("owner-ann", &kit);
            assert_eq!(kit["created"], true);
            assert_eq!(kit["warnings"].as_array().unwrap().len(), 0, "{kit}");
        }
    }

    fn propose(&self, more: &[&str]) -> std::process::Output {
        let new = self.given("price-new.json");
        let args = [&PROPOSE[..], &["--new", new.to_str().unwrap()], more].concat();
        self.run("owner-ann", &args)
    }

    /// Somebody has closed a problem that is not there yet, and so has its dedup key.
    fn squat(&self, key: &str) {
        let closed = Problem {
            key: key.into(),
            state: IssueState::Closed,
            text: "never mind".into(),
        };
        let closed = closed.to_tuple("dev").unwrap();
        let closed = Step::new().out_with(closed, OutOpts::new().dedup(key));
        self.step("agent-ben", &closed);
    }

    /// Whether the removal of the old behaviour is merged.
    fn is_finished(&self) -> bool {
        let found = self.json("admin", &["scan", "merge-record", "role=contract"]);
        !found["tuples"].as_array().unwrap().is_empty()
    }
}

#[test]
fn from_an_empty_directory_to_the_finished_removal() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    let again = g.mas(&["init", "space.toml", "--out", "setup"]);
    assert_eq!(code(&again), 1);
    assert!(said(&again).contains("nothing is ever overwritten"));

    // What an agent may use up is said where it can be limited, and what tests get where that
    // can be changed.
    let with_examples = |file: &str, table: &str| -> Profile {
        let text = std::fs::read_to_string(g.path(file)).unwrap();
        let examples = text.split_once(&format!("\n# {table}\n")).unwrap().1;
        let examples = examples.replace("# ", "");
        std::fs::write(
            g.path("setup/example.toml"),
            format!("{text}\n{table}\n{examples}"),
        )
        .unwrap();
        let path = g.path("setup/example.toml");
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
        let profile = Profile::load(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        profile
    };
    let worker = with_examples("setup/people/ann/agent.toml", "[worker]").worker;
    assert_eq!(worker.max_turns, Some(100));
    let set = (worker.max_wall_clock, worker.max_budget_usd);
    assert!(matches!(set, (Some(_), Some(_))), "{set:?}");
    assert!(worker.go.is_some() && worker.test_env.is_some_and(|env| env.len() == 1));
    let runner = with_examples("setup/runner/runner.toml", "[runner]").runner;
    assert!(runner.go.is_some() && runner.test_path.is_some() && runner.run_timeout.is_some());
    // A test that has time to pass there has it with the agent, too.
    assert_eq!(worker.run_timeout, runner.run_timeout);
    assert!(runner.version_patience.is_some());
    let flow = with_examples("setup/operator/flow.toml", "[flow]").flow;
    let set = (flow.max_jobs, flow.max_depth, flow.max_follow_ups);
    assert!(matches!(set, (Some(_), Some(_), Some(_))), "{set:?}");
    let merge = with_examples("setup/merge/shop/merge.toml", "[merge]").merge;
    // They count the same rounds.
    assert_eq!(flow.max_rounds, merge.max_rounds);
    let set = (merge.max_rounds, merge.stuck_after, merge.stuck_tries);
    assert!(matches!(set, (Some(_), Some(_), Some(_))), "{set:?}");
    let set = [runner.go_env, runner.test_env].map(|env| env.unwrap().len());
    assert_eq!(set, [1, 1]);
    let owner = std::fs::read_to_string(g.path("setup/people/ann/owner.toml")).unwrap();
    assert!(!owner.contains("[worker]"));

    // Before the hub runs, and before anything is in the space.
    let doctor = ["doctor", "--claude-bin"];
    let claude = own_files().join("agents/fake-claude.sh");
    let doctor = [&doctor[..], &[claude.to_str().unwrap()]].concat();
    let ill = g.run("agent-ben", &doctor);
    assert_eq!(code(&ill), 1);
    assert!(
        said(&ill).contains("FAILED   hub: space unavailable"),
        "{}",
        said(&ill)
    );
    let early = g.mas(&["apply", "space.toml", "--dir", "setup"]);
    assert_eq!(code(&early), 1);
    assert!(
        said(&early).contains("Is the hub running? mas serve"),
        "{}",
        said(&early)
    );
    g.serve();
    let ill = g.run("agent-ben", &doctor);
    assert_eq!(code(&ill), 1);
    assert!(
        said(&ill).contains("FAILED   trust policy"),
        "{}",
        said(&ill)
    );

    // The admin and ann apply their parts here, ben his at home.
    std::fs::rename(g.path("setup/people/ben"), g.path("ben/mas")).unwrap();
    let applied = g.ok_json(&["apply", "space.toml", "--dir", "setup"]);
    assert_eq!(applied["done"].as_array().unwrap().len(), 7, "{applied}");
    let left = applied["left"][0].as_str().unwrap();
    assert!(left.starts_with("owner-ben: apply shop"), "{left}");
    let mine = g.json("owner-ben", &["apply", "space.toml"]);
    assert_eq!(mine["done"].as_array().unwrap().len(), 3, "{mine}");
    // Again changes nothing.
    let info = g.json("admin", &["info"]);
    for applied in [
        g.ok_json(&["apply", "space.toml", "--dir", "setup"]),
        g.json("owner-ben", &["apply", "space.toml"]),
    ] {
        let done = applied["done"].as_array().unwrap();
        assert!(done.iter().all(|c| c["changed"] == false), "{applied}");
    }
    assert_eq!(g.json("admin", &["info"])["rev"], info["rev"]);

    for who in g.everybody() {
        let healthy = g.run(&who, &doctor);
        assert_eq!(code(&healthy), 0, "{who}: {}", said(&healthy));
        for realm in ["catalog", "invoice", "shop"] {
            // The runner tries what it will have to run.
            let tried = said(&healthy).contains(&format!("tests of {realm} with price: "));
            assert_eq!(tried, who == "runner", "{who}: {}", said(&healthy));
        }
    }

    g.publish_kits();
    let refused = g.propose(&[]);
    assert_eq!(code(&refused), 1);
    assert!(
        said(&refused).contains("will never merge the removal"),
        "{}",
        said(&refused)
    );
    let removal = ["--removal-kit", "price-cents-gone"];
    let done = g.propose(&removal);
    assert_eq!(code(&done), 0, "{}", said(&done));
    assert!(
        said(&done).contains("If tests of realm catalog itself"),
        "{}",
        said(&done)
    );

    g.start(&[
        "flow",
        "runner",
        "merge-catalog",
        "merge-invoice",
        "merge-shop",
    ]);
    g.worker("ann", &["expand", "adapt", "contract"]);
    g.worker("ben", &["adapt"]);
    g.until("the removal is merged", A_MINUTE, Group::is_finished);
    g.stop_actors();

    let now = |realm: &str, file: &str| g.file_on_main(realm, file);
    assert!(!now("catalog", "prices/__init__.py").contains("cents\""));
    assert!(now("catalog", "contract/price.json").contains("amount"));
    assert!(now("invoice", "invoice/__init__.py").contains("Decimal"));
    assert!(now("shop", "shop/__init__.py").contains("Decimal"));
    assert_eq!(g.json("admin", &["problem", "list"]), serde_json::json!([]));

    let bundle = g.path("price.bundle.json");
    let bundle = bundle.to_str().unwrap();
    let export = ["evidence", "export", "price", "-o", bundle];
    assert_eq!(code(&g.run("owner-ann", &export)), 0);
    g.ok(&[
        "evidence",
        "verify",
        bundle,
        "--root",
        "setup/root.pub.json",
    ]);
    g.nothing_has_leaked();
}

/// Whoever has handed everything out and removed it keeps three things, and is told which.
#[test]
fn what_has_to_stay_is_said_and_is_enough_for_somebody_to_join() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    let made = g.ok(&["init", "space.toml", "--out", "setup"]);
    let hand_out = std::fs::read_to_string(g.path("setup/HANDOUT.txt")).unwrap();
    for text in [made, hand_out] {
        let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let says = "hub/server.toml, operator/ and root.pub.json: mas reissue and mas apply need";
        assert!(words.contains(says), "{text}");
    }
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);

    let kept = [
        "setup/hub/server.toml",
        "setup/operator/admin.toml",
        "setup/operator/trust-policy.json",
        "setup/operator/flow.toml",
        "setup/root.pub.json",
        "setup/root/root.json",
    ];
    let keep = g.path("kept");
    for file in kept {
        std::fs::create_dir_all(keep.join(file).parent().unwrap()).unwrap();
        std::fs::copy(g.path(file), keep.join(file)).unwrap();
    }
    std::fs::rename(g.path("setup"), g.path("handed-out")).unwrap();
    std::fs::rename(keep.join("setup"), g.path("setup")).unwrap();
    g.append("space.toml", "[[people]]\nname = \"cara\"\n");

    let reissue = ["reissue", "space.toml", "--dir", "setup"];
    let needed = [
        (
            "setup/root.pub.json",
            "everybody who checks evidence has it",
        ),
        ("setup/hub/server.toml", "it is on the machine of the hub"),
        (
            "setup/operator/trust-policy.json",
            "whoever runs the space has it",
        ),
    ];
    let mut missing = Vec::new();
    for (file, who) in needed {
        std::fs::rename(g.path(file), g.path(file).with_extension("away")).unwrap();
        missing.push((file, who));
        let output = g.mas(&reissue);
        assert_eq!(code(&output), 1);
        let text = said(&output);
        for (file, who) in &missing {
            assert!(text.contains(&format!("{file} ({who})")), "{file}: {text}");
        }
        let says = "mas reissue needs what mas init or the last mas reissue wrote";
        assert!(text.contains(says) && !text.contains("os error"), "{text}");
    }
    for (file, _) in needed {
        std::fs::rename(g.path(file).with_extension("away"), g.path(file)).unwrap();
    }
    let issued = g.ok_json(&reissue);
    assert_eq!(issued["version"], 2, "{issued}");
    assert!(g.path("setup/people/cara/agent.toml").exists());
    assert!(!g.path("setup/people/ann").exists());
    g.crash_hub();
    // Its database stays where it is.
    for file in [
        "space.sqlite",
        "space.sqlite-wal",
        "space.sqlite-shm",
        "blobs",
    ] {
        let from = g.path("handed-out/hub").join(file);
        if from.exists() {
            std::fs::rename(from, g.path("setup/hub").join(file)).unwrap();
        }
    }
    g.serve();
    let applied = g.ok_json(&["apply", "space.toml", "--dir", "setup"]);
    let trust = applied["done"].to_string();
    assert!(trust.contains("trust policy"), "{applied}");
}

#[test]
fn people_join_and_keys_are_revoked() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);

    // As told: ben has got his files, and the root key goes offline.
    std::fs::rename(g.path("setup/people/ben"), g.path("ben/mas")).unwrap();
    std::fs::rename(g.path("setup/root/root.json"), g.path("offline.json")).unwrap();
    let agent_of_ann = std::fs::read_to_string(g.path("setup/people/ann/agent.toml")).unwrap();

    // cara joins with a repository.
    g.repository("kiosk", "repos/shop");
    g.append(
        "space.toml",
        &format!(
            "[[people]]\nname = \"cara\"\n[[realms]]\nname = \"kiosk\"\nowner = \"cara\"\n\
         repo = \"{}\"\nconsumes = [\"price\"]\n",
            g.path("git/kiosk.git").display()
        ),
    );
    let reissue = ["reissue", "space.toml", "--dir", "setup"];
    let output = g.mas(&reissue);
    assert_eq!(code(&output), 1);
    assert!(said(&output).contains("say where it is with --root-key"));
    let reissue = [&reissue[..], &["--root-key", "offline.json"]].concat();
    let issued = g.ok_json(&reissue);
    assert_eq!(issued["version"], 2);
    let nothing = g.ok_json(&reissue);
    assert_eq!(nothing["changes"], serde_json::json!([]));

    // The hub does not know her before it has read its new configuration.
    let early = g.mas(&["apply", "space.toml", "--dir", "setup"]);
    assert_eq!(code(&early), 1);
    assert!(
        said(&early).contains("owner-cara")
            && said(&early).contains("The hub has to be started again"),
        "{}",
        said(&early)
    );
    g.serve();
    // Her part waits for the trust policy that has her key.
    let early = g.run("owner-cara", &["apply", "space.toml"]);
    assert_eq!(code(&early), 1);
    assert!(
        said(&early).contains("the admin has to publish it first"),
        "{}",
        said(&early)
    );
    g.json("admin", &["apply", "space.toml"]);
    g.json("owner-cara", &["apply", "space.toml"]);
    let doctor = ["doctor", "--harness", "command"];
    assert_eq!(code(&g.run("agent-cara", &doctor)), 0);

    // Nobody else has got anything new, also not where the files are gone.
    assert!(!issued.to_string().contains("ben"), "{issued}");
    assert!(!g.path("setup/people/ben").exists());
    let still = std::fs::read_to_string(g.path("setup/people/ann/agent.toml")).unwrap();
    assert_eq!(still, agent_of_ann);

    // cara leaves again. Her part of the space goes first, while she can still speak for it.
    let with_cara = std::fs::read_to_string(g.path("space.toml")).unwrap();
    let without = with_cara.split("\n[[people]]\nname = \"cara\"").next();
    std::fs::write(g.path("space.toml"), without.unwrap()).unwrap();
    let output = g.mas(&reissue);
    assert_eq!(code(&output), 1);
    for who in [
        "--revoke owner-cara --from-rev",
        "--revoke agent-cara --from-rev",
        "--revoke merge-kiosk --from-rev",
        "mas apply with --withdraw",
    ] {
        assert!(said(&output).contains(who), "{}", said(&output));
    }
    let kept = g.json("owner-cara", &["apply", "space.toml"]);
    assert_eq!(kept["done"], serde_json::json!([]));
    let warning = kept["warnings"][0].as_str().unwrap();
    assert!(warning.contains("add --withdraw"), "{warning}");
    let gone = g.ok_json(&["apply", "space.toml", "--dir", "setup", "--withdraw"]);
    let gone = gone["done"].as_array().unwrap();
    let gone: Vec<&str> = gone
        .iter()
        .filter(|c| c["changed"] == true && c["who"] == "owner-cara")
        .map(|c| c["what"].as_str().unwrap())
        .collect();
    assert_eq!(
        gone,
        [
            "kiosk depends on price: withdrawn",
            "realm kiosk: withdrawn"
        ]
    );
    let from = g.json("admin", &["info"])["rev"].to_string();
    let mut leave = reissue.clone();
    for who in ["owner-cara", "agent-cara", "merge-kiosk"] {
        leave.extend(["--revoke", who]);
    }
    leave.extend(["--from-rev", &from]);
    assert_eq!(g.ok_json(&leave)["version"], 3);
    g.serve();
    assert_eq!(g.ok_json(&reissue)["changes"], serde_json::json!([]));

    // ann's machine is lost, and with it the key by which she speaks for two realms.
    g.json(
        "owner-ann",
        &[
            "delegate",
            "catalog",
            "ben",
            "--contract",
            "price",
            "--manifest",
            "space.toml",
        ],
    );
    let old_profile = std::fs::read_to_string(g.path("setup/people/ann/owner.toml")).unwrap();
    let output = g.mas(&[&reissue[..], &["--revoke", "owner-anna", "--from-rev", "0"]].concat());
    assert_eq!(code(&output), 1);
    assert!(said(&output).contains("there is no owner-anna to revoke"));
    let revoke = ["--revoke", "owner-ann", "--from-rev", "0"];
    let issued = g.ok_json(&[&reissue[..], &revoke[..]].concat());
    assert_eq!(issued["version"], 4);
    g.serve();
    let stolen = g.path("stolen.toml");
    std::fs::write(&stolen, old_profile).unwrap();
    std::fs::set_permissions(&stolen, PermissionsExt::from_mode(0o600)).unwrap();
    let output = g.mas(&["--profile", "stolen.toml", "info"]);
    assert_eq!(code(&output), 1);
    assert!(
        said(&output).contains("not known to the server"),
        "{}",
        said(&output)
    );
    // Nothing that anybody can have done with the old key counts, so all of it is made again.
    let applied = g.ok_json(&["apply", "space.toml", "--dir", "setup"]);
    let changed: Vec<&str> = applied["done"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["changed"] == true)
        .map(|c| c["what"].as_str().unwrap())
        .collect();
    assert_eq!(
        changed,
        [
            "trust policy version 4 published",
            "realm catalog replaced: no key that counts stood for it",
            "policy of catalog, version 2, signed and published",
            "realm invoice replaced: no key that counts stood for it",
            "policy of invoice, version 2, signed and published",
            "invoice depends on price",
        ]
    );
    assert_eq!(code(&g.run("owner-ann", &doctor)), 0);

    // Her agent would be paid for patches that ben's merge actor turns down.
    assert_eq!(code(&g.run("agent-ann", &doctor)), 0);
    let mine = g.path("setup/people/ann/agent.toml");
    let profile = std::fs::read_to_string(&mine).unwrap();
    let more = profile.replace("\"invoice\"]", "\"invoice\", \"shop\"]");
    assert_ne!(more, profile);
    std::fs::write(&mine, more).unwrap();
    let ill = g.run("agent-ann", &doctor);
    assert_eq!(code(&ill), 1, "{}", said(&ill));
    let says = "FAILED   policy of shop: it does not name ann in patch_from";
    assert!(said(&ill).contains(says), "{}", said(&ill));
    std::fs::write(&mine, profile).unwrap();

    // ben has to change what is in his hands: he gets another realm, and has to make a new key.
    let manifest = std::fs::read_to_string(g.path("space.toml")).unwrap();
    let more = manifest.replace(
        "[contracts.price]",
        &format!(
            "[[realms]]\nname = \"kiosk\"\nowner = \"ben\"\nrepo = {:?}\n[contracts.price]",
            g.path("git/kiosk.git")
        ),
    );
    std::fs::write(g.path("space.toml"), more).unwrap();
    let issued = g.ok_json(&reissue).to_string();
    for says in [
        // Not with the token that was withdrawn when cara left.
        "merge-kiosk: profile with a new token",
        "owner-ben: its key speaks for kiosk too",
        "owner-ben: its profile is not here any more",
        "agent-ben: its profile is not here any more",
        r#"realms = [\"shop\", \"kiosk\"]"#,
    ] {
        assert!(issued.contains(says), "{says}: {issued}");
    }
    let revoke = ["--revoke", "agent-ben", "--from-rev", "0"];
    let output = g.mas(&[&reissue[..], &revoke[..]].concat());
    assert_eq!(code(&output), 1);
    assert!(
        said(&output).contains("make a new one with mas key new"),
        "{}",
        said(&output)
    );
    g.nothing_has_leaked();
}

/// The key was taken earlier than it seemed at first. By then its holder has a new one.
#[test]
fn a_revoked_key_can_be_distrusted_from_an_earlier_revision_on() {
    let g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    let reissue = ["reissue", "space.toml", "--dir", "setup"];
    let revoke = |who: &str, rev: &str| {
        let revoke = ["--revoke", who, "--from-rev", rev];
        g.mas(&[&["--json"], &reissue[..], &revoke[..]].concat())
    };
    let issued = |output: std::process::Output| -> serde_json::Value {
        assert_eq!(code(&output), 0, "{}", said(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let trust = || {
        let file = std::fs::read(g.path("setup/operator/trust-policy.json")).unwrap();
        let envelope: DsseEnvelope = serde_json::from_slice(&file).unwrap();
        let root = evidence::read_root_key(&g.path("setup/root.pub.json")).unwrap();
        let trust = Verifier::new(root, "acme-dev", &envelope).unwrap();
        trust.trust_policy().clone()
    };
    for who in ["owner-ann", "merge-shop"] {
        issued(revoke(who, "40"));
        let before = trust();
        let old = before.revoked.last().unwrap().key_id.clone();
        let files = |g: &Group| std::fs::read(g.path(&g.profile(who))).unwrap();
        let profile = files(&g);

        let did = issued(revoke(old.as_str(), "30"));
        let says = format!("{who}: key {old} is not trusted from revision 30 on, instead of 40");
        assert_eq!(did["changes"][0], says.as_str());
        let now = trust();
        assert_eq!(now.keys, before.keys, "{did}");
        assert_eq!(now.revoked.len(), before.revoked.len());
        assert_eq!(now.revoked.last().unwrap().distrust_from_rev, 30);
        assert_eq!(files(&g), profile, "the key in use has not changed");

        for later in ["30", "35"] {
            let output = revoke(old.as_str(), later);
            assert_eq!(code(&output), 1);
            let says = "is revoked already, from revision 30 on";
            assert!(said(&output).contains(says), "{}", said(&output));
        }
        assert_eq!(trust(), now);
        // The one in use can be named in the same way.
        let new = now.keys.iter().find(|k| {
            let same = now.keys.iter().find(|k| k.key_id == old).unwrap();
            (k.role, &k.subject) == (same.role, &same.subject) && k.key_id != old
        });
        issued(revoke(new.unwrap().key_id.as_str(), "50"));
        assert_eq!(trust().keys.len(), now.keys.len() + 1);
        assert_ne!(files(&g), profile);
    }
}

#[test]
fn an_owner_gets_on_after_trouble() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.retry_at_once();
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);

    // A delegation, given with the paths of the manifest and taken back.
    let delegate = ["delegate", "catalog", "ben", "--contract", "price"];
    let from = ["--manifest", "space.toml"];
    let first = g.json("owner-ann", &[&delegate[..], &from[..]].concat());
    assert_eq!(first["replaced"], serde_json::json!([]));
    // A further one takes its place.
    let narrower = ["--path", "price/**", "--path", "docs/**"];
    let second = g.json("owner-ann", &[&delegate[..], &narrower[..]].concat());
    let first = &first["tuple"]["envelope"]["id"];
    assert_eq!(second["replaced"], serde_json::json!([first]));
    let warning = second["warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("no file at the head of main matches price/**, docs/**"),
        "{warning}"
    );
    let found = g.json("admin", &["scan", "delegation"]);
    assert_eq!(found["tuples"].as_array().unwrap().len(), 1);
    for (grantee, contract, why) in [
        ("bne", "price", "lists no agent of a person called \"bne\""),
        ("ben", "prices", "provides a contract called \"prices\""),
    ] {
        let wrong = ["delegate", "catalog", grantee, "--contract", contract];
        let output = g.run("owner-ann", &[&wrong[..], &narrower[..]].concat());
        assert_eq!(code(&output), 1);
        assert!(said(&output).contains(why), "{}", said(&output));
    }
    let undelegate = ["undelegate", "catalog", "ben", "--contract", "price"];
    let output = g.run("owner-ben", &undelegate);
    assert_eq!(code(&output), 1);
    assert!(
        said(&output).contains("realm catalog belongs to ann, and this takes the profile of"),
        "{}",
        said(&output)
    );
    assert_eq!(code(&g.run("owner-ann", &undelegate)), 0);
    assert_eq!(code(&g.run("owner-ann", &undelegate)), 3);

    // A kit that is no use is published, but not without a word.
    let old = own_files().join("kits/price-old");
    let old = old.to_str().unwrap();
    let kit = [
        "kit", "publish", old, "--realm", "catalog", "--name", "useless",
    ];
    let kit = g.json("owner-ann", &[&kit[..], &["--role", "removal"]].concat());
    let warning = kit["warnings"][0].as_str().unwrap();
    assert!(warning.contains("cannot tell a removal"), "{warning}");

    // The draft can be edited before it is proposed.
    g.publish_kits();
    let removal = ["--removal-kit", "price-cents-gone", "--draft", "draft.json"];
    let output = g.propose(&removal);
    assert_eq!(code(&output), 0, "{}", said(&output));
    assert_eq!(
        g.json("admin", &["scan", "change"])["tuples"],
        serde_json::json!([])
    );
    g.json("owner-ann", &["propose", "draft.json"]);

    // An agent that wears the first task out.
    g.start(&["flow"]);
    g.worker_with("ann", &[("expand", "lazy")]);
    let open = |g: &Group| g.json("owner-ann", &["problem", "list"]);
    g.until("the task is given up", A_MINUTE, |g| {
        open(g) != serde_json::json!([])
    });
    g.stop_actors();
    let problems = open(&g);
    let problem = &problems[0];
    assert!(problem["key"]
        .as_str()
        .unwrap()
        .starts_with("price/given-up:catalog/expand/"));
    let id = problem["id"].to_string();
    let output = g.run("owner-ben", &["problem", "retry", &id]);
    assert_eq!(code(&output), 1, "{}", said(&output));
    // Closing it by mistake is not the end.
    let closed = g.run("owner-ann", &["problem", "close", &id]);
    let hint = said(&closed);
    assert!(
        hint.contains("mas problem retry \"price/given-up:"),
        "{hint}"
    );
    assert_eq!(open(&g), serde_json::json!([]));
    let key = problem["key"].as_str().unwrap();
    // The number of a task is no reason to put out another one.
    let (its_key, number) = key.rsplit_once('#').unwrap();
    let mixed_up = format!("{its_key}0#{number}");
    let other = Problem {
        key: mixed_up.clone(),
        state: IssueState::Open,
        text: "?".into(),
    };
    let other = Step::new().out(other.to_tuple("dev").unwrap());
    g.step("agent-ben", &other);
    let output = g.run("owner-ann", &["problem", "retry", &mixed_up]);
    assert_eq!(code(&output), 1);
    assert!(said(&output).contains("is no task"), "{}", said(&output));
    g.json("owner-ann", &["problem", "close", &mixed_up]);

    let retry = [
        "problem",
        "retry",
        key,
        "--note",
        "Begin with the contract file.",
    ];
    g.json("owner-ann", &retry);
    assert_eq!(open(&g), serde_json::json!([]));
    let again = g.run("owner-ann", &retry);
    assert_eq!(code(&again), 1);
    assert!(
        said(&again).contains("was put out again already"),
        "{}",
        said(&again)
    );
    let task = &g.json("admin", &["scan", "task", "role=expand"])["tuples"][0];
    assert!(task.to_string().contains("Begin with the contract file."));

    // So do a problem and a question that nobody can read. Each has a number.
    let open_tuple = |kind| Tuple::new("dev", kind).field("state", "open");
    let nameless = Step::new()
        .out(open_tuple("problem"))
        .out(open_tuple("question").field("contract", "price"));
    g.step("agent-ben", &nameless);
    let found = open(&g);
    let kinds: Vec<_> = found.as_array().unwrap().iter().collect();
    let kinds: Vec<_> = kinds.iter().map(|p| p["unreadable"].as_str()).collect();
    assert_eq!(kinds, [Some("problem"), Some("question")], "{found}");
    assert_eq!(found[0]["author"], "agent-ben");
    let shown = said(&g.run("owner-ann", &["problem", "list"]));
    assert!(
        shown.contains("an unreadable problem by agent-ben"),
        "{shown}"
    );
    for unreadable in found.as_array().unwrap() {
        let id = unreadable["id"].to_string();
        g.json("owner-ann", &["problem", "close", &id]);
    }
    assert_eq!(open(&g), serde_json::json!([]));

    // A question holds the removal back until it is answered.
    let ask = [
        "ask",
        "price",
        "amount",
        "Always two digits after the point?",
    ];
    g.json("owner-ben", &ask);
    g.start(&[
        "flow",
        "runner",
        "merge-catalog",
        "merge-invoice",
        "merge-shop",
    ]);
    g.worker("ann", &["expand", "adapt", "contract"]);
    g.worker("ben", &["adapt"]);
    g.until("both consumers are proven", A_MINUTE, |g| {
        let status = said(&g.run("admin", &["status", "price"]));
        status.matches(", proven, merged as").count() == 2
    });
    assert!(!g.is_finished());
    let status = said(&g.run("admin", &["status", "price"]));
    assert!(status.contains("question"), "{status}");
    let answer = ["close", "price", "amount", "Yes, always."];
    g.json("owner-ann", &answer);
    g.until("the removal is merged", A_MINUTE, Group::is_finished);
    g.stop_actors();
    g.nothing_has_leaked();
}

#[test]
fn a_task_rejected_for_the_last_time_gets_another_round() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    for realm in ["catalog", "shop"] {
        let profile = format!("setup/merge/{realm}/merge.toml");
        g.append(&profile, "\n[merge]\nmax_rounds = 1\n");
    }
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    g.publish_kits();
    let done = g.propose(&["--removal-kit", "price-cents-gone"]);
    assert_eq!(code(&done), 0, "{}", said(&done));

    let task = &g.json("admin", &["scan", "task", "role=expand"])["tuples"][0];
    let target = task["tuple"]["fields"]["target"].as_str().unwrap();
    g.squat(&format!("price/exhausted:catalog/expand/price/{target}/1"));
    g.start(&["runner", "merge-catalog"]);
    g.worker_with("ann", &[("expand", "wrong")]);
    let open = |g: &Group| g.json("owner-ann", &["problem", "list", "--contract", "price"]);
    g.until("the patch is rejected", A_MINUTE, |g| {
        open(g) != serde_json::json!([])
    });
    g.stop_actors();
    let key = open(&g)[0]["key"].as_str().unwrap().to_owned();
    assert!(key.starts_with("price/exhausted:catalog/expand/"), "{key}");
    let list = |g: &Group| said(&g.run("owner-ann", &["problem", "list"]));
    let hint = "retrying helps only if the patches were wrong, and not the test kit: a change pins";
    let hint = format!("#{}: {hint}", open(&g)[0]["id"]);
    assert!(list(&g).contains(&hint), "{}", list(&g));

    let put_out = g.json("owner-ann", &["problem", "retry", &key]);
    assert!(
        put_out["task"].as_str().unwrap().ends_with("/2"),
        "{put_out}"
    );
    g.start(&["runner", "merge-catalog"]);
    g.worker("ann", &["expand"]);
    g.until("the patch is merged", A_MINUTE, |g| {
        let records = g.json("admin", &["scan", "merge-record", "role=expand"]);
        records["tuples"] != serde_json::json!([])
    });
    g.stop_actors();
    assert_eq!(open(&g), serde_json::json!([]));

    // The same for a consumer, whose obligation is exhausted then.
    let state = |g: &Group| {
        let found = g.json("admin", &["scan", "obligation", "realm=shop"]);
        let fields = &found["tuples"][0]["tuple"]["fields"];
        (fields["state"].clone(), fields["round"].clone())
    };
    g.start(&["flow", "runner", "merge-shop"]);
    g.worker_with("ben", &[("adapt", "wrong")]);
    g.until("the adaptation is rejected", A_MINUTE, |g| {
        open(g) != serde_json::json!([])
    });
    g.stop_actors();
    assert_eq!(state(&g), ("exhausted".into(), 1.into()));
    let problem = open(&g)[0].clone();
    let key = problem["key"].as_str().unwrap();
    assert!(key.starts_with("price/exhausted:shop/adapt/"), "{key}");
    assert!(!list(&g).contains("not the test kit"), "{}", list(&g));
    let output = g.run("owner-ann", &["problem", "retry", key]);
    assert_eq!(code(&output), 1);
    assert!(
        said(&output).contains("realm shop belongs to ben, and this takes the profile of"),
        "{}",
        said(&output)
    );
    // Nor does she get a task of her own put out under ben's name, nor the closed problem
    // swallowed by one that has its key already.
    let slug = key.split_once("exhausted:").unwrap().1;
    let forged = Task {
        realm: "shop".into(),
        contract: "price".into(),
        target: slug.split('/').nth(3).unwrap().into(),
        role: TaskRole::Adapt,
        round: 1,
        open_to: OpenTo::Owner,
        obligation: None,
        brief: TaskBrief {
            objective: "FORGED by ann".into(),
            ..TaskBrief::default()
        },
        base_hint: None,
        fixture: None,
    };
    assert_eq!(forged.key(), slug);
    g.step(
        "owner-ann",
        &Step::new().out(forged.to_tuple("dev").unwrap()),
    );
    g.squat(key);
    g.json("owner-ben", &["problem", "retry", key]);
    assert_eq!(state(&g), ("open".into(), 2.into()));
    let left = g.json("admin", &["scan", "problem", &format!("key={key}")]);
    let left = left["tuples"].as_array().unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0]["envelope"]["author"], "owner-ben");
    assert_eq!(left[0]["tuple"]["fields"]["state"], "closed");
    let tasks = g.json("admin", &["scan", "task", "realm=shop", "round=2"]);
    let task = &tasks["tuples"][0];
    assert!(!task.to_string().contains("FORGED"), "{task}");
    let context = &task["tuple"]["payload"]["brief"]["context"];
    let reason = problem["text"].as_str().unwrap();
    assert!(
        context
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["content"] == reason),
        "{task}"
    );
    g.start(&["flow", "runner", "merge-shop"]);
    g.worker("ben", &["adapt"]);
    g.until("the obligation is proven", A_MINUTE, |g| {
        state(g).0 == "proven"
    });
    g.stop_actors();
    assert_eq!(open(&g), serde_json::json!([]));
}

/// The key of shop's merge actor was stolen. Nothing it signed counts any more, and ben has put
/// his branch back.
#[test]
fn work_merged_with_a_stolen_key_is_done_again() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    g.publish_kits();
    let done = g.propose(&["--removal-kit", "price-cents-gone"]);
    assert_eq!(code(&done), 0, "{}", said(&done));
    let before = g.head_of("shop");
    let go = |g: &mut Group| {
        g.start(&["flow", "runner", "merge-catalog", "merge-shop"]);
        g.worker("ann", &["expand"]);
        g.worker("ben", &["adapt"]);
    };
    let merges = |g: &Group| {
        let found = g.json("admin", &["scan", "merge-record", "realm=shop"]);
        found["tuples"].as_array().unwrap().len()
    };
    go(&mut g);
    g.until("shop is adapted", A_MINUTE, |g| merges(g) == 1);
    g.stop_actors();
    assert_ne!(g.head_of("shop"), before);

    g.put_back("shop", &before);
    let reissue = ["reissue", "space.toml", "--dir", "setup"];
    let revoke = ["--revoke", "merge-shop", "--from-rev", "0"];
    g.ok(&[&reissue[..], &revoke[..]].concat());
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    go(&mut g);
    g.until("shop is adapted again", A_MINUTE, |g| merges(g) == 2);
    g.stop_actors();
    assert_ne!(g.head_of("shop"), before);
    assert!(g
        .file_on_main("shop", "shop/__init__.py")
        .contains("Decimal"));
    g.nothing_has_leaked();
}

/// The change under way was proposed with a key that is distrusted from the beginning. Nobody
/// can tell whether its owner wrote it, so it is proposed again.
#[test]
fn a_change_whose_key_is_revoked_is_proposed_again() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    g.publish_kits();
    let removal = ["--removal-kit", "price-cents-gone"];
    let done = g.propose(&removal);
    assert_eq!(code(&done), 0, "{}", said(&done));
    let changes = |g: &Group| {
        let status = g.json("admin", &["status", "price"]);
        status["changes"].as_array().unwrap().len()
    };
    assert_eq!(changes(&g), 1);

    let reissue = ["reissue", "space.toml", "--dir", "setup"];
    let revoke = ["--revoke", "owner-ann", "--from-rev", "0"];
    let issued = g.ok_json(&[&reissue[..], &revoke[..]].concat());
    let says = "another name for the new version (--to)";
    assert!(issued.to_string().contains(says), "{issued}");
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    assert_eq!(changes(&g), 0);
    g.publish_kits_as("-2");
    let new = own_files().join("price-new.json");
    let mut again: Vec<String> = PROPOSE.map(String::from).to_vec();
    again.extend(removal.map(String::from));
    for kit in again.iter_mut().filter(|a| a.starts_with("price-")) {
        kit.push_str("-2");
    }
    again.extend(["--new", new.to_str().unwrap(), "--to", "again"].map(String::from));
    let again: Vec<&str> = again.iter().map(String::as_str).collect();
    let done = g.run("owner-ann", &again);
    assert_eq!(code(&done), 0, "{}", said(&done));
    assert_eq!(changes(&g), 1);
    g.start(&[
        "flow",
        "runner",
        "merge-catalog",
        "merge-invoice",
        "merge-shop",
    ]);
    g.worker("ann", &["expand", "adapt", "contract"]);
    g.worker("ben", &["adapt"]);
    g.until("the removal is merged", A_MINUTE, Group::is_finished);
    g.stop_actors();
}

/// Which realms depend on `price` by the space's history.
fn consumers(g: &Group) -> Vec<String> {
    let admin = Participant::load(&g.path(&g.profile("admin"))).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let found = runtime.block_on(async {
        let verifier = admin.require_verifier().await.unwrap();
        Dependencies::read(admin.space(), "dev", &verifier, Some("price")).await
    });
    let mut realms: Vec<_> = found
        .unwrap()
        .in_force
        .iter()
        .map(|d| d.realm.clone())
        .collect();
    realms.sort();
    realms
}

/// Only the principal that declared a dependency can end it, and he may be gone.
#[test]
fn whoever_takes_a_realm_over_can_withdraw_its_dependencies() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    // Somebody takes a tuple away. The dependency stays, until its owner withdraws it.
    let any = |realm: &str| Template::new("dev", "dependency").eq("realm", realm);
    g.step("owner-ben", &Step::new().take(any("invoice")));
    assert_eq!(consumers(&g), ["invoice", "shop"]);
    let manifest = std::fs::read_to_string(g.path("space.toml")).unwrap();
    let consumes = "consumes = [\"price\"]\n[realms.policy]";
    let without = manifest.replace(consumes, "[realms.policy]");
    assert_ne!(without, manifest);
    std::fs::write(g.path("space.toml"), &without).unwrap();
    let kept = g.json("owner-ann", &["apply", "space.toml"]);
    let warning = kept["warnings"][0].as_str().unwrap();
    assert!(warning.contains("invoice depends on price"), "{warning}");
    let gone = g.json("owner-ann", &["apply", "space.toml", "--withdraw"]);
    assert!(
        gone.to_string()
            .contains("invoice depends on price: withdrawn"),
        "{gone}"
    );
    assert_eq!(consumers(&g), ["shop"]);

    // ben leaves, and ann takes his realm over, without what it consumed.
    let shop = "name = \"shop\"\nowner = \"ben\"";
    let mut hers = without.replace(shop, "name = \"shop\"\nowner = \"ann\"");
    let ben = hers.find("[[people]]\nname = \"ben\"").unwrap();
    let after = hers.find("[[realms]]").unwrap();
    hers.replace_range(ben..after, "");
    let hers = hers.replace("consumes = [\"price\"]\n", "");
    std::fs::write(g.path("space.toml"), &hers).unwrap();
    let now = g.json("admin", &["info"])["rev"].as_u64().unwrap();
    let from = (now + 1).to_string();
    let leave = [
        "reissue",
        "space.toml",
        "--dir",
        "setup",
        "--revoke",
        "owner-ben",
        "--revoke",
        "agent-ben",
        "--from-rev",
        &from,
    ];
    let issued = g.ok_json(&leave).to_string();
    let tells = "whoever owns the realms of owner-ben from now on: apply them before";
    assert!(issued.contains(tells), "{issued}");
    assert!(!issued.contains("start workers again"), "{issued}");
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    assert_eq!(consumers(&g), ["shop"]);
    let gone = g.ok_json(&["apply", "space.toml", "--dir", "setup", "--withdraw"]);
    assert!(
        gone.to_string()
            .contains("shop depends on price: withdrawn"),
        "{gone}"
    );
    assert_eq!(consumers(&g), Vec::<String>::new());
    let nothing = g.ok_json(&["apply", "space.toml", "--dir", "setup", "--withdraw"]);
    assert!(!nothing.to_string().contains("withdrawn"), "{nothing}");
}

/// Nobody waits for something without being told what is wrong with what is there.
#[test]
fn a_trust_policy_of_another_space_is_told_apart() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    // The same people and the same root key in a second space, which is ahead of this one.
    let manifest = std::fs::read_to_string(g.path("space.toml")).unwrap();
    let root = KeyPair::load(g.path("setup/root/root.json")).unwrap();
    let file = g.path("setup/operator/trust-policy.json");
    let ours: DsseEnvelope = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let space_id = Manifest::load(&g.path("space.toml")).unwrap().space_id;
    let verifier = Verifier::new(root.public(), &space_id, &ours).unwrap();
    let mut theirs = verifier.trust_policy().clone();
    theirs.audience = Audience::new("elsewhere");
    theirs.version = 9;
    let envelope = sign_statement(&Statement::new(theirs).unwrap(), &root).unwrap();
    let theirs = TrustPolicy {
        version: 9,
        envelope,
    };
    g.serve();
    g.step("admin", &Step::new().out(theirs.to_tuple("dev").unwrap()));

    let why = "statement was made for space \"elsewhere\", this is space";
    for (who, args, ends) in [
        ("owner-ben", &["apply", "space.toml"][..], 1),
        ("owner-ben", &["doctor", "--harness", "command"], 1),
        ("flow", &["run", "flow", "--once", "--wait", "3s"], 3),
    ] {
        let output = g.run(who, args);
        assert_eq!(code(&output), ends, "{args:?}: {}", said(&output));
        assert!(said(&output).contains(why), "{args:?}: {}", said(&output));
    }
    // It keeps nobody from publishing the one for this space, and does not replace it.
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    let doctor = g.ok_json(&["--profile", &g.profile("owner-ann"), "doctor"]);
    assert!(!doctor.to_string().contains("elsewhere"), "{doctor}");

    // Nor can a space be given another name afterwards.
    let renamed = manifest.replace(&format!("\"{space_id}\""), "\"elsewhere\"");
    assert_ne!(renamed, manifest);
    std::fs::write(g.path("space.toml"), renamed).unwrap();
    let reissue = g.mas(&["reissue", "space.toml", "--dir", "setup"]);
    assert_eq!(code(&reissue), 1);
    assert!(
        said(&reissue).contains("space_id was"),
        "{}",
        said(&reissue)
    );
}

/// The rules of a hub are written once, by `mas init`. What a later version needs besides, such as
/// that a merge actor may close its own problems and take back its requests, has to get there without
/// starting anew.
#[test]
fn a_hub_set_up_by_an_older_version_gets_the_new_permissions() {
    let g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    let config = || -> toml::Table {
        let text = std::fs::read_to_string(g.path("setup/hub/server.toml")).unwrap();
        text.parse().unwrap()
    };
    let rules = |config: &toml::Table| config["kernel"]["rules"].as_array().unwrap().clone();
    let is_new = |rule: &toml::Value| {
        let of = |field: &str| rule.get(field).map(ToString::to_string);
        let of = ["role", "kind", "verbs"].map(|field| of(field).unwrap_or_default());
        let kinds = ["\"problem\"", "\"verify-request\""];
        of[0] == "\"merge-actor\"" && kinds.contains(&of[1].as_str()) && of[2] == "[\"take\"]"
    };
    let now = rules(&config());
    let new: Vec<_> = now.iter().filter(|rule| is_new(rule)).collect();
    assert_eq!(new.len(), 2, "{now:?}");
    // One of the group's own is kept.
    let mut old = config();
    let mut own = new[0].clone();
    own["kind"] = "notice".into();
    let kept = old["kernel"]["rules"].as_array_mut().unwrap();
    kept.retain(|rule| !is_new(rule));
    kept.push(own.clone());
    std::fs::write(g.path("setup/hub/server.toml"), old.to_string()).unwrap();

    let reissue = ["reissue", "space.toml", "--dir", "setup"];
    let issued = g.ok_json(&reissue);
    let changes = issued["changes"].to_string();
    assert!(changes.contains("hub: its permissions"), "{issued}");
    assert!(issued["to_do"].to_string().contains("hub"), "{issued}");
    let after = rules(&config());
    assert!(now.iter().chain([&own]).all(|rule| after.contains(rule)));
    assert_eq!(after.len(), now.len() + 1);
    assert_eq!(g.ok_json(&reissue)["changes"], serde_json::json!([]));
}

/// What would only be noticed when work on a change is under way.
#[test]
fn repositories_that_cannot_take_part_are_found_out_before() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.serve();
    // Whoever may declare dependencies may do so for his own realms only.
    g.json("admin", &["apply", "space.toml"]);
    let foreign = Tuple::new("dev", "dependency").field("realm", "invoice");
    let foreign = Step::new().out(foreign.field("contract", "price"));
    g.step("owner-ben", &foreign);
    let applied = g.ok_json(&["apply", "space.toml", "--dir", "setup"]);
    let declared = applied["done"].as_array().unwrap().iter();
    let mut declared = declared.filter(|c| c["what"] == "invoice depends on price");
    assert_eq!(declared.next().unwrap()["changed"], true);
    let found = g.json("admin", &["scan", "dependency", "realm=invoice"]);
    let found = found["tuples"].as_array().unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["envelope"]["author"], "owner-ann");

    let doctor = |g: &Group| {
        let output = g.run("runner", &["doctor"]);
        (code(&output), said(&output))
    };
    let at_first = g.file_on_main("shop", "tests/test_shop.py");
    let failing = at_first.replace("30.48", "30.49");
    g.commit("shop", "tests/test_shop.py", &failing);
    let (ended, said_so) = doctor(&g);
    assert_eq!(ended, 1);
    let line = "FAILED   tests of shop with price: 1 fail without any patch: ";
    assert!(said_so.contains(line), "{said_so}");
    assert!(said_so.contains("ShopTest.test_total"), "{said_so}");
    assert!(said_so.contains("         | AssertionError: "), "{said_so}");
    // The tests of somebody who uses another framework.
    let functions = "def test_total():\n    assert True\n";
    g.commit("shop", "tests/test_shop.py", functions);
    let (ended, said_so) = doctor(&g);
    assert_eq!(ended, 1);
    assert!(
        said_so.contains("FAILED   tests of shop with price: "),
        "{said_so}"
    );
    // What is skipped proves nothing, unless both policies say that it may be.
    let test = "    def test_empty_cart";
    let skipped = format!("    @unittest.skip(\"later\")\n{test}");
    let skipped = at_first.replace(test, &skipped);
    assert_ne!(skipped, at_first);
    g.commit("shop", "tests/test_shop.py", &skipped);
    let (ended, said_so) = doctor(&g);
    assert_eq!(ended, 1);
    let line = "FAILED   tests of shop with price: none fails, but 1 of 2 are skipped: ";
    assert!(said_so.contains(line), "{said_so}");
    assert!(said_so.contains("max_skipped"), "{said_so}");
    let manifest = std::fs::read_to_string(g.path("space.toml")).unwrap();
    let owns = |owner: &str| format!("owner = \"{owner}\"\nrepo = \"");
    let lenient = "policy = { max_skipped = 1 }\n";
    let by_ben = manifest.replace(&owns("ben"), &format!("{lenient}{}", owns("ben")));
    std::fs::write(g.path("space.toml"), &by_ben).unwrap();
    g.json("owner-ben", &["apply", "space.toml"]);
    let (ended, said_so) = doctor(&g);
    assert_eq!(ended, 1);
    assert!(
        said_so.contains("The policy of catalog allows 0"),
        "{said_so}"
    );
    let catalog = "name = \"catalog\"\n";
    let by_both = by_ben.replace(catalog, &format!("{catalog}{lenient}"));
    std::fs::write(g.path("space.toml"), &by_both).unwrap();
    g.json("owner-ann", &["apply", "space.toml"]);
    let (ended, said_so) = doctor(&g);
    assert_eq!(ended, 0, "{said_so}");
    assert!(said_so.contains("none fails, 1 are skipped"), "{said_so}");
    g.commit("shop", "tests/test_shop.py", &at_first);
    assert_eq!(doctor(&g).0, 0);

    // Links are no obstacle, wherever they lead.
    for (link, target) in [("link", "shop"), ("elsewhere", "/etc")] {
        std::os::unix::fs::symlink(target, g.path("src/shop").join(link)).unwrap();
    }
    g.commit_all("shop");
    let (ended, said_so) = doctor(&g);
    assert_eq!(ended, 0, "{said_so}");
    let applied = g.run("owner-ben", &["apply", "space.toml"]);
    assert_eq!(code(&applied), 0, "{}", said(&applied));
}

/// What the runner would cut off is cut off here, too. Who does not want to wait leaves nothing.
#[test]
fn doctor_does_not_wait_longer_than_the_runner_and_can_be_interrupted() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    let running = g.path("running");
    let slow = format!(
        "import os, time, unittest\n\nclass T(unittest.TestCase):\n    def test_slow(self):\n\
         {0}with open({running:?}, \"x\") as f:\n{0}    f.write(str(os.getpid()))\n\
         {0}time.sleep(120)\n",
        " ".repeat(8)
    );
    g.commit("catalog", "tests/test_slow.py", &slow);
    let temp = g.path("temp");
    std::fs::create_dir(&temp).unwrap();
    let ended = g.interrupt("runner", &["doctor"], &temp, &running);
    assert_eq!(code(&ended), 1);
    assert!(
        said(&ended).contains("doctor was interrupted"),
        "{}",
        said(&ended)
    );
    // Whoever waits sees what for, and has what is known by then.
    let shown = String::from_utf8(ended.stdout).unwrap();
    assert!(shown.starts_with("ok       hub: "), "{shown}");
    assert!(shown.contains("ok       realm shop: "), "{shown}");
    let last = shown.lines().last().unwrap();
    assert_eq!(last, "running  tests of catalog with price");
    assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 0);
    let pid = std::fs::read_to_string(&running).unwrap();
    assert!(!std::path::Path::new("/proc").join(pid).join("exe").exists());

    std::fs::remove_file(&running).unwrap();
    g.append(
        "setup/runner/runner.toml",
        "[runner]\nrun_timeout = \"5s\"\n",
    );
    let ended = g.run("runner", &["doctor"]);
    assert_eq!(code(&ended), 1);
    let says = "done within 5 s, which is what run_timeout in the table [runner] of the profile";
    for realm in ["catalog", "invoice", "shop"] {
        let start = format!("tests of {realm} with price: ");
        let line = said(&ended)
            .lines()
            .find(|l| l.contains(&start))
            .map(String::from);
        let line = line.unwrap_or_default();
        assert_eq!(line.contains(says), realm == "catalog", "{}", said(&ended));
    }
}

#[test]
fn a_setup_is_private_and_mistakes_change_nothing() {
    let g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    // Which frameworks there are, said where one would run into it.
    let manifest = std::fs::read_to_string(g.path("space.toml")).unwrap();
    let other = manifest.replacen("[[realms]]", "[[realms]]\nframework = \"pytest\"", 1);
    std::fs::write(g.path("other.toml"), other).unwrap();
    let output = g.mas(&["init", "other.toml", "--out", "other"]);
    assert_eq!(code(&output), 1);
    assert!(
        said(&output).contains("Write \"python-unittest\" for"),
        "{}",
        said(&output)
    );
    assert!(!g.path("other").exists());
    let other = manifest.replacen("url = \"http://", "url = \"", 1);
    std::fs::write(g.path("other.toml"), other).unwrap();
    let output = g.mas(&["init", "other.toml", "--out", "other"]);
    assert_eq!(code(&output), 1);
    assert!(
        said(&output).contains("has to begin with http:// or https://"),
        "{}",
        said(&output)
    );

    g.ok(&["init", "space.toml", "--out", "setup"]);
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let mut files = 0;
    let mut dirs = vec![g.path("setup")];
    while let Some(dir) = dirs.pop() {
        assert_eq!(mode(&dir), 0o700, "{}", dir.display());
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            files += 1;
            assert_eq!(mode(&path), 0o600, "{}", path.display());
        }
    }
    assert_eq!(files, 21);
    assert!(!g.path("setup/people/ben/owner.json").exists());
    let profile = std::fs::read_to_string(g.path("setup/people/ben/owner.toml")).unwrap();
    assert!(profile.contains(g.path("ben/owner.json").to_str().unwrap()));

    let who_gets_what = std::fs::read_to_string(g.path("setup/HANDOUT.txt")).unwrap();
    for says in ["except hub/server.toml", "delegate, close and problem"] {
        let text = who_gets_what.split_whitespace().collect::<Vec<_>>();
        assert!(text.join(" ").contains(says), "{says}: {who_gets_what}");
    }

    // A budget that cannot be kept to is refused before there is a task.
    let limited = "\n[worker]\nmax_budget_usd = 5.0\n";
    g.append("setup/people/ann/agent.toml", limited);
    let by_api = ["--harness", "api", "--model", "m", "--wait", "1ms"];
    let worker = [&["run", "worker", "--once"], &by_api[..]].concat();
    let doctor = ["doctor", "--harness", "api"];
    for args in [&worker[..], &doctor[..]] {
        let output = g.run("agent-ann", args);
        assert_eq!(code(&output), 1);
        let why = "max_budget_usd works with --harness claude only";
        assert!(said(&output).contains(why), "{}", said(&output));
    }

    // A key is never made in the place of another, nor shown if others can read it.
    let output = g.mas(&["key", "new", "ben/owner.json"]);
    assert_eq!(code(&output), 1, "{}", said(&output));
    let key = g.path("ben/owner.json");
    assert_eq!(KeyPair::load(&key).unwrap().public().to_hex(), ben["owner"]);
    std::fs::set_permissions(&key, PermissionsExt::from_mode(0o644)).unwrap();
    let output = g.mas(&["key", "show", "ben/owner.json"]);
    assert_eq!(code(&output), 1);
    assert!(said(&output).contains("chmod 600"), "{}", said(&output));
    std::fs::set_permissions(&key, PermissionsExt::from_mode(0o600)).unwrap();

    // What people have signed with stays theirs unless it is revoked.
    let changed = manifest.replace(
        "name = \"invoice\"\nowner = \"ann\"",
        "name = \"invoice\"\nowner = \"ben\"",
    );
    assert_ne!(changed, manifest);
    std::fs::write(g.path("space.toml"), changed).unwrap();
    let before = std::fs::read(g.path("setup/operator/trust-policy.json")).unwrap();
    let output = g.mas(&["reissue", "space.toml", "--dir", "setup"]);
    assert_eq!(code(&output), 1);
    assert!(
        said(&output).contains("--revoke owner-ann"),
        "{}",
        said(&output)
    );
    let after = std::fs::read(g.path("setup/operator/trust-policy.json")).unwrap();
    assert_eq!(before, after);
    g.nothing_has_leaked();
}

/// ben had two realms. ann takes one over, and the other is of no interest any more.
struct Leaver {
    g: Group,
    /// The manifest without ben and his second realm, up to the table of the contract.
    after: String,
}

impl Leaver {
    fn new() -> Self {
        let mut g = Group::new();
        let ben = g.own_keys("ben");
        g.write_manifest(&ben);
        g.repository("kiosk", "repos/shop");
        let manifest = std::fs::read_to_string(g.path("space.toml")).unwrap();
        let kiosk = Self::kiosk(&g, "ben", "consumes = [\"price\"]\n");
        let before = manifest.replace("[contracts.price]", &format!("{kiosk}[contracts.price]"));
        std::fs::write(g.path("space.toml"), before).unwrap();
        g.ok(&["init", "space.toml", "--out", "setup"]);
        g.serve();
        g.ok(&["apply", "space.toml", "--dir", "setup"]);
        assert_eq!(consumers(&g), ["invoice", "kiosk", "shop"]);

        let shop = "name = \"shop\"\nowner = \"ben\"";
        let mut after = manifest.replace(shop, "name = \"shop\"\nowner = \"ann\"");
        let ben = after.find("[[people]]\nname = \"ben\"").unwrap();
        let realms = after.find("[[realms]]").unwrap();
        after.replace_range(ben..realms, "");
        std::fs::write(g.path("space.toml"), &after).unwrap();
        Leaver { g, after }
    }

    fn kiosk(g: &Group, owner: &str, consumes: &str) -> String {
        let repo = g.path("git/kiosk.git");
        format!("[[realms]]\nname = \"kiosk\"\nowner = \"{owner}\"\nrepo = {repo:?}\n{consumes}")
    }

    /// Takes trust from ben and has the hub know it.
    fn revoke(&mut self) {
        let now = self.g.json("admin", &["info"])["rev"].as_u64().unwrap();
        let from = (now + 1).to_string();
        let mut leave = vec!["reissue", "space.toml", "--dir", "setup"];
        for who in ["owner-ben", "agent-ben", "merge-kiosk"] {
            leave.extend(["--revoke", who]);
        }
        leave.extend(["--from-rev", &from]);
        self.g.ok(&leave);
        self.g.serve();
    }
}

#[test]
fn what_a_leaver_drops_is_withdrawn_before_the_rest_changes_hands() {
    let mut l = Leaver::new();
    let output = l.g.mas(&["reissue", "space.toml", "--dir", "setup"]);
    assert_eq!(code(&output), 1);
    let command = "people/ben/owner.toml apply MANIFEST --withdraw";
    assert!(said(&output).contains(command), "{}", said(&output));
    // Everybody's part at once stops at what the trust policy does not allow yet, but not
    // before the one that ben alone can do.
    let output =
        l.g.mas(&["apply", "space.toml", "--dir", "setup", "--withdraw"]);
    assert_eq!(code(&output), 1);
    for says in [
        "owner-ann does not speak for realm shop",
        "kiosk depends on price: withdrawn",
    ] {
        assert!(said(&output).contains(says), "{}", said(&output));
    }
    assert_eq!(consumers(&l.g), ["invoice", "shop"]);
    l.revoke();
    let applied =
        l.g.ok_json(&["apply", "space.toml", "--dir", "setup", "--withdraw"]);
    assert_eq!(applied["warnings"], serde_json::json!([]), "{applied}");
    assert_eq!(consumers(&l.g), ["invoice", "shop"]);
}

#[test]
fn what_a_leaver_has_left_behind_is_reported() {
    let mut l = Leaver::new();
    l.revoke();
    let apply = ["apply", "space.toml", "--dir", "setup"];
    let withdraw = [&apply[..], &["--withdraw"]].concat();
    l.g.ok(&apply);
    for apply in [&apply[..], &withdraw[..]] {
        let applied = l.g.ok_json(apply);
        let warnings = applied["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1, "{applied}");
        let warning = warnings[0].as_str().unwrap();
        for says in ["realm kiosk", "depends on price", "without consumes"] {
            assert!(warning.contains(says), "{warning}");
        }
        assert!(!l.g.ok(apply).contains("all of the manifest"));
    }
    assert_eq!(consumers(&l.g), ["invoice", "kiosk", "shop"]);

    // The way out that it names.
    let kiosk = Leaver::kiosk(&l.g, "ann", "");
    let contract = "[contracts.price]";
    let with = l.after.replace(contract, &format!("{kiosk}{contract}"));
    std::fs::write(l.g.path("space.toml"), with).unwrap();
    l.g.ok(&["reissue", "space.toml", "--dir", "setup"]);
    l.g.serve();
    l.g.ok(&withdraw);
    assert_eq!(consumers(&l.g), ["invoice", "shop"]);
    std::fs::write(l.g.path("space.toml"), &l.after).unwrap();
    let from = l.g.json("admin", &["info"])["rev"].to_string();
    let reissue = ["reissue", "space.toml", "--dir", "setup"];
    let revoke = ["--revoke", "merge-kiosk", "--from-rev", &from];
    l.g.ok(&[&reissue[..], &revoke[..]].concat());
    l.g.serve();
    let gone = l.g.ok_json(&withdraw);
    assert!(
        gone.to_string().contains("realm kiosk: withdrawn"),
        "{gone}"
    );
    assert_eq!(gone["warnings"], serde_json::json!([]), "{gone}");
}
