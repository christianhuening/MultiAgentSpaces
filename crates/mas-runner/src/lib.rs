//! The trusted runner (`docs/ARCHITECTURE.md` sections 9 and 11.5).
//!
//! A [`Runner`] claims `verify-request` tuples of any realm, executes the tests they name
//! and outs signed `evidence`. For each request it
//!
//! 1. exports the subject commit into a fresh directory and replaces its test files
//!    ([`mas_vocab::TestFiles`]): by those of the `tests_from` commit for a `pre-existing` kit,
//!    or by the unpacked archive of the published kit the request names, once the kit's
//!    signature, authority and tree digest are verified;
//! 2. exports the provider commit beside it, if the request names a fixture;
//! 3. runs the tests `runs` times through its own adapter for their framework, each time in a
//!    fresh copy and with a scrubbed environment;
//! 4. signs a test-execution statement and, in one step, consumes the request and outs the
//!    evidence, together with the `test-kit` of a `pre-existing` kit if it is not there yet.
//!
//! Before it claims a request, and again before it publishes evidence, the runner looks for
//! a newer trust policy in the space. Once that no longer accepts its key, or the key has
//! expired, it stops: evidence nobody accepts would only use up requests that another
//! runner could answer.
//!
//! A failed run is evidence. So is one that hangs, exits early or meddles with its report:
//! it is `FAILED`, since the code under test can cause it and retrying would not help. If
//! instead the runner cannot do its part (a repository or blob is unreachable, a kit is
//! not acceptable, the tests cannot even be listed, the adapter does not start), it
//! releases the request with a reason, publishes nothing signed and leaves the request
//! alone for a while.
//!
//! [`Trial`] runs tests once in the same way for people who want to know beforehand what a
//! runner will see.
//!
//! # Python
//!
//! The adapter, `python_unittest.py`, discovers and runs `unittest` tests in one process, that
//! of the code under test. If a module cannot be imported, the tests declared in it have
//! failed, as when a class or module fixture fails.
//!
//! # Go
//!
//! The adapter is a program of [`mas_go`], built when the first request needs it. It runs
//! `go test ./...` and is no part of the process under test. What is different:
//!
//! - The provider takes effect when the tests are compiled: its checkout replaces its modules
//!   in a copy of the subject's `go.mod`. Without its old behaviour the build tag
//!   [`mas_go::OLD_PATH_OFF_TAG`] is set as well.
//! - That everything compiles is a test, [`mas_go::COMPILES`]. Tests in a package that does not
//!   compile have failed. Listing builds everything with the old behaviour, and a repository
//!   that does not compile then is no evidence but a reason to give the request back. So if
//!   `control` does not compile, that is due to what the provider removed.
//! - If a consumer builds with its own `go.mod` before the change, without the provider's
//!   checkout, that it still does is a test, too: [`mas_go::OWN_GO_MOD`]. Otherwise its branch
//!   would be broken once the patch is merged.
//! - Modules are downloaded beforehand, by programs that see this process's environment and
//!   [`RunnerConfig::go_env`] but run no code of a repository. The tests are built and run
//!   with `GOPROXY=off`. If a module is missing, the run breaks off, which proves nothing. Why it
//!   could not be had is only logged, as such messages could contain credentials.
//!
//! # What the statement lists
//!
//! `passed_tests` has the tests that passed in every run, `failed_tests` those that failed
//! in one or that one did not complete.
//!
//! When a run ends other than by its tests failing, `failed_tests` also has a pseudo-test
//! that says why: `mas-runner:timeout`, `mas-runner:exited`, `mas-runner:report`,
//! `mas-runner:declared-tests` or `mas-runner:test-tree`. It is counted as executed. No run
//! can pass it, so a `control` run that was cut off, perhaps only because the machine was
//! slow, never has an answer in `green` and proves nothing.
//!
//! # `pre-existing` kits
//!
//! The declared tests are those found in a plain checkout of the commit the tests come
//! from, next to the request's fixture with the old path on. The manifest hence does not
//! depend on the subject: `control`, `green` and `regression` share it, and a patch cannot
//! influence what it is expected to run. (Tests whose ids differ from one listing to the
//! next, because they contain a temporary path or a random number, fail for that reason.)
//!
//! In `provider-verify` the fixture is the patch being judged. There the tests are listed
//! next to the commit in the provider's `merge-record` of its expand patch, which is the
//! version the consumer adapted to; if there are several, the newest one counts. As long as
//! there is none that the provider's merge actor signed, the request is released.
//!
//! The tests of a published kit come from its archive and not from a commit, so evidence
//! about it has no `tests.source_commit`, whatever `tests_from` the request names. The kit's
//! manifest digest and the tree digest say which tests they were.
//!
//! # What the evidence does not withstand
//!
//! There is no sandbox in v0.1. Code under test is not confused with the adapter by
//! accident: its output goes to the log only, the report travels through a pipe it is not
//! told about, every line carries a random token, and the ids must be the declared ones. The
//! results of tests in Go are taken from marked lines that the framework writes and ordinary
//! output has not. But it runs as the runner's user, in Python even in the adapter's process,
//! so code that sets out to cheat can
//!
//! * replace parts of `unittest`, or find descriptor and token in memory, or print what Go's
//!   framework would, and report whatever it likes;
//! * read the runner's key file, if it is stored where this user can read it, and sign
//!   evidence itself (the runner's memory is closed to it on Linux unless it runs as root);
//! * use the network, fill the disk, change other checkouts and Go's caches, which are those
//!   of the runner's user, and leave processes behind that clear their environment and leave
//!   their process group.
//!
//! The `git` programs that the runner starts do not inherit its environment (see
//! [`mas_vocab::Git`]), but where the runner's own memory is open to code under test, so is
//! its environment. Do not hand secrets to a process with a runner in environment variables.
//!
//! Containers or microVMs with a separate user are required before any real use.
#![cfg(unix)]

mod adapter;
mod execute;
mod files;
mod guard;
mod process;
mod runner;
mod trial;

pub use runner::{interpreter, Outcome, Processed, Runner, RunnerConfig, RunnerError};
pub use trial::{Trial, TrialConfig, TrialError, Tried};
