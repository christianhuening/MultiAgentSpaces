use std::io::Read;
use std::process::{Command, Stdio};

use tokio::signal::unix::{signal, SignalKind};
use tokio_util::sync::CancellationToken;

use crate::{Error, Result};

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

/// A token that is cancelled by SIGINT, SIGTERM or SIGHUP, which a closed terminal sends;
/// SIGHUP stays ignored if it was at the start. With `until_stdin_closes` also at the end
/// of standard input: whoever starts this process and keeps the other end open takes it with
/// him, even if he is killed.
///
/// Must be called from within a Tokio runtime.
pub fn stop_token(until_stdin_closes: bool) -> Result<CancellationToken> {
    let token = CancellationToken::new();
    let listen = |kind| signal(kind).map_err(|e| Error::new(format!("cannot handle signals: {e}")));
    let (mut interrupt, mut terminate) = (
        listen(SignalKind::interrupt())?,
        listen(SignalKind::terminate())?,
    );
    let mut hangup = match hangup_is_ignored() {
        true => None,
        false => Some(listen(SignalKind::hangup())?),
    };
    let cancel = token.clone();
    tokio::spawn(async move {
        let hung_up = async {
            match &mut hangup {
                Some(signal) => signal.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = hung_up => {}
        }
        cancel.cancel();
    });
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
