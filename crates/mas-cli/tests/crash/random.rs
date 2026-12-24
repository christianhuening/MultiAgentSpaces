//! Random processes are killed, stopped or asked to end at random moments.
//!
//! What happens follows from the seed, though not at exactly the same moments each time.
//! `MAS_CRASH_SEED` repeats a run, `MAS_CRASH_RUNS` sets how many there are, with
//! consecutive seeds, `MAS_CRASH_PARALLEL` how many at once, and `MAS_CRASH_PATIENCE` how
//! many seconds each may take until the removal.

use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mas_client::ClientConfig;
use mas_core::{Space, SpaceError};
use mas_trust::TaskRole;
use mas_vocab::kinds::MergeRecord;
use mas_vocab::Kind;
use nix::sys::signal::Signal;

use crate::stage::{actors, second, Setup, Stage, HUB, PATIENCE};

/// How often one participant is hit at most. Each time may cost an attempt at whatever it
/// is working on, and after five the space gives up.
const PER_VICTIM: usize = 3;

/// SplitMix64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        let n = self.below(from.len() as u64);
        from[usize::try_from(n).unwrap()].clone()
    }

    fn millis(&mut self, below: u64) -> Duration {
        Duration::from_millis(self.below(below))
    }
}

/// What will put an end to an outage.
enum Remedy {
    Start,
    Thaw,
}

impl Stage {
    fn cure(&mut self, name: &str, remedy: &Remedy) {
        match remedy {
            Remedy::Start => self.start(name),
            Remedy::Thaw => self.thaw(name),
        }
    }

    /// Whether the removal has merged, as far as the hub answers at the moment.
    async fn is_removed(&self) -> bool {
        let space = self.observer.space().clone().with_config(ClientConfig {
            retries: 0,
            grace: Duration::from_millis(200),
            ..ClientConfig::default()
        });
        let removal = MergeRecord::template_in("dev").role(TaskRole::Contract);
        match space.rd(&removal.into(), Duration::ZERO).await {
            Ok(found) => found.is_some(),
            Err(SpaceError::Unavailable { .. }) => false,
            Err(e) => panic!("{e}"),
        }
    }
}

/// One run through the scenario. Prints what is done to whom.
async fn storm(seed: u64) {
    let mut random = Random(seed);
    let lease = random.pick(&[1_500, 3_000]);
    let doubled = random.below(2) == 0;
    let setup = Setup {
        lease: Duration::from_millis(lease),
        ..Setup::default()
    };
    let mut stage = Stage::open(setup).await;
    let mut everybody = actors();
    if doubled {
        everybody.extend(actors().iter().map(|name| second(name)));
    }
    everybody.iter().for_each(|name| stage.start(name));
    stage.propose().await;
    // Everything goes through the hub, so it gets more than its share.
    everybody.extend([HUB.to_owned(), HUB.to_owned()]);

    let tell = |what: String| eprintln!("seed {seed}: {what}");
    tell(format!("leases of {lease} ms, two of everybody: {doubled}"));
    let mut hits: BTreeMap<String, usize> = BTreeMap::new();
    let mut down: BTreeMap<String, (Instant, Remedy)> = BTreeMap::new();
    let mut blows = 4 + random.below(12);
    let patience = setting("MAS_CRASH_PATIENCE", PATIENCE.as_secs());
    let patience = Duration::from_secs(patience);
    let begin = Instant::now();
    let all = everybody.iter().map(|name| (name.clone(), begin));
    let mut up: BTreeMap<String, Instant> = all.collect();
    let mut next = begin + random.millis(600);
    while !stage.is_removed().await {
        stage.check_alive();
        assert!(begin.elapsed() < patience, "seed {seed}: no end in sight");
        let now = Instant::now();
        let due = |(_, (at, _)): &(&String, &(Instant, Remedy))| *at <= now;
        let cured: Vec<_> = down.iter().filter(due).map(|(n, _)| n.clone()).collect();
        for name in cured {
            let (_, remedy) = down.remove(&name).unwrap();
            stage.cure(&name, &remedy);
            if matches!(remedy, Remedy::Start) {
                up.insert(name, Instant::now());
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        if blows == 0 || Instant::now() < next {
            continue;
        }
        next = Instant::now() + random.millis(900);
        let name = random.pick(&everybody);
        let principal = name.split('+').next().unwrap().to_owned();
        let times = hits.entry(principal).or_default();
        if down.contains_key(&name) || *times == PER_VICTIM {
            continue;
        }
        *times += 1;
        blows -= 1;
        let outage = match random.below(4) {
            0 => Duration::ZERO,
            1 => random.millis(100),
            2 => random.millis(lease),
            _ => Duration::from_millis(lease) + random.millis(lease),
        };
        let (what, remedy) = match random.below(6) {
            0..=2 => ("killed", Remedy::Start),
            3..=4 => ("stopped", Remedy::Thaw),
            _ => ("ended", Remedy::Start),
        };
        let at = begin.elapsed().as_millis();
        tell(format!("{at} ms: {name} {what}, {} ms", outage.as_millis()));
        match what {
            "killed" => stage.kill(&name),
            "stopped" => stage.freeze(&name),
            _ => {
                // Until it listens for the signal, it ends by it like any other program.
                let is_new = up[&name].elapsed() < Duration::from_secs(1);
                let status = stage.stop(&name);
                let by_signal = status.signal() == Some(Signal::SIGTERM as i32);
                assert!(
                    status.success() || is_new && by_signal,
                    "seed {seed}: {name} ended with {status}"
                );
            }
        }
        down.insert(name, (Instant::now() + outage, remedy));
    }
    for (name, (_, remedy)) in down {
        stage.cure(&name, &remedy);
    }
    tell(format!("the end after {} ms", begin.elapsed().as_millis()));
    stage.finish().await;
}

fn setting(name: &str, default: u64) -> u64 {
    let value = std::env::var(name).ok();
    value.map_or(default, |v| v.parse().unwrap())
}

#[test]
fn random_blows() {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let first = setting("MAS_CRASH_SEED", now.unwrap().as_secs());
    let runs = setting("MAS_CRASH_RUNS", 3);
    eprintln!("seeds {first} to {}", first + runs - 1);
    let next = AtomicU64::new(first);
    let failed = Mutex::new(Vec::new());
    std::thread::scope(|threads| {
        for _ in 0..setting("MAS_CRASH_PARALLEL", 3) {
            threads.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed >= first + runs {
                    return;
                }
                let run = std::panic::AssertUnwindSafe(|| {
                    let runtime = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .build();
                    runtime.unwrap().block_on(storm(seed))
                });
                match std::panic::catch_unwind(run) {
                    Ok(_) => eprintln!("seed {seed}: ok"),
                    Err(_) => failed.lock().unwrap().push(seed),
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    assert!(failed.is_empty(), "failed with the seeds {failed:?}");
}
