//! How the client reads answers and repeats requests, against a scripted server.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mas_client::{Client, ClientConfig};
use mas_core::{OutOpts, Space, SpaceError, Step, Template, Tuple, Verb};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Status and body of an answer; status 0 closes the connection instead.
type Script = Vec<(u16, String)>;

struct Scripted {
    url: String,
    /// The JSON bodies received.
    seen: Arc<Mutex<Vec<Value>>>,
}

impl Scripted {
    /// Answers one request per connection, repeating the last line of the script.
    async fn new(script: Script) -> Scripted {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut n = 0;
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut data = Vec::new();
                let body = loop {
                    let mut buf = [0; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    data.extend_from_slice(&buf[..read]);
                    let text = String::from_utf8_lossy(&data).to_lowercase();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        assert_ne!(read, 0, "request ended early");
                        continue;
                    };
                    let length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .map_or(0, |l| l.parse().unwrap());
                    if body.len() >= length {
                        break body.to_owned();
                    }
                };
                log.lock()
                    .unwrap()
                    .push(serde_json::from_str(&body).unwrap_or(Value::Null));
                let (status, answer) = &script[n.min(script.len() - 1)];
                n += 1;
                if *status != 0 {
                    let answer = format!(
                        "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{answer}",
                        answer.len()
                    );
                    let _ = stream.write_all(answer.as_bytes()).await;
                }
            }
        });
        Scripted { url, seen }
    }

    fn client(&self) -> Client {
        let config = ClientConfig {
            retries: 2,
            backoff_base: Duration::from_millis(1),
            ..ClientConfig::default()
        };
        Client::new(&self.url, "tok").unwrap().with_config(config)
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

fn t() -> Template {
    Template::new("s", "k")
}

#[tokio::test]
async fn every_error_variant_survives_the_wire() {
    let errors = [
        SpaceError::Denied {
            principal: "p".into(),
            verb: Verb::Take,
            space: "s".into(),
            kind: "k".into(),
        },
        SpaceError::LeaseLost { id: 1, fence: 2 },
        SpaceError::invalid("m"),
        SpaceError::limit("m"),
        SpaceError::IdemConflict { key: "k".into() },
        SpaceError::UnknownPrincipal { name: "n".into() },
        SpaceError::internal("m"),
        SpaceError::unavailable("m"),
    ];
    for e in errors {
        let mut body = serde_json::to_value(&e).unwrap();
        body.as_object_mut()
            .unwrap()
            .entry("message")
            .or_insert("text".into());
        let server = Scripted::new(vec![(500, body.to_string())]).await;
        assert_eq!(
            server.client().rd(&t(), Duration::ZERO).await,
            Err(e.clone())
        );
        // Only being unavailable is worth trying again.
        let requests = if matches!(e, SpaceError::Unavailable { .. }) {
            3
        } else {
            1
        };
        assert_eq!(server.requests(), requests, "{e}");
    }
}

#[tokio::test]
async fn answers_from_something_else_than_the_server() {
    for (status, transient) in [
        (404, false),
        (302, false),
        (400, false),
        (502, true),
        (429, true),
    ] {
        let server = Scripted::new(vec![(status, "<html>tok".into())]).await;
        let e = server.client().rd(&t(), Duration::ZERO).await.unwrap_err();
        assert_eq!(
            matches!(e, SpaceError::Unavailable { .. }),
            transient,
            "{e}"
        );
        assert_eq!(matches!(e, SpaceError::Invalid { .. }), !transient, "{e}");
        assert!(!e.to_string().contains("tok"), "{e}");
    }
    // An unknown token: those who go on trying for ever must be able to tell.
    let unknown = r#"{"code":"unauthorized","message":"the bearer token is not known"}"#;
    for body in [unknown, "<html>"] {
        let server = Scripted::new(vec![(401, body.into())]).await;
        let e = server.client().rd(&t(), Duration::ZERO).await.unwrap_err();
        assert!(matches!(e, SpaceError::UnknownPrincipal { .. }), "{e}");
        assert_eq!(server.requests(), 1);
    }
    let server = Scripted::new(vec![(200, "<html>".into())]).await;
    let e = server.client().info().await.unwrap_err();
    assert!(matches!(e, SpaceError::Unavailable { .. }), "{e}");
}

#[tokio::test]
async fn repetitions_share_a_generated_key_and_calls_do_not() {
    let server = Scripted::new(vec![(0, String::new())]).await;
    let client = server.client();
    let step = Step::new().take(t());
    client.step(&step, Duration::ZERO).await.unwrap_err();
    client.step(&step, Duration::ZERO).await.unwrap_err();
    client
        .out(Tuple::new("s", "k"), OutOpts::new())
        .await
        .unwrap_err();
    let seen = server.seen.lock().unwrap().clone();
    let keys: Vec<&str> = seen
        .iter()
        .map(|r| {
            let key = r["step"]["idem"].as_str().or(r["opts"]["idem"].as_str());
            key.unwrap()
        })
        .collect();
    assert_eq!(keys.len(), 9);
    for call in keys.chunks(3) {
        assert!(call.iter().all(|k| *k == call[0]), "{keys:?}");
    }
    assert!(keys[0] != keys[3] && keys[3] != keys[6]);
}

#[tokio::test]
async fn failures_in_a_row_are_counted_not_all_failures() {
    let (null, broken) = ((200, "null".to_owned()), (0, String::new()));
    let script = [&broken, &broken, &null, &broken, &broken, &null, &broken]
        .into_iter()
        .cloned()
        .collect();
    let server = Scripted::new(script).await;
    let e = server.client().rd(&t(), Duration::from_secs(20)).await;
    assert!(matches!(e, Err(SpaceError::Unavailable { .. })), "{e:?}");
    assert_eq!(server.requests(), 9);
}

/// A server that accepts connections, reads and never answers.
async fn silent() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                while let Ok(1..) = stream.read(&mut buf).await {}
            });
        }
    });
    url
}

