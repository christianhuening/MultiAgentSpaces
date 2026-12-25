//! Tests that a patch changes without touching them.

mod common;

use std::fs;

use common::*;
use mas_merge::reason;

/// The runs are with the tests that the link has led to so far, so they would pass.
#[tokio::test]
async fn what_a_test_leads_to_is_as_forbidden_as_the_test() {
    let b = Bench::expanded().await;
    let work = tempfile::tempdir().unwrap();
    for dir in ["shared", "tests"] {
        fs::create_dir(work.path().join(dir)).unwrap();
    }
    fs::write(work.path().join("shared/checks.py"), "# strict\n").unwrap();
    let link = work.path().join("tests/test_shared.py");
    std::os::unix::fs::symlink("../shared/checks.py", link).unwrap();
    let place = format!("--work-tree={}", work.path().display());
    b.git("b", &["read-tree", "main"]);
    let add = ["add", "--ignore-removal", "shared", "tests"];
    b.git("b", &[&[&*place][..], &add].concat());
    let tree = b.git("b", &["write-tree"]);
    let commit = b.git("b", &["commit-tree", &tree, "-p", "main", "-m", "links"]);
    b.git("b", &["update-ref", "refs/heads/main", &commit]);

    b.offer("bob", "b", "shared/checks.py").await;
    let detail = rejected(one(&b.actor("b")).await, reason::FORBIDDEN_PATH);
    let says = "tests/test_shared.py, where a symbolic link leads to shared/checks.py";
    assert!(detail.contains(says), "{detail}");

    let _runner = b.runner(truth);
    b.offer("bob", "b", "stock_report/adapt.py").await;
    b.expect_merge("b").await;
}
