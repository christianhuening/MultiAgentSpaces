//! Tests that are ready to be run, for a runner as for a trial.

use std::collections::BTreeSet;
use std::io;
use std::os::unix::fs::PermissionsExt;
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

/// A copy of a checkout and its provider for one process. The paths are the same as before if the
/// checkouts are, so that Go compiles only what is new, see [`same_dir`].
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
        let dir = same_dir(work_dir, "run")?;
        blocking(move || {
            let from: Vec<&Path> = [Some(&subject), fixture.as_ref()]
                .into_iter()
                .flatten()
                .map(PathBuf::as_path)
                .collect();
            // Of both, as what is built in one can have something of the other in it.
            let content = files::content(&from)?;
            let copy = |from: &Path, name: &str| {
                let to = dir.path().join(format!("{name}-{content}"));
                files::copy_dir(from, &to).map(|()| to)
            };
            let subject = copy(&subject, "subject")?;
            let fixture = match fixture {
                Some(from) => copy(&from, "fixture")?,
                None => subject.clone(),
            };
            Ok(Workspace {
                _dir: dir,
                subject,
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

/// Makes a directory that has the same path each time. Go's build cache knows a package by its path,
/// and that of a checkout has all vendored packages in it. If something is there already, because of
/// another run or as the rest of one that was killed, the next free name with a number is taken: nobody
/// gets to see files that are not for them.
pub(crate) fn same_dir(parent: &Path, name: &str) -> io::Result<TempDir> {
    let mut number = 0u32;
    loop {
        let numbered = match number {
            0 => name.to_owned(),
            n => format!("{name}-{n}"),
        };
        let made = tempfile::Builder::new()
            .prefix(&numbered)
            .rand_bytes(0)
            .permissions(PermissionsExt::from_mode(0o700))
            .tempdir_in(parent);
        match made {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => number += 1,
            other => return other,
        }
    }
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

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let entries = fs::read_dir(dir).unwrap();
        let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<_> = names.collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_checkout_has_the_path_of_the_last_one_and_none_of_its_files() {
        let temp = tempfile::tempdir().unwrap();
        let [work, a, b] = ["work", "a", "b"].map(|name| {
            let dir = temp.path().join(name);
            fs::create_dir(&dir).unwrap();
            dir
        });
        fs::write(a.join("a.go"), "package a").unwrap();
        fs::write(a.join("a.h"), "").unwrap();
        fs::write(b.join("b.go"), "package b").unwrap();
        let place = || Workspace::new(&work, a.clone(), Some(b.clone()));
        let paths = |place: &Workspace| (place.subject.clone(), place.fixture.clone());

        let first = place().await.unwrap();
        let begin = paths(&first);
        for path in [&begin.0, &begin.1] {
            // It is no longer than with random characters, as it was.
            let most = work.join("mas-run-123456/subject");
            assert!(path.as_os_str().len() <= most.as_os_str().len());
            fs::write(path.join("left"), "").unwrap();
        }
        // Another run at the same time.
        let second = place().await.unwrap();
        assert_ne!(paths(&second), begin);
        assert_eq!(names(&second.subject), ["a.go", "a.h"]);
        drop(first);
        let third = place().await.unwrap();
        assert_eq!(paths(&third), begin);
        assert_eq!(names(&third.subject), ["a.go", "a.h"]);
        assert_eq!(names(&third.fixture), ["b.go"]);
        drop((second, third));
        assert_eq!(names(&work), [""; 0]);

        // The rest of a run that was killed.
        fs::create_dir_all(&begin.0).unwrap();
        fs::write(begin.0.join("left"), "").unwrap();
        let next = place().await.unwrap();
        assert_ne!(paths(&next), begin);
        assert_eq!(names(&next.subject), ["a.go", "a.h"]);
        drop(next);
        fs::remove_dir_all(work.join("run")).unwrap();

        // A path is for one content of both.
        for (changed, before) in [(&a, "package a"), (&b, "package b")] {
            let name = changed.file_name().unwrap().to_str().unwrap();
            let file = changed.join(format!("{name}.go"));
            fs::write(&file, "package c").unwrap();
            let other = paths(&place().await.unwrap());
            assert!(other.0 != begin.0 && other.1 != begin.1, "{name}");
            fs::write(&file, before).unwrap();
            assert_eq!(paths(&place().await.unwrap()), begin, "{name}");
        }
    }
}