/// All other settings are the defaults, so there would be time for many repetitions.
fn with_grace(url: &str, grace: Duration) -> Client {
    let config = ClientConfig {
        grace,
        ..ClientConfig::default()
    };
    Client::new(url, "tok").unwrap().with_config(config)
}

/// Runs a call that must fail as unavailable and returns how long it took.
async fn failing<T: std::fmt::Debug>(
    call: impl std::future::Future<Output = mas_core::Result<T>>,
) -> Duration {
    let started = Instant::now();
    let e = call.await.unwrap_err();
    assert!(matches!(e, SpaceError::Unavailable { .. }), "{e}");
    started.elapsed()
}

#[tokio::test]
async fn an_unresponsive_server_costs_one_grace_beyond_the_timeout() {
    let grace = Duration::from_millis(500);
    let client = with_grace(&silent().await, grace);
    let (none, some) = (Duration::ZERO, Duration::from_millis(300));
    let step = Step::new().take(t());
    let t = t();
    let took = tokio::join!(
        failing(client.rd(&t, none)),
        failing(client.scan(&t, 1)),
        failing(client.info()),
        failing(client.out(Tuple::new("s", "k"), OutOpts::new())),
        failing(client.release(1, 1, "")),
        failing(client.fail(1, 1, "")),
        failing(client.renew(1, 1, none)),
        failing(client.renew(1, 1, Duration::from_secs(60))),
        failing(client.claim(&t, none, some)),
        failing(client.step(&step, some)),
        failing(client.events(&t, 0, 1, some)),
    );
    // Seven attempts of one grace each would take 3.5 s.
    let limit = Duration::from_millis(2000);
    for d in [
        took.0, took.1, took.2, took.3, took.4, took.5, took.6, took.7, took.8, took.9, took.10,
    ] {
        assert!(d >= grace && d < limit, "{took:?}");
    }
}

#[tokio::test]
async fn a_failing_renewal_is_reported_before_the_lease_asked_for_would_end() {
    let client = with_grace(&silent().await, Duration::from_secs(10));
    let took = failing(client.renew(1, 1, Duration::from_millis(300))).await;
    assert!(took < Duration::from_secs(3), "{took:?}");
}

