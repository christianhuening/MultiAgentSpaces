//! A kernel process that is killed: its thread's own heartbeats decide how much time the
//! leases have left (specification 3.7, point 5).

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mas_core::*;
use mas_kernel::{Clock, Config, Engine, Kernel, Location, ManualClock, SystemClock};

const CHILD: &str = "MAS_KERNEL_CRASH_TEST_DB";
const LEASE_MS: i64 = 60_000;

fn config() -> Config {
    Config {
        heartbeat_ms: 50,
        ..Config::open("crash")
    }
}

/// Not a test of its own: the process that `a_killed_kernel_...` starts and kills.
#[tokio::test]
async fn child() {
    let Ok(path) = std::env::var(CHILD) else {
        return;
    };
    let k = Kernel::open(path, config()).unwrap();
    let h = k.handle("a").unwrap();
    h.out(Tuple::new("s", "a"), OutOpts::new()).await.unwrap();
    let ttl = Duration::from_millis(LEASE_MS as u64);
    let t = Template::new("s", "a");
    let c = h.claim(&t, ttl, Duration::ZERO).await.unwrap().unwrap();
    println!("\nclaimed {} {}", c.id(), c.fence);
    // Idle from here on, until killed.
    tokio::time::sleep(Duration::from_secs(30)).await;
}

#[test]
fn a_killed_kernel_keeps_its_leases_and_their_remaining_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("space.db");
    let spawned = Instant::now();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture"])
        .env(CHILD, &path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let line = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|l| l.unwrap())
        .find(|l| l.starts_with("claimed "))
        .expect("the child claims");
    let claimed = Instant::now();
    std::thread::sleep(Duration::from_millis(1_500));
    let at_least = claimed.elapsed().as_millis() as i64;
    child.kill().unwrap();
    child.wait().unwrap();
    let at_most = spawned.elapsed().as_millis() as i64;
    std::thread::sleep(Duration::from_millis(500));

    let ids: Vec<u64> = line
        .split(' ')
        .skip(1)
        .map(|n| n.parse().unwrap())
        .collect();
    let boot = SystemClock::new().now();
    let clock = Arc::new(ManualClock::new(boot.0));
    let mut e = Engine::open(&Location::File(path), config(), clock).unwrap();
    let a = e.principal("a").unwrap();
    let s = e.rd(&a, &Template::new("s", "a")).unwrap().unwrap();
    let left = s.envelope.lease.unwrap().expires_at.0 - boot.0;
    assert!(left >= LEASE_MS - at_most, "{left}: downtime was charged");
    // One heartbeat, and generous slack for a busy machine.
    assert!(
        left <= LEASE_MS - at_least + 50 + 700,
        "{left}: no heartbeat"
    );
    assert!(e.verify_replay().unwrap().is_ok());
    let done = e.step(&a, &Step::new().consume(ids[0], ids[1])).unwrap();
    assert!(done.is_some());
}
