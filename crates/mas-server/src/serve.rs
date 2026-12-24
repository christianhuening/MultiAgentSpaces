use std::future::IntoFuture;
use std::net::SocketAddr;
use std::time::Duration;

use axum::serve::ListenerExt;
use mas_kernel::Kernel;
use socket2::{SockRef, TcpKeepalive};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::{router, BlobDir, ServerConfig, ServerError, ServerState};

/// How long requests still being answered may take when the server stops.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// When to ask a silent client whether it is still there, how often again and how many
/// times. One that vanished without closing its connection is noticed after 15 seconds,
/// so that its waiting operation is withdrawn well before the wait ends.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(5);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const KEEPALIVE_PROBES: u32 = 2;

fn keep_alive(stream: &TcpStream) -> std::io::Result<()> {
    let probes = TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL)
        .with_retries(KEEPALIVE_PROBES);
    SockRef::from(stream).set_tcp_keepalive(&probes)
}

/// A running server. Dropping it stops the server without waiting for it to finish.
#[must_use = "the server stops when its handle is dropped"]
pub struct ServerHandle {
    addr: SocketAddr,
    kernel: Kernel,
    state: ServerState,
    task: JoinHandle<std::io::Result<()>>,
}

/// Opens the space and the blob store and starts serving them.
pub async fn serve(config: ServerConfig) -> Result<ServerHandle, ServerError> {
    // Everything that can be wrong with the configuration comes before the listener.
    let blobs = BlobDir::open(&config.blobs).map_err(ServerError::io(format!(
        "cannot use the blob directory {}",
        config.blobs.display()
    )))?;
    let state = ServerState::new(blobs.clone(), &config.tokens, config.limits)?;
    let kernel = Kernel::open(&config.database, config.kernel)?;
    // Only now that the kernel has locked the database: no other server is using both.
    if let Err(e) = blobs.remove_unfinished() {
        tracing::warn!("cannot remove unfinished blobs: {e}");
    }
    let listener = TcpListener::bind(config.listen)
        .await
        .map_err(ServerError::io(format!(
            "cannot listen on {}",
            config.listen
        )))?;
    serve_on(listener, kernel, state)
}

/// Starts serving a kernel that is already open. The server takes charge of the kernel:
/// [`ServerHandle::shutdown`] closes it.
pub fn serve_on(
    listener: TcpListener,
    kernel: Kernel,
    state: ServerState,
) -> Result<ServerHandle, ServerError> {
    state.check(&kernel)?;
    let addr = listener
        .local_addr()
        .map_err(ServerError::io("cannot tell the listening address"))?;
    if kernel.config().open_mode {
        tracing::warn!("open mode: anybody who reaches {addr} may do anything as anyone");
    }
    let listener = listener.tap_io(|stream| {
        // Answers are written at once; waiting for more only delays them.
        let _ = stream.set_nodelay(true);
        if let Err(e) = keep_alive(stream) {
            tracing::warn!("cannot set up TCP keepalive: {e}");
        }
    });
    let task = axum::serve(listener, router(kernel.clone(), state.clone()))
        .with_graceful_shutdown(state.stopped());
    Ok(ServerHandle {
        addr,
        kernel,
        state,
        task: tokio::spawn(task.into_future()),
    })
}

impl ServerHandle {
    /// The address the server listens on.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// The server's base URL, for a client on the same machine.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The kernel being served.
    pub fn kernel(&self) -> &Kernel {
        &self.kernel
    }

    /// Stops accepting connections, fails waiting requests as unavailable, lets the
    /// others finish for up to ten seconds and closes the space. Once this returns, the
    /// database can be opened again.
    pub async fn shutdown(mut self) -> Result<(), ServerError> {
        self.state.stop();
        match tokio::time::timeout(SHUTDOWN_GRACE, &mut self.task).await {
            Ok(Ok(Err(e))) => tracing::error!("serving ended with: {e}"),
            Ok(Err(e)) => tracing::error!("the server task failed: {e}"),
            Ok(Ok(Ok(()))) => {}
            Err(_) => {
                tracing::warn!("some requests did not finish in time");
                self.task.abort();
            }
        }
        Ok(self.kernel.shutdown().await?)
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.state.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn vanished_clients_are_probed_for() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = TcpStream::connect(addr).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        keep_alive(&stream).unwrap();
        let socket = SockRef::from(&stream);
        assert!(socket.keepalive().unwrap());
        assert_eq!(socket.tcp_keepalive_time().unwrap(), KEEPALIVE_IDLE);
        assert_eq!(socket.tcp_keepalive_retries().unwrap(), KEEPALIVE_PROBES);
    }
}