#[tokio::test]
async fn the_blob_timeout_covers_repetitions() {
    let config = ClientConfig {
        blob_timeout: Duration::from_millis(300),
        ..ClientConfig::default()
    };
    let client = Client::new(&silent().await, "tok")
        .unwrap()
        .with_config(config);
    let digest = format!("sha256:{}", "0".repeat(64));
    let took = tokio::join!(
        failing(client.put_blob("x")),
        failing(client.get_blob(&digest))
    );
    // Seven transfers would take 2.1 s and the pauses 5 s.
    assert!(took.0.max(took.1) < Duration::from_secs(2), "{took:?}");
}

/// Sends the parts of an answer's body at intervals; counts the requests.
async fn slow(parts: Vec<&'static str>, length: usize, gap: Duration) -> (String, Arc<Mutex<u32>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(0));
    let count = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            *count.lock().unwrap() += 1;
            let parts = parts.clone();
            tokio::spawn(async move {
                let _ = stream.read(&mut [0; 4096]).await;
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
                let _ = stream.write_all(head.as_bytes()).await;
                for part in parts {
                    tokio::time::sleep(gap).await;
                    let _ = stream.write_all(part.as_bytes()).await;
                }
                // Keeps the connection open.
                let _ = stream.read(&mut [0; 4096]).await;
            });
        }
    });
    (url, requests)
}

#[tokio::test]
async fn a_long_answer_may_take_longer_than_the_grace_but_not_stall() {
    let grace = Duration::from_millis(1000);
    let parts = vec![
        "{\"tuples\"",
        ":[],",
        "\"rev\":",
        "7,\"trun",
        "cated\":false}",
    ];
    let length = parts.iter().map(|p| p.len()).sum();
    let (url, requests) = slow(parts, length, Duration::from_millis(300)).await;
    let all = with_grace(&url, grace).scan(&t(), 9).await.unwrap();
    assert_eq!((all.rev, *requests.lock().unwrap()), (7, 1));

    let (url, requests) = slow(vec!["{"], 100, Duration::ZERO).await;
    let took = failing(with_grace(&url, grace).scan(&t(), 9)).await;
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert_eq!(*requests.lock().unwrap(), 1);
}

#[tokio::test]
async fn https_is_spoken_before_the_token_is_shown() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let call = tokio::spawn(async move {
        let client = with_grace(&url, Duration::from_secs(5));
        client.info().await.unwrap_err()
    });
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut hello = [0; 3];
    stream.read_exact(&mut hello).await.unwrap();
    // A TLS handshake record.
    assert_eq!(hello[..2], [0x16, 0x03]);
    drop((stream, listener));
    let e = call.await.unwrap();
    assert!(matches!(e, SpaceError::Unavailable { .. }), "{e}");
}

#[tokio::test]
async fn blobs_are_checked_against_their_digest() {
    let digest = format!("sha256:{}", "0".repeat(64));
    let body = json!({ "digest": digest }).to_string();
    let server = Scripted::new(vec![(200, body)]).await;
    let e = server.client().put_blob("x").await.unwrap_err();
    assert!(matches!(e, SpaceError::Internal { .. }), "{e}");
    let e = server.client().get_blob(&digest).await.unwrap_err();
    assert!(matches!(e, SpaceError::Internal { .. }), "{e}");
}

#[test]
fn the_token_and_the_url_are_checked_without_being_shown() {
    let e = Client::new("http://x", "hush\nhush").unwrap_err();
    assert!(!e.to_string().contains("hush"), "{e}");
    for url in [
        "",
        "x",
        "ftp://x",
        "http://u:hush@x",
        "http://hush@x",
        "http://x?hush",
    ] {
        let e = Client::new(url, "t").unwrap_err();
        assert!(matches!(e, SpaceError::Invalid { .. }), "{url}");
        assert!(!e.to_string().contains("hush"), "{e}");
    }
    let client = Client::new("https://x/behind/", "hush").unwrap();
    let shown = format!("{client:?} {client:#?}");
    assert!(shown.contains("https://x/behind\"") && !shown.contains("hush"));
}
