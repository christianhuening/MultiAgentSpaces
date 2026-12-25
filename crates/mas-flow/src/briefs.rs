//! The texts agents get. A brief is all an agent sees besides the checkout, so it must
//! stand on its own.

use mas_trust::FixtureRef;
use mas_vocab::kinds::{Change, ContextDoc, MergeRecord, Realm, TaskBrief};
use mas_vocab::{Framework, TestFiles};

const SCOPE: &str = "Change only what this task needs; keep all unrelated behaviour as it is.";

fn framework(realm: Option<&Realm>) -> Option<Framework> {
    Framework::named(&realm?.framework)
}

fn hands_off_tests(realm: Option<&Realm>) -> String {
    let tests = realm.zip(framework(realm));
    match tests.and_then(|(r, f)| TestFiles::new(f, r.test_dir.clone()).ok()) {
        Some(tests) => format!(
            "Do not add, change or delete {tests}: a patch that touches the tests is turned \
             down."
        ),
        None => "Do not add, change or delete tests: a patch that touches them is turned \
                 down."
            .into(),
    }
}

fn what_changes(change: &Change) -> String {
    if change.description.trim().is_empty() {
        "See the context documents for what changes.".into()
    } else {
        format!("What changes: {}", change.description.trim())
    }
}

/// What turns the provider's old behaviour off when the tests of a realm run. In Go, fields and
/// functions are there or not once everything is compiled, so there is a second switch.
struct Switch {
    /// Its names.
    is: &'static str,
    /// Set to off.
    off: &'static str,
    /// In any position.
    any: &'static str,
}

fn switch(realm: Option<&Realm>) -> Switch {
    match framework(realm) {
        Some(Framework::GoTest) => Switch {
            is: "the switches that turn it off (the environment variable MAS_OLD_PATH and the \
                 build tag mas_old_path_off)",
            off: "MAS_OLD_PATH=off and the build tag mas_old_path_off",
            any: "whatever MAS_OLD_PATH is set to, with the build tag and without",
        },
        Some(Framework::PythonUnittest) | None => Switch {
            is: "the switch that turns it off (MAS_OLD_PATH)",
            off: "MAS_OLD_PATH=off",
            any: "whatever MAS_OLD_PATH is set to",
        },
    }
}

/// For a consumer: move to the new version.
pub(crate) fn adapt(
    change: &Change,
    realm: &str,
    tuple: Option<&Realm>,
    fixture: &FixtureRef,
) -> TaskBrief {
    let Change {
        contract, from, to, ..
    } = change;
    let provider = &change.realm;
    let tests = match framework(tuple) {
        Some(Framework::GoTest) => "Everything compiles, and the repository's own tests",
        Some(Framework::PythonUnittest) | None => "The repository's own tests",
    };
    TaskBrief {
        objective: format!(
            "This repository, realm {realm:?}, uses the contract {contract:?} of realm \
             {provider:?}. The contract changes in a breaking way, from version {from} to \
             version {to}. Adapt this repository so that it works with the new version.\n\n{}",
            what_changes(change)
        ),
        context: change.context.clone(),
        constraints: vec![
            hands_off_tests(tuple),
            SCOPE.into(),
            format!(
                "Use only the new version of {contract:?}. The provider still serves the old \
                 behaviour next to the new one, but removes it once all consumers have moved."
            ),
        ],
        expected_output: format!(
            "{tests}, unchanged, pass against realm {provider:?} at commit {}, both while it \
             still serves the old behaviour (MAS_OLD_PATH=on) and with the old behaviour \
             switched off ({}).",
            fixture.commit,
            switch(tuple).off
        ),
    }
}

/// For the provider: remove the old behaviour. `consumers` are the merges by which they
/// have moved to the new version.
pub(crate) fn contract(
    change: &Change,
    tuple: Option<&Realm>,
    consumers: &[&MergeRecord],
) -> TaskBrief {
    let Change {
        contract, from, to, ..
    } = change;
    let mut list = String::new();
    for m in consumers {
        list.push_str(&format!("{}: proven, merged as {}\n", m.realm, m.candidate));
    }
    if list.is_empty() {
        list.push_str("No realm has declared a dependency on this contract.\n");
    }
    let mut context = change.context.clone();
    context.push(ContextDoc {
        name: "consumers".into(),
        content: list,
    });
    let switch = switch(tuple);
    TaskBrief {
        objective: format!(
            "This repository, realm {:?}, provides the contract {contract:?} and currently \
             serves two versions of it: the old one, {from}, and the new one, {to}. Every \
             known consumer has moved to the new version (see the document \"consumers\"). \
             Remove the old behaviour, together with {}.\n\n{}",
            change.realm,
            switch.is,
            what_changes(change)
        ),
        context,
        constraints: vec![
            hands_off_tests(tuple),
            SCOPE.into(),
            "The new behaviour must stay exactly as it is: the listed consumers are tested \
             against the result."
                .into(),
            "If this repository describes the contract in a file, such as a schema, take the old \
             behaviour out of that as well, including what is only marked as deprecated."
                .into(),
        ],
        expected_output: format!(
            "Only the new version of {contract:?} is served, {}, and no trace of the old one is \
             left, neither in the code nor in the files that describe the contract. The \
             repository's own tests, unchanged, pass.",
            switch.any
        ),
    }
}
