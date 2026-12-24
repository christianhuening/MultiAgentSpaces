//! What has to be true at the end, whoever was killed when.

use std::collections::BTreeMap;
use std::time::{Duration, Instant, UNIX_EPOCH};

use mas_cli::evidence;
use mas_core::{Event, EventKind, Space};
use mas_demo::{names, CONSUMERS, CONTRACT, PROVIDER};
use mas_trust::{Phase, TaskRole};
use mas_vocab::kinds::{
    Evidence, MergeIntent, MergeRecord, Obligation, ObligationState, Patch, Rejection, Task,
    Verdict, VerifyRequest,
};
use mas_vocab::{Kind, Typed};

use crate::stage::{Stage, HUB, PATIENCE, REALMS};

/// One move of a main branch, according to the repository's own history.
#[derive(Debug)]
struct Move {
    realm: &'static str,
    from: String,
    to: String,
}

/// Every tuple of a kind that ever was in the space, as it was created.
fn created<T: Kind>(events: Vec<(Event, Typed<T>)>) -> Vec<Typed<T>> {
    let created = events.into_iter().filter(|(e, _)| e.kind == EventKind::Out);
    created.map(|(_, item)| item).collect()
}

impl Stage {
    fn moves(&self, realm: &'static str) -> Vec<Move> {
        let log = self.repo(realm).join("logs/refs/heads/main");
        let log = std::fs::read_to_string(log).unwrap_or_default();
        let moves = log.lines().map(|line| {
            let mut words = line.split(' ');
            let (from, to) = (words.next().unwrap(), words.next().unwrap());
            Move {
                realm,
                from: from.into(),
                to: to.into(),
            }
        });
        moves.collect()
    }

    /// Waits for the removal, holds the outcome against everything that must be true, and
    /// ends all processes. `Rejected` patches are allowed only if the case expects them.
    pub async fn finish(mut self) {
        self.removal().await;
        self.check_story().await;
        self.stop_all();
        self.check_leftovers().await;
    }

