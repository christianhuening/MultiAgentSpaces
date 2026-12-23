#![allow(dead_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use mas_client::{Client, ClientConfig};
use mas_core::{Principal, Rule, Verb};
use mas_kernel::{Config, Kernel};
use mas_server::{serve_on, BlobDir, Limits, ServerHandle, ServerState, TokenEntry};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const ANN: &str = "token-of-ann";
pub const BOB: &str = "token-of-bob";
pub const ROOT: &str = "token-of-root";
pub const MAX_BLOB: usize = 100_000;

pub const LONG: Duration = Duration::from_secs(20);
pub const TTL: Duration = Duration::from_secs(60);

pub struct TestServer {
    pub handle: ServerHandle,
    pub blobs: tempfile::TempDir,
}

/// Workers `ann` and `bob` may do everything except in the space `secret`; `root` is
/// the admin and may do nothing in any space.
pub fn kernel_config() -> Config {
    use Verb::*;
    Config {
        space_id: "test".into(),
        principals: vec![
            Principal::new("ann", "worker").owner("Ann"),
            Principal::new("bob", "worker"),
            Principal::new("root", "admin"),
        ],
        rules: vec![Rule::role("worker", "dev", "*", [Out, Read, Take, Claim])],
        ..Config::default()
    }
}

pub async fn start(kernel: Config, limits: Limits) -> TestServer {
    let blobs = tempfile::tempdir().unwrap();
    let tokens = if kernel.open_mode {
        vec![]
    } else {
        vec![
            TokenEntry::new("ann", ANN),
            TokenEntry::new("bob", BOB),
            TokenEntry::new("root", ROOT),
        ]
    };
    let state = ServerState::new(BlobDir::open(blobs.path()).unwrap(), &tokens, limits).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let handle = serve_on(listener, Kernel::in_memory(kernel).unwrap(), state).unwrap();
    TestServer { handle, blobs }
}

/// A server that holds no request longer than 200 ms.
pub async fn server() -> TestServer {
    let limits = Limits {
        max_wait_ms: 200,
        max_request_bytes: 100_000,
        max_blob_bytes: MAX_BLOB,
    };
    start(kernel_config(), limits).await
}

impl TestServer {
    pub fn client(&self, token: &str) -> Client {
        Client::new(&self.handle.url(), token).unwrap()
    }

    /// Operations in the kernel's log, in order.
    pub async fn ops(&self) -> Vec<String> {
        let log = self.handle.kernel().log(0, 1000).await.unwrap();
        log.into_iter().map(|r| r.op).collect()
    }
}

pub fn impatient() -> ClientConfig {
    ClientConfig {
        retries: 3,
        backoff_base: Duration::from_millis(5),
        backoff_max: Duration::from_millis(20),
        ..ClientConfig::default()
    }
}

/// Sits between client and server and swallows answers: the server has done its work,
/// but the client sees only a broken connection.
pub struct LossyProxy {
    pub url: String,
    pub to_lose: Arc<AtomicUsize>,
}

impl LossyProxy {
    pub async fn before(server: &TestServer) -> LossyProxy {
        let upstream = server.handle.local_addr();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let to_lose = Arc::new(AtomicUsize::new(0));
        let counter = to_lose.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                tokio::spawn(forward(client, upstream, counter.clone()));
            }
        });
        LossyProxy { url, to_lose }
    }

    pub fn lose(&self, answers: usize) {
        self.to_lose.store(answers, Ordering::SeqCst);
    }

    pub fn left(&self) -> usize {
        self.to_lose.load(Ordering::SeqCst)
    }

    pub fn client(&self, token: &str) -> Client {
        Client::new(&self.url, token)
            .unwrap()
            .with_config(impatient())
    }
}

async fn forward(client: TcpStream, upstream: std::net::SocketAddr, to_lose: Arc<AtomicUsize>) {
    let server = TcpStream::connect(upstream).await.unwrap();
    let (mut from_client, mut to_client) = client.into_split();
    let (mut from_server, mut to_server) = server.into_split();
    let answers = async {
        let mut buf = vec![0; 1 << 16];
        while let Ok(n @ 1..) = from_server.read(&mut buf).await {
            let lose =
                to_lose.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
            if lose.is_ok() || to_client.write_all(&buf[..n]).await.is_err() {
                return;
            }
        }
    };
    // Whichever side ends first ends both.
    tokio::select! {
        _ = tokio::io::copy(&mut from_client, &mut to_server) => {}
        () = answers => {}
    }
}

/// Sends bytes as they are and returns the status code and the body of the answer.
pub async fn raw(server: &TestServer, head: &str, body: &[u8]) -> (u16, String) {
    let mut stream = TcpStream::connect(server.handle.local_addr())
        .await
        .unwrap();
    let head = format!(
        "{head}\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let answer = String::from_utf8_lossy(&answer).into_owned();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    (head[9..12].parse().unwrap(), body.to_owned())
}

pub fn code(body: &str) -> String {
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert!(body["message"].is_string(), "{body}");
    body["code"].as_str().unwrap().to_owned()
}
