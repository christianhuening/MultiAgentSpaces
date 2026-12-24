use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio_util::sync::CancellationToken;

use crate::{Error, Result};

/// A signal this soon after the first is the same one: `timeout` sends it to the process and
/// then to its group.
const SAME: Duration = Duration::from_millis(200);

/// Whether this process was started with SIGHUP ignored, as `nohup` does. Listening for the
/// signal would undo that.
///
/// A child has the same signals ignored, and a shell cannot catch what was ignored when it
/// started. That tells without a system call that takes `unsafe`.
fn hangup_is_ignored() -> bool {
    let mut shell = Command::new("/bin/sh");
    shell.args(["-c", "trap 'exit 3' HUP; kill -HUP $$; exit 0"]);
    shell.stdin(Stdio::null()).stdout(Stdio::null());
    let ended = shell.stderr(Stdio::null()).status();
    ended.is_ok_and(|status| status.success())
}

/// The signals that end a process.
struct Signals {
    interrupt: Signal,
    terminate: Signal,
    /// `None` if it stays ignored.
    hangup: Option<Signal>,
}

impl Signals {
    fn listen() -> std::io::Result<Self> {
        Ok(Signals {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: match hangup_is_ignored() {
                true => None,
                false => Some(signal(SignalKind::hangup())?),
            },
        })
    }

    async fn next(&mut self) -> SignalKind {
        let hung_up = async {
            match &mut self.hangup {
                Some(signal) => signal.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.interrupt.recv() => SignalKind::interrupt(),
            _ = self.terminate.recv() => SignalKind::terminate(),
            _ = hung_up => SignalKind::hangup(),
        }
    }

    /// Cancels the token at the first signal. SIGINT or SIGTERM after that ends the process.
    async fn heed(mut self, cancel: CancellationToken) {
        self.next().await;
        let first = Instant::now();
        cancel.cancel();
        loop {
            let kind = self.next().await;
            if kind != SignalKind::hangup() && first.elapsed() > SAME {
                // What a shell reports for a process that a signal has ended. Nothing is
                // said: whoever holds standard error may be what this process hangs on.
                std::process::exit(128 + kind.as_raw_value());
            }
        }
    }
}

/// A token that is cancelled by SIGINT, SIGTERM or SIGHUP, which a closed terminal sends;
/// SIGHUP stays ignored if it was at the start. With `until_stdin_closes` also at the end
/// of standard input: whoever starts this process and keeps the other end open takes it with
/// him, even if he is killed.
///
/// Stopping in an orderly way can take a while. A second SIGINT or SIGTERM ends the process
/// at once, whatever it is doing; what it leaves behind is that of a crash.
pub fn stop_token(until_stdin_closes: bool) -> Result<CancellationToken> {
    let token = CancellationToken::new();
    let cancel = token.clone();
    let (ready, listening) = mpsc::channel();
    // A thread of its own, so that a second signal is heard also when the program's runtime
    // is stuck or being shut down.
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build();
        let runtime = match runtime {
            Ok(runtime) => runtime,
            Err(e) => return drop(ready.send(Err(e))),
        };
        runtime.block_on(async {
            match Signals::listen() {
                Ok(signals) => {
                    let _ = ready.send(Ok(()));
                    signals.heed(cancel).await;
                }
                Err(e) => drop(ready.send(Err(e))),
            }
        });
    });
    let cannot = |why: String| Error::new(format!("cannot handle signals: {why}"));
    match listening.recv() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(cannot(e.to_string())),
        Err(e) => return Err(cannot(e.to_string())),
    }
    if until_stdin_closes {
        let cancel = token.clone();
        // A thread of its own: the runtime would wait for a blocking read to return.
        std::thread::spawn(move || {
            let mut buffer = [0; 256];
            let mut stdin = std::io::stdin().lock();
            loop {
                match stdin.read(&mut buffer) {
                    Ok(n) if n > 0 => {}
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    _ => break,
                }
            }
            cancel.cancel();
        });
    }
    Ok(token)
}