    pub async fn removal(&mut self) {
        let removal = |_: &Event, r: &Typed<MergeRecord>| r.role == TaskRole::Contract;
        self.event::<MergeRecord>("the removal", removal).await;
        // Whoever was made to work in vain gives up by itself.
        let deadline = Instant::now() + PATIENCE;
        loop {
            let busy = self.unfinished().await;
            if busy.is_empty() {
                return;
            }
            self.check_alive();
            assert!(Instant::now() < deadline, "unfinished: {busy:#?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Work that is still open.
    async fn unfinished(&self) -> Vec<String> {
        let mut open = Vec::new();
        for kind in [Task::KIND, Patch::KIND, VerifyRequest::KIND] {
            let any = mas_core::Template::new("dev", kind);
            for dead in [false, true] {
                let these = any.clone().dead(dead);
                let found = self.observer.space().scan(&these, 1_000).await;
                for tuple in found.unwrap().tuples {
                    let e = &tuple.envelope;
                    open.push(format!(
                        "{kind} {} (attempt {}, dead {dead}, {:?})",
                        e.id, e.attempt, e.lease
                    ));
                }
            }
        }
        open
    }

    pub async fn check_story(&self) {
        let verifier = self.observer.require_verifier().await.unwrap();
        let verdicts = created(self.events::<Verdict>().await);
        let records = created(self.events::<MergeRecord>().await);
        let intents = self.events::<MergeIntent>().await;

        // Each move of a main branch follows from a valid verdict and has exactly one merge
        // record. What was decided but not carried out is decided again, so the last verdict
        // is the one that counts.
        let mut moves = Vec::new();
        for realm in REALMS {
            let of_realm = self.moves(realm);
            assert!(of_realm.windows(2).all(|m| m[0].to == m[1].from));
            assert_eq!(of_realm.last().map(|m| &m.to), Some(&self.head(realm)));
            moves.extend(of_realm);
        }
        for m in &moves {
            let valid: Vec<_> = verdicts
                .iter()
                .filter(|v| v.realm == m.realm && v.subject.as_str() == m.to && v.satisfied)
                .filter(|v| v.verify(&verifier).is_ok())
                .collect();
            let last = valid.iter().max_by_key(|v| v.envelope.rev);
            let last = last.unwrap_or_else(|| panic!("no valid verdict for {m:?}"));
            // The hub's clock and the file system's are the same.
            let pushed = self.pushes(m.realm, "before")[&m.to];
            let pushed = pushed.duration_since(UNIX_EPOCH).unwrap().as_millis();
            let judged = last.envelope.created_at.0;
            assert!(i128::from(judged) <= pushed as i128, "{m:?} came too early");

            let of_move: Vec<_> = records
                .iter()
                .filter(|r| r.realm == m.realm && r.candidate.as_str() == m.to)
                .collect();
            assert_eq!(of_move.len(), 1, "merge records of {m:?}");
            let record = of_move[0];
            assert_eq!(record.envelope.author, names::merge_actor(m.realm));
            assert!(record.verify(&verifier).is_ok());
            assert!(record.envelope.rev > last.envelope.rev);
            let count = |kind| {
                let of_move = |(e, i): &&(Event, Typed<MergeIntent>)| {
                    e.kind == kind && i.candidate.as_str() == m.to
                };
                intents.iter().filter(of_move).count()
            };
            let left = count(EventKind::Out) - count(EventKind::Taken);
            assert_eq!(left, 1, "intents of {m:?}");
        }
        assert_eq!(records.len(), moves.len(), "records without a merge");
        let mut done: Vec<_> = records.iter().map(|r| (r.realm.as_str(), r.role)).collect();
        done.sort();
        let mut expected = vec![(PROVIDER, TaskRole::Expand), (PROVIDER, TaskRole::Contract)];
        expected.extend(CONSUMERS.map(|realm| (realm, TaskRole::Adapt)));
        expected.sort();
        assert_eq!(done, expected);

        self.check_order(&verdicts, &records).await;
        let rejections = created(self.events::<Rejection>().await);
        let rejections: Vec<_> = rejections.iter().map(|r| &r.item).collect();
        assert!(rejections.is_empty(), "{rejections:#?}");

        // The same as somebody sees it who has only the exported file and the root key.
        let (bundle, left_out) = evidence::export(&self.observer, CONTRACT).await.unwrap();
        assert_eq!(left_out, Vec::<String>::new());
        let root = evidence::read_root_key(&self.world.root_key()).unwrap();
        let report = evidence::verify(&bundle, &root);
        assert!(report.verified, "{report}");
        assert_eq!(report.merges.len(), expected.len());

        for (realm, field) in [("a", "quantity"), ("b", "quantity")] {
            let files = self.git(realm, &["grep", "-c", field, "main"]);
            assert!(!files.is_empty(), "{realm} was not changed");
        }
    }

    /// The removal has to wait for the proof of every consumer.
    async fn check_order(&self, verdicts: &[Typed<Verdict>], records: &[Typed<MergeRecord>]) {
        let removal = records.iter().find(|r| r.role == TaskRole::Contract);
        let removal = &removal.unwrap().candidate;
        let decided = verdicts.iter().filter(|v| v.subject == *removal);
        let decided = decided.map(|v| v.envelope.rev).min().unwrap();
        let tasks = created(self.events::<Task>().await);
        let issued = tasks.iter().filter(|t| t.role == TaskRole::Contract);
        let issued: Vec<_> = issued.map(|t| t.envelope.rev).collect();
        assert_eq!(issued.len(), 1, "removal tasks");

        let mut proven = BTreeMap::new();
        for obligation in created(self.events::<Obligation>().await) {
            if obligation.state == ObligationState::Proven {
                let rev = obligation.envelope.rev;
                let before = proven.insert(obligation.realm.clone(), rev);
                assert_eq!(before, None, "{} is proven twice", obligation.realm);
            }
        }
        let evidence = created(self.events::<Evidence>().await);
        for realm in CONSUMERS {
            let merged = records.iter().find(|r| r.realm == realm).unwrap();
            let seen = evidence.iter().filter(|e| {
                e.request.phase == Phase::ProviderVerify
                    && e.request.realm == realm
                    && e.request
                        .fixture
                        .as_ref()
                        .is_some_and(|f| f.commit == removal.as_str())
            });
            let seen = seen.map(|e| e.envelope.rev).min().unwrap();
            for (what, rev, limit) in [
                ("the merge", merged.envelope.rev, issued[0]),
                ("the proof", proven[realm], issued[0]),
                ("the run against the removal", seen, decided),
            ] {
                assert!(rev < limit, "{what} of {realm} comes after the removal");
            }
        }
    }

    /// Checks, after everything has stopped, what is on disk and in the process table.
    async fn check_leftovers(&mut self) {
        let (_, replay) = mas_kernel::check_database(self.world.database()).unwrap();
        assert!(replay.is_ok(), "{:?}", replay.differences);
        self.no_strays().await;
        // Whatever the killed ones had there, the next one to start removes.
        self.start(HUB);
        self.start_once(names::FLOW);
        // Exit status 3: the rules found nothing left to do.
        assert_eq!(self.ended(names::FLOW).code(), Some(3));
        self.stop_all();
        assert_eq!(self.temporary(), Vec::<String>::new());
        let parts = walk(&self.dir.join("blobs"));
        let parts: Vec<_> = parts.iter().filter(|p| p.contains("incoming")).collect();
        assert!(parts.is_empty(), "{parts:?}");
    }

    fn temporary(&self) -> Vec<String> {
        let entries = std::fs::read_dir(self.dir.join("tmp")).unwrap();
        let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
        names.collect()
    }
}

fn walk(dir: &std::path::Path) -> Vec<String> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(walk(&path));
        } else {
            files.push(path.display().to_string());
        }
    }
    files
}
