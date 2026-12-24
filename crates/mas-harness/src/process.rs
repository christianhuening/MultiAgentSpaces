//! Child processes: spawned in their own process group and marked, always killed with all
//! their descendants, even if this process is itself killed.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::Instant;

use crate::cli::{EventMapper, ExitInfo};
#[cfg(unix)]
use crate::guard::Guard;
use crate::redact::Secrets;
use crate::run_mark::RunMark;
use crate::stream::{Emitter, Stop};
use crate::{BillingPath, HarnessError, HarnessEvent};

/// How long a child may take to react to SIGTERM before SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(2);
/// How long to read on once the child itself is gone, not counting time spent waiting for
/// the consumer. Only matters if a process that could not be found still holds the pipe.
const DRAIN: Duration = Duration::from_secs(1);
/// The same including that time, so that such a process cannot prolong a run for ever.
const DRAIN_MAX: Duration = Duration::from_secs(60);
const MAX_LINE: usize = 16 * 1024 * 1024;
const STDERR_TAIL: usize = 4 * 1024;

/// A child's process group and marked descendants, killed when dropped.
pub(crate) struct ProcessGroup {
    #[cfg(unix)]
    pgid: Option<nix::unistd::Pid>,
    /// Leads the group.
    #[cfg(unix)]
    guard: Option<Guard>,
    /// `None` once everything is known to be dead.
    mark: Option<RunMark>,
}

impl ProcessGroup {
    /// Spawns `command` in a new group.
    pub(crate) fn spawn(command: &mut Command, mark: &RunMark) -> io::Result<(Child, Self)> {
        command.kill_on_drop(true);
        mark.apply(command);
        #[cfg(unix)]
        let (guard, pgid) = {
            let guard = Guard::spawn(mark.name())?;
            let gone = || io::Error::other("the guard of the process group has ended");
            let pgid = guard.group().ok_or_else(gone)?;
            command.process_group(pgid.as_raw());
            (guard, pgid)
        };
        let child = command.spawn()?;
        let group = Self {
            #[cfg(unix)]
            pgid: Some(pgid),
            #[cfg(unix)]
            guard: Some(guard),
            mark: Some(mark.clone()),
        };
        Ok((child, group))
    }

    #[cfg(unix)]
    fn signal(&self, signal: nix::sys::signal::Signal) {
        if let Some(pgid) = self.pgid {
            // ESRCH: everybody is gone already.
            let _ = nix::sys::signal::killpg(pgid, signal);
        }
    }

    fn terminate(&self) {
        #[cfg(unix)]
        self.signal(nix::sys::signal::Signal::SIGTERM);
    }

    /// Kills the group. It is not signalled again, so a later process that happens to
    /// reuse the id is safe.
    fn kill_group(&mut self) {
        #[cfg(unix)]
        {
            self.signal(nix::sys::signal::Signal::SIGKILL);
            self.pgid = None;
        }
    }

    /// Kills the group and every descendant that left it, and waits until those are gone.
    pub(crate) async fn finish(&mut self) {
        self.kill_group();
        if let Some(mark) = &self.mark {
            mark.kill_all().await;
        }
        self.mark = None;
        #[cfg(unix)]
        if let Some(mut guard) = self.guard.take() {
            guard.reap().await;
        }
    }

    /// Asks the group to stop, then kills what is left, and reaps the leader.
    async fn shut_down(&mut self, child: &mut Child) {
        self.terminate();
        let _ = tokio::time::timeout(TERM_GRACE, child.wait()).await;
        self.kill_group();
        // Covers a child outside the group; harmless if it is gone.
        let _ = child.start_kill();
        let _ = child.wait().await;
        self.finish().await;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill_group();
        if let Some(mark) = self.mark.take() {
            mark.kill_now();
        }
    }
}

/// Runs a program in `dir` without input, and with no environment but `PATH` and `env`.
/// Whatever it has started is gone afterwards. Returns its exit status; `None` if it could not
/// be started, was killed or took longer than `limit`.
pub async fn exit_status(
    program: impl AsRef<std::ffi::OsStr>,
    args: &[&str],
    env: &[(&str, &str)],
    dir: &std::path::Path,
    limit: Duration,
) -> Option<i32> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let (mut child, mut group) = ProcessGroup::spawn(&mut command, &RunMark::new()).ok()?;
    let ended = tokio::time::timeout(limit, child.wait()).await;
    group.shut_down(&mut child).await;
    ended.ok()?.ok()?.code()
}

