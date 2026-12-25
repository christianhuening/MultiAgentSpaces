//! Tests that are ready to be run, for a runner as for a trial.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mas_go::{Alone, Options, OwnGoMod, Settings, FROM_PROVIDER};
use mas_trust::OnOff;
use mas_vocab::kinds::GoSettings;
use mas_vocab::{KitFiles, TestFiles};
use tempfile::TempDir;
use tokio::time::Instant;

use crate::adapter::{AdapterError, Problem, Run, Sandbox, Target};
use crate::files::{self, Contents};

/// The tests of a kit, a published one or a realm's own.
#[derive(Debug)]
pub(crate) struct Suite {
    pub(crate) tests: TestFiles,
    /// How the subject is built, if it is in Go.
    pub(crate) settings: Settings,
    pub(crate) files: Files,
    pub(crate) declared: BTreeSet<String>,
    /// How the subject has built without the provider's checkout before the change, if it must
    /// not be worse now.
    pub(crate) alone: Option<Alone>,
}

/// The files that a subject has to have when its tests begin, and still when they are done.
#[derive(Debug, Clone)]
pub(crate) enum Files {
    /// Its realm's own tests.
    Own(Arc<Contents>),
    /// Those of a published kit.
    Kit(Arc<KitFiles>),
}

impl Suite {
    fn target<'a>(&'a self, subject: &'a Path, fixture: &'a Path, old_path: OnOff) -> Target<'a> {
        let mut ids = self.declared.iter().map(String::as_str);
        Target {
            tests: &self.tests,
            subject,
            fixture,
            old_path,
            options: Options {
                settings: &self.settings,
                from_provider: ids.find(|id| id.starts_with(FROM_PROVIDER)),
                own_go_mod: self
                    .alone
                    .as_ref()
                    .map_or(OwnGoMod::Skip, OwnGoMod::Compare),
            },
        }
    }

    /// For downloading what the runs need. It is all the same with the old behaviour and without.
    pub(crate) fn to_fetch<'a>(
        &'a self,
        subject: &'a Path,
        fixture: Option<&'a Path>,
    ) -> Target<'a> {
        self.target(subject, fixture.unwrap_or(subject), OnOff::On)
    }

    /// Runs the tests once, in a place that is used for nothing else.
    pub(crate) async fn run(
        &self,
        sandbox: &Sandbox,
        place: &Workspace,
        old_path: OnOff,
    ) -> Result<Run, AdapterError> {
        // Before the run as well: an earlier one may have changed what was copied.
        let mut intact = self.is_intact(place).await?;
        let target = self.target(&place.subject, &place.fixture, old_path);
        let mut run = sandbox.run(target, &self.declared).await?;
        intact &= self.is_intact(place).await?;
        if !intact {
            run.fail(Problem::TestTree);
        }
        Ok(run)
    }

    async fn is_intact(&self, place: &Workspace) -> io::Result<bool> {
        let files = self.files.clone();
        let root = place.subject.clone();
        let tests = self.tests.dir().in_checkout(&root);
        blocking(move || {
            Ok(match files {
                Files::Own(contents) => contents.are_in(&tests),
                // What cannot even be read is not as it was.
                Files::Kit(files) => files.are_in(&root).unwrap_or(false),
            })
        })
        .await
    }
}

/// A copy of a checkout and its provider for one process.
#[derive(Debug)]
pub(crate) struct Workspace {
    _dir: TempDir,
    pub(crate) subject: PathBuf,
    /// The subject itself if it is its own provider.
    pub(crate) fixture: PathBuf,
}

impl Workspace {
    pub(crate) async fn new(
        work_dir: &Path,
        subject: PathBuf,
        fixture: Option<PathBuf>,
    ) -> io::Result<Self> {
        let dir = temp_dir(work_dir, "mas-run-")?;
        let to = dir.path().join("subject");
        let other = dir.path().join("fixture");
        blocking(move || {
            files::copy_dir(&subject, &to)?;
            let fixture = match fixture {
                Some(from) => {
                    files::copy_dir(&from, &other)?;
                    other
                }
                None => to.clone(),
            };
            Ok(Workspace {
                _dir: dir,
                subject: to,
                fixture,
            })
        })
        .await
    }

    /// To see which tests there are, before there is a [`Suite`]. `asks` for how the subject
    /// builds without the provider's checkout as well.
    pub(crate) fn to_list<'a>(
        &'a self,
        tests: &'a TestFiles,
        settings: &'a Settings,
        old_path: OnOff,
        asks: bool,
    ) -> Target<'a> {
        Target {
            tests,
            subject: &self.subject,
            fixture: &self.fixture,
            old_path,
            options: Options {
                settings,
                from_provider: None,
                own_go_mod: if asks { OwnGoMod::Ask } else { OwnGoMod::Skip },
            },
        }
    }
}

/// What a realm says about building it, for the adapter.
pub(crate) fn settings(go: &GoSettings) -> Settings {
    Settings {
        build_tags: go.build_tags.iter().map(ToString::to_string).collect(),
        skip_packages: go.skip_packages.iter().map(ToString::to_string).collect(),
    }
}

pub(crate) fn temp_dir(parent: &Path, prefix: &str) -> io::Result<TempDir> {
    tempfile::Builder::new().prefix(prefix).tempdir_in(parent)
}

pub(crate) async fn blocking<T: Send + 'static, E: From<io::Error> + Send + 'static>(
    f: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, E> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(io::Error::other)?
}

/// How long a step may take that has to end before `until`. A little less than there is, so
/// that it can still be said what took too long.
pub(crate) fn time_left(until: Instant) -> Duration {
    until.saturating_duration_since(Instant::now()).mul_f32(0.9)
}
