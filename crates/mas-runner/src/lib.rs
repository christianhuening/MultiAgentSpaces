//! The trusted runner (`docs/ARCHITECTURE.md` sections 9 and 11.5).
//!
//! A [`Runner`] claims `verify-request` tuples of any realm, executes the tests they name
//! and outs signed `evidence`. For each request it
//!
//! 1. exports the subject commit into a fresh directory and replaces its test files
//!    ([`mas_vocab::TestFiles`]): by those of the `tests_from` commit for a `pre-existing` kit,
//!    or by the unpacked archive of the published kit the request names
//!    ([`mas_vocab::TestFiles::put_kit`]), once the kit's signature, authority and tree digest
//!    are verified;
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
//! runner will see. It lists the tests within [`RunnerConfig::prepare_timeout`], runs them in
//! another copy within [`RunnerConfig::run_timeout`], and gives them a runner's `PATH`.
//!
//! # Python
//!
//! The adapter, `python_unittest.py`, discovers and runs `unittest` tests in one process, that
//! of the code under test. If a module cannot be imported, the tests declared in it have
//! failed, as when a class or module fixture fails.
//!
//! `HOME` is an empty directory and `KUBECONFIG` is `/dev/null`, unless
//! [`RunnerConfig::test_env`] says otherwise. The packages that the runner's user has installed for
//! themselves can still be imported: `PYTHONUSERBASE` leads there.
//!
//! # Go
//!
//! The adapter is a program of [`mas_go`], built when the first request needs it. It runs
//! `go test ./...` and is no part of the process under test. What is different:
//!
//! - The provider takes effect when the tests are compiled: its checkout replaces its modules
//!   in a copy of the subject's `go.mod`. Without its old behaviour its files are read as with
//!   the build tag [`mas_go::OLD_PATH_OFF_TAG`]. A consumer's own files never are: they are
//!   built as they are for everybody else. The tag itself is only set where a provider tests
//!   itself.
//! - Two tests are declared besides: that all packages compile, [`mas_go::COMPILES`], and that
//!   all tests do, [`mas_go::TESTS_COMPILE`]. Tests in a package that does not compile have
//!   failed. Without any package there is only the first. If a patch then adds packages, its runs have
//!   the second as well, as one more declared test.
//! - If the consumer's `go.mod` requires modules that the provider has, one more test is declared:
//!   that it goes on requiring one, and using what it used of them before the change
//!   ([`mas_go::FROM_PROVIDER`] and their paths). So a consumer that copies them does not pass.
//! - Listing builds everything with the old behaviour. If that does not compile, or `go vet`
//!   objects, `control` is not run: it fails with the pseudo-test
//!   `mas-runner:broken-without-change`, and its log has what the compiler says. It would fail
//!   whatever the provider removes, and proves nothing. Whether the provider is at fault shows
//!   `mas-runner:builds-with-its-own-versions`: it passes if everything is in order without
//!   the provider's checkout, with the version that `go.mod` names, fails if it is not, and is left
//!   out if nobody can tell here. All other runs are as usual.
//!   Nor is a `control` run for a ticket ever broken: its tests are written before the code, so they
//!   are run, and those that do not compile have failed.
//! - A run without the old behaviour in which only tests do not compile, as they use what the
//!   provider has no longer, also fails `mas-runner:tests-use-what-is-gone`, and its log has the
//!   compiler's lines. No patch can mend that, as it cannot change tests.
//! - If a consumer builds with its own `go.mod` before the change, without the provider's
//!   checkout, it has to do so afterwards as well: otherwise its branch would be broken once the
//!   patch is merged. As only a machine that can download the provider's modules can tell, no
//!   kit declares that test, [`mas_go::OWN_GO_MOD`]. `green` and `regression` run it if the
//!   answer for the commit before the change was yes on this machine, or if the patch adds a
//!   `replace` of the provider's modules or one that leads out of the repository. Then it counts
//!   as one more declared test. Otherwise the log says that it was not checked, and why. In
//!   `regression` the tests that use the provider have to pass in this way as well.
//! - The realm says which build tags are set, and in which packages tests are neither declared nor
//!   run, though they have to compile ([`mas_vocab::kinds::GoSettings`]). That holds for kits
//!   as well.
//! - A kit replaces all `*_test.go` files, while `testdata` directories stay, with the kit's
//!   files put over them. After a run the kit's files must be as they were, and there must be no
//!   other `*_test.go`.
//! - Modules are downloaded beforehand, by programs that see this process's environment and
//!   [`RunnerConfig::go_env`] but run no code of a repository. The tests are built and run
//!   with `GOPROXY=off`.
//! - A module that this machine does not have is no verdict on anybody's code, nor is a `go.mod` that
//!   asks for a newer Go: the request is released, for as long as that takes, with the module, its
//!   version and one of two reasons. What was said while it was fetched is only logged, as such
//!   messages can contain credentials. But what only a patch asks for may not exist at all, and
//!   waiting may be in vain. After [`RunnerConfig::version_patience`] the run has failed for it,
//!   with the test that needs it, which is [`mas_go::COMPILES`] or [`mas_go::OWN_GO_MOD`]. That is so
//!   for a module that is neither in `go.mod` or `go.sum` of the commit before the change nor in those
//!   of the provider's checkout, for a Go that is newer than all these ask for, and for a version
//!   that does not exist, as far as the module proxy or repository says, and that they do not name.
//!   A `control` run never fails for it, nor does any if that commit cannot be read. If other tests
//!   have failed anyway, there is evidence at once, without that test.
//! - All runs have their checkouts in the same place below [`RunnerConfig::work_dir`], one after the
//!   other, so that what Go has compiled for one is of use to the next. Two at the same time have
//!   different places. The names of the checkouts depend on their files besides Go code, since Go does
//!   not see for itself if a C header in another directory has changed.
//! - `t.TempDir()` lies in the run's own directory, whose path is kept short: tests can listen on
//!   sockets there if that of [`RunnerConfig::work_dir`] is not long.
//!
//! # What the statement lists
//!
//! `passed_tests` has the tests that passed in every run, `failed_tests` those that failed
//! in one or that one did not complete.
//!
//! When a run ends other than by its tests failing, `failed_tests` also has a pseudo-test
//! that says why: `mas-runner:timeout`, `mas-runner:exited`, `mas-runner:report`,
//! `mas-runner:declared-tests`, `mas-runner:test-tree` or, instead of a `control` run,
//! `mas-runner:broken-without-change`. It is counted as executed. No run can pass it, so a
//! `control` run that was cut off, perhaps only because the machine was slow, never has an
//! answer in `green` and proves nothing.
//!
//! `mas-runner:tests-use-what-is-gone` is one as well, but comes on top of the tests that failed for
//! that reason. As these are all there, it is counted as declared, too, and nothing is missing.
//!
//! # `pre-existing` kits
//!
//! The declared tests are those found in a plain checkout of the commit the tests come
//! from, next to the request's fixture with the old path on. The manifest hence does not
//! depend on the subject: `control`, `green` and `regression` share it, and a patch cannot
//! influence what it is expected to run. (Tests whose ids differ from one listing to the
//! next, because they contain a temporary path or a random number, fail for that reason.)
//!
//! For a ticket the tests of `control` and `green` come from a commit that has the code as well,
//! as in Python tests can only be named if they can be imported. In Go they are read from
//! their source, and listed next to the commit before the change. So a module that the code
//! makes up fails the runs, and does not keep the tests from being listed for ever.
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
mod named;
mod process;
mod runner;
mod suite;
mod trial;

pub use runner::{interpreter, Outcome, Processed, Runner, RunnerConfig, RunnerError};
pub use trial::{Reason, Step, Trial, TrialConfig, TrialError, TrialRun, Tried};