/// A child whose stdout lines are turned into events.
pub(crate) struct Job {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) env_remove: Vec<std::ffi::OsString>,
    pub(crate) stdin: Option<String>,
    pub(crate) workspace: PathBuf,
    pub(crate) billing_path: BillingPath,
    /// Masked in the output before the mapper sees it, as a mapper may shorten text.
    pub(crate) secrets: Secrets,
    /// Emitted before any output.
    pub(crate) preface: Vec<HarnessEvent>,
}

impl Job {
    /// Starts the child and a task that drives it to its terminal event.
    pub(crate) fn start(
        self,
        mapper: Box<dyn EventMapper>,
        emitter: Emitter,
    ) -> Result<(), HarnessError> {
        let mut command = Command::new(&self.program);
        command.args(&self.args).current_dir(&self.workspace);
        for name in &self.env_remove {
            command.env_remove(name);
        }
        command
            .envs(&self.env)
            .stdin(if self.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (child, group) =
            ProcessGroup::spawn(&mut command, &RunMark::new()).map_err(|source| {
                HarnessError::Spawn {
                    program: self.program.clone(),
                    source,
                }
            })?;
        tokio::spawn(self.drive(child, group, mapper, emitter));
        Ok(())
    }

    async fn drive(
        self,
        mut child: Child,
        mut group: ProcessGroup,
        mut mapper: Box<dyn EventMapper>,
        emitter: Emitter,
    ) {
        let stdin_task = child.stdin.take().zip(self.stdin).map(|(mut pipe, text)| {
            // A child that does not read its input is not an error.
            tokio::spawn(async move {
                let _ = pipe.write_all(text.as_bytes()).await;
            })
        });
        let billing_path = self.billing_path;
        let result = tokio::select! {
            biased;
            stop = emitter.stopped() => Err(stop),
            events = pump(
                &mut child,
                &mut group,
                mapper.as_mut(),
                &emitter,
                billing_path,
                &self.secrets,
                self.preface,
            ) => Ok(events),
        };
        // Also after a normal exit: a run must not leave background processes behind.
        group.shut_down(&mut child).await;
        if let Some(task) = stdin_task {
            task.abort();
        }

        let mut last = match result {
            Ok(events) => events,
            Err(stop) => {
                if stop == Stop::Dropped {
                    return;
                }
                let mut events = mapper.interrupted();
                events.retain(|event| !event.is_terminal());
                events.push(stop.event());
                events
            }
        };
        if !last.iter().any(HarnessEvent::is_terminal) {
            last.push(HarnessEvent::failed("the run ended without a result"));
        }
        let worked = mapper.model_worked();
        for event in last {
            let event = if worked { event } else { event.without_work() };
            let end = event.is_terminal();
            emitter.emit(stamp(event, billing_path)).await;
            if end {
                break;
            }
        }
    }
}

/// The billing path is decided by the harness, not by whatever a mapper believes.
fn stamp(mut event: HarnessEvent, path: BillingPath) -> HarnessEvent {
    if let HarnessEvent::Usage { billing_path, .. } = &mut event {
        *billing_path = path;
    }
    event
}

/// Reads the child's output to the end and returns the last events, which contain the
/// terminal one unless the mapper failed to produce any.
async fn pump(
    child: &mut Child,
    group: &mut ProcessGroup,
    mapper: &mut dyn EventMapper,
    emitter: &Emitter,
    billing_path: BillingPath,
    secrets: &Secrets,
    preface: Vec<HarnessEvent>,
) -> Vec<HarnessEvent> {
    for event in preface {
        emitter.emit(event).await;
    }
    let mut lines = child.stdout.take().map(LineReader::<ChildStdout>::new);
    let mut stderr = child.stderr.take();
    let mut tail = Tail::default();
    let mut status: Option<ExitStatus> = None;
    let mut wait_error = None;
    let mut drain_until = None;
    let mut drain_max = None;
    let mut chunk = vec![0; 4096];

    while lines.is_some() || stderr.is_some() || status.is_none() {
        let drained = async {
            match drain_until {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            line = next_line(&mut lines), if lines.is_some() => {
                let Some(line) = line else {
                    lines = None;
                    continue;
                };
                let events = mapper.line(&secrets.mask(&line));
                if events.iter().any(HarnessEvent::is_terminal) {
                    return events;
                }
                let before = Instant::now();
                for event in events {
                    emitter.emit(stamp(event, billing_path)).await;
                }
                drain_until = drain_until.map(|at| at + before.elapsed()).min(drain_max);
            }
            read = read_chunk(&mut stderr, &mut chunk), if stderr.is_some() => match read {
                Ok(n) if n > 0 => tail.push(&chunk[..n]),
                _ => stderr = None,
            },
            exit = child.wait(), if status.is_none() && wait_error.is_none() => {
                match exit {
                    Ok(exit) => status = Some(exit),
                    Err(error) => wait_error = Some(error),
                }
                group.finish().await;
                drain_until = Some(Instant::now() + DRAIN);
                drain_max = Some(Instant::now() + DRAIN_MAX);
            }
            () = drained => break,
        }
    }
    mapper.finish(&ExitInfo {
        success: status.is_some_and(|status| status.success()),
        status: match (status, wait_error) {
            (Some(status), _) => status.to_string(),
            (None, Some(error)) => format!("unknown exit status: {error}"),
            (None, None) => "unknown exit status".into(),
        },
        stderr_tail: secrets.scrub(tail.text().trim()),
    })
}

async fn next_line(lines: &mut Option<LineReader<ChildStdout>>) -> Option<String> {
    match lines {
        Some(lines) => lines.next().await,
        None => None,
    }
}

pub(crate) async fn read_chunk<R: AsyncRead + Unpin>(
    pipe: &mut Option<R>,
    chunk: &mut [u8],
) -> io::Result<usize> {
    match pipe {
        Some(pipe) => pipe.read(chunk).await,
        None => Ok(0),
    }
}

/// The last bytes of a stream.
#[derive(Default)]
struct Tail {
    bytes: Vec<u8>,
    cut: bool,
}

impl Tail {
    fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
        let excess = self.bytes.len().saturating_sub(STDERR_TAIL);
        self.bytes.drain(..excess);
        self.cut |= excess > 0;
    }

    /// Without a word that lost its beginning: it could be the rest of a key, which
    /// nobody would recognise.
    fn text(&self) -> String {
        let start = if self.cut {
            let space = self.bytes.iter().position(u8::is_ascii_whitespace);
            space.unwrap_or(self.bytes.len())
        } else {
            0
        };
        String::from_utf8_lossy(&self.bytes[start..]).into_owned()
    }
}

/// Splits a byte stream into lines; tolerates invalid UTF-8 and bounds memory.
struct LineReader<R> {
    inner: R,
    buffer: Vec<u8>,
    /// Bytes of `buffer` known to contain no newline.
    scanned: usize,
    /// The line being read is too long and its rest is dropped.
    skipping: bool,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buffer: Vec::new(),
            scanned: 0,
            skipping: false,
        }
    }

    /// The next line without its terminator. Cancel-safe.
    async fn next(&mut self) -> Option<String> {
        loop {
            if let Some(at) = self.buffer[self.scanned..].iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=self.scanned + at).collect();
                self.scanned = 0;
                return Some(self.finish_line(&line));
            }
            self.scanned = self.buffer.len();
            if self.buffer.len() > MAX_LINE {
                self.skipping = true;
            }
            if self.skipping {
                self.buffer.clear();
                self.scanned = 0;
            }
            match self.inner.read_buf(&mut self.buffer).await {
                Ok(n) if n > 0 => {}
                // End of output; a read error on a pipe is the same to us.
                _ if self.buffer.is_empty() && !self.skipping => return None,
                _ => {
                    let line = std::mem::take(&mut self.buffer);
                    self.scanned = 0;
                    return Some(self.finish_line(&line));
                }
            }
        }
    }

    fn finish_line(&mut self, line: &[u8]) -> String {
        if std::mem::take(&mut self.skipping) {
            return "[output line too long, discarded]".into();
        }
        String::from_utf8_lossy(line).trim_end().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn lines(input: &[u8]) -> Vec<String> {
        let mut reader = LineReader::new(input);
        let mut out = Vec::new();
        while let Some(line) = reader.next().await {
            out.push(line);
        }
        out
    }

    #[tokio::test]
    async fn splits_lines_tolerantly() {
        assert_eq!(
            lines(b"a\r\n\n\xff\nlast").await,
            ["a", "", "\u{fffd}", "last"]
        );
        assert!(lines(b"").await.is_empty());
    }

    #[tokio::test]
    async fn drops_overlong_lines_only() {
        let mut input = vec![b'x'; MAX_LINE * 2];
        input.extend_from_slice(b"\nnext\n");
        assert_eq!(
            lines(&input).await,
            ["[output line too long, discarded]", "next"]
        );
    }

    #[test]
    fn tail_keeps_the_end() {
        let mut tail = Tail::default();
        tail.push(b"whole text");
        assert_eq!(tail.text(), "whole text");
        tail.push(&vec![b'a'; STDERR_TAIL]);
        tail.push(b" end");
        assert_eq!(tail.bytes.len(), STDERR_TAIL);
        assert_eq!(tail.text(), " end");
    }
}
