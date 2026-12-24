//! What is particular to HTTP: authentication, blobs, malformed requests, limits,
//! configuration files.

mod common;

use common::*;
use mas_client::Client;
use mas_core::{OutOpts, Space, SpaceError, Template, Tuple};
use mas_kernel::{Config, Kernel};
use mas_server::{
    serve, serve_on, token_hash, BlobDir, Limits, ServerConfig, ServerError, ServerState,
    TokenEntry,
};
use mas_vocab::{BlobStore, FsBlobStore};

const EMPTY: &str = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn authorized(line: &str) -> String {
    format!("{line} HTTP/1.1\r\nAuthorization: Bearer {ANN}")
}

/// Number of files in a directory and those below.
fn files(dir: &std::path::Path) -> usize {
    let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    entries
        .map(|p| if p.is_dir() { files(&p) } else { 1 })
        .sum()
}

#[tokio::test]
async fn requests_without_a_known_token_are_refused() {
    let server = server().await;
    let heads = [
        "GET /v1/info HTTP/1.1".to_owned(),
        "GET /v1/info HTTP/1.1\r\nAuthorization: Bearer".to_owned(),
        "GET /v1/info HTTP/1.1\r\nAuthorization: Bearer ".to_owned(),
        format!("GET /v1/info HTTP/1.1\r\nAuthorization: Basic {ANN}"),
        format!("GET /v1/info HTTP/1.1\r\nAuthorization: Bearer {ANN}x"),
        // The hash is not the token.
        format!(
            "GET /v1/info HTTP/1.1\r\nAuthorization: Bearer {}",
            token_hash(ANN)
        ),
        // Not in open mode.
        "GET /v1/info HTTP/1.1\r\nX-MAS-Principal: ann".to_owned(),
        "POST /v1/space/scan HTTP/1.1".to_owned(),
        "GET /v1/log HTTP/1.1".to_owned(),
        "PUT /v1/blobs HTTP/1.1".to_owned(),
        format!("GET /v1/blobs/{EMPTY} HTTP/1.1"),
    ];
    for head in heads {
        let (status, body) = raw(&server, &head, b"").await;
        assert_eq!(
            (status, code(&body).as_str()),
            (401, "unauthorized"),
            "{head}"
        );
    }
    let (status, _) = raw(&server, "GET /healthz HTTP/1.1", b"").await;
    assert_eq!(status, 200);

    let stranger = server.client("secret-but-wrong");
    let e = stranger
        .scan(&Template::new("dev", "x"), 1)
        .await
        .unwrap_err();
    assert!(matches!(e, SpaceError::UnknownPrincipal { .. }), "{e}");
    assert!(!format!("{e} {e:?} {stranger:?}").contains("secret-but-wrong"));
    // The refusal arrives even while the client is busy sending.
    let e = stranger.put_blob(vec![0; 5_000_000]).await.unwrap_err();
    assert!(matches!(e, SpaceError::UnknownPrincipal { .. }), "{e}");
    assert_eq!(files(server.blobs.path()), 0);
}

#[tokio::test]
async fn blobs_round_trip() {
    let server = server().await;
    let (ann, bob) = (server.client(ANN), server.client(BOB));
    let data: Vec<u8> = (0..MAX_BLOB).map(|i| (i * 7 % 256) as u8).collect();
    let digest = ann.put_blob(data.clone()).await.unwrap();
    assert_eq!(ann.put_blob(data.clone()).await.unwrap(), digest);
    assert_eq!(bob.get_blob(&digest).await.unwrap().unwrap(), data);
    assert_eq!(ann.put_blob(vec![]).await.unwrap(), EMPTY);
    assert_eq!(ann.get_blob(EMPTY).await.unwrap().unwrap().len(), 0);
    let unknown = format!("sha256:{}", "0".repeat(64));
    assert_eq!(ann.get_blob(&unknown).await.unwrap(), None);
    // Two blobs, no temporary files.
    assert_eq!(files(server.blobs.path()), 2);

    // Damage on disk is noticed, and repaired by storing the blob again.
    let hex = &digest[7..];
    let file = format!("sha256/{}/{hex}", &hex[..2]);
    std::fs::write(server.blobs.path().join(file), "x").unwrap();
    let e = ann.get_blob(&digest).await.unwrap_err();
    assert!(matches!(e, SpaceError::Internal { .. }), "{e}");
    ann.put_blob(data.clone()).await.unwrap();
    assert_eq!(ann.get_blob(&digest).await.unwrap().unwrap(), data);
}

#[tokio::test]
async fn the_file_store_of_mas_vocab_can_share_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let ours = BlobDir::open(dir.path().join("new/blobs")).unwrap();
    let theirs = FsBlobStore::open(ours.path()).unwrap();
    let digest = ours.put(b"from the server").unwrap();
    let parsed = digest.parse().unwrap();
    assert_eq!(theirs.get(&parsed).await.unwrap(), b"from the server");
    let digest = theirs.put(b"from the file store").await.unwrap();
    let read = ours.get(&digest.to_string()).unwrap();
    assert_eq!(read.unwrap(), b"from the file store");
}

#[tokio::test]
async fn only_digests_name_blobs() {
    let server = server().await;
    let ann = server.client(ANN);
    let outside = server.blobs.path().parent().unwrap().join("mas-outside");
    let hex = "a".repeat(64);
    let bad = [
        hex.clone(),
        format!("sha256:{}", &hex[1..]),
        format!("sha256:{hex}a"),
        format!("sha256:{}", "A".repeat(64)),
        format!("sha256:{}g", &hex[1..]),
        format!("sha512:{hex}"),
        format!("SHA256:{hex}"),
        "sha256:".into(),
        format!("sha256:../{}", &hex[3..]),
        format!("sha256:{}", outside.display()),
    ];
    for digest in &bad {
        let e = ann.get_blob(digest).await.unwrap_err();
        assert!(matches!(e, SpaceError::Invalid { .. }), "{e}");
        // The server does not rely on the client for that.
        let encoded = digest.replace('/', "%2F").replace('.', "%2e");
        let head = authorized(&format!("GET /v1/blobs/{encoded}"));
        let (status, body) = raw(&server, &head, b"").await;
        assert_eq!((status, code(&body).as_str()), (400, "invalid"), "{digest}");
    }
    for (path, expected) in [
        ("/v1/blobs/..%2F..%2Fetc%2Fpasswd", 400),
        ("/v1/blobs/%00", 400),
        ("/v1/blobs/%ff", 400),
        ("/v1/blobs/../../etc/passwd", 404),
        ("/v1/blobs/sha256:../../../etc/passwd", 404),
        ("/v1/blobs//etc/passwd", 404),
    ] {
        let (status, body) = raw(&server, &authorized(&format!("GET {path}")), b"").await;
        assert_eq!(status, expected, "{path}");
        code(&body);
    }
}

#[tokio::test]
async fn oversized_bodies_are_refused() {
    let server = server().await;
    let ann = server.client(ANN);
    for size in [MAX_BLOB + 1, 10_000_000] {
        let e = ann.put_blob(vec![0; size]).await.unwrap_err();
        assert!(matches!(e, SpaceError::Limit { .. }), "{e}");
    }
    let (status, _) = raw(&server, &authorized("PUT /v1/blobs"), &[0; MAX_BLOB + 1]).await;
    assert_eq!(status, 413);
    assert_eq!(files(server.blobs.path()), 0);
    let big = Tuple::new("dev", "x").payload("x".repeat(100_000));
    let e = ann.out(big, OutOpts::new()).await.unwrap_err();
    assert!(matches!(e, SpaceError::Limit { .. }), "{e}");
    assert_eq!(ann.info().await.unwrap().rev, 0);
}

#[tokio::test]
async fn malformed_requests_get_json_errors() {
    let server = server().await;
    let nested = format!("{{\"tuple\":{}", "[".repeat(50_000));
    for (line, body, expected) in [
        ("POST /v1/space/out", "", (400, "invalid")),
        ("POST /v1/space/out", "{", (400, "invalid")),
        ("POST /v1/space/out", nested.as_str(), (400, "invalid")),
        (
            "POST /v1/space/rd",
            r#"{"template": {"space": "dev", "kind": "x"}, "timeout": 1}"#,
            (400, "invalid"),
        ),
        (
            "POST /v1/space/renew",
            r#"{"id": -1, "fence": 0}"#,
            (400, "invalid"),
        ),
        (
            "POST /v1/space/renew",
            r#"{"id": 1, "fence": 0}"#,
            (409, "lease_lost"),
        ),
        (
            "POST /v1/space/scan",
            r#"{"template": {"space": "secret", "kind": "x"}, "limit": 1}"#,
            (403, "denied"),
        ),
        ("GET /v1/space/rd", "", (405, "method_not_allowed")),
        ("POST /v1/space/eval", "", (404, "not_found")),
        ("GET /", "", (404, "not_found")),
    ] {
        let (status, answer) = raw(&server, &authorized(line), body.as_bytes()).await;
        assert_eq!(
            (status, code(&answer).as_str()),
            expected,
            "{line} {body:.80}"
        );
    }
    let body = r#"{"tuple": {"space": "dev", "kind": "x", "fields": {"n": 1}}}"#;
    let (status, _) = raw(&server, &authorized("POST /v1/space/out"), body.as_bytes()).await;
    assert_eq!(status, 200);
    let body = r#"{"template": {"space": "dev", "kind": "y"}}"#;
    let answer = raw(
        &server,
        &authorized("POST /v1/space/claim"),
        body.as_bytes(),
    )
    .await;
    assert_eq!(answer, (200, "null".into()));
}

fn toml(token: &str) -> String {
    format!(
        r#"
        listen = "127.0.0.1:0"
        database = "space.sqlite"
        blobs = "store/blobs"
        [[tokens]]
        principal = "ann"
        sha256 = "{token}"
        [limits]
        max_wait_ms = 100
        [kernel]
        space_id = "from-a-file"
        [[kernel.principals]]
        name = "ann"
        role = "worker"
        [[kernel.rules]]
        role = "worker"
        space = "*"
        kind = "*"
        verbs = ["out", "read"]
        "#
    )
}

#[tokio::test]
async fn a_server_runs_from_a_file_and_keeps_its_state() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("server.toml");
    std::fs::write(&file, toml(&token_hash(ANN))).unwrap();
    let config = ServerConfig::load(&file).unwrap();
    assert_eq!(
        config.limits.max_blob_bytes,
        Limits::default().max_blob_bytes
    );

    let server = serve(config.clone()).await.unwrap();
    let ann = Client::new(&server.url(), ANN).unwrap();
    ann.out(Tuple::new("s", "k"), OutOpts::new()).await.unwrap();
    let digest = ann.put_blob("content").await.unwrap();
    server.shutdown().await.unwrap();

    let json = dir.path().join("server.json");
    std::fs::write(&json, serde_json::to_string(&config).unwrap()).unwrap();
    assert_eq!(ServerConfig::load(&json).unwrap(), config);
    let server = serve(ServerConfig::load(&json).unwrap()).await.unwrap();
    let ann = Client::new(&server.url(), ANN).unwrap();
    let info = ann.info().await.unwrap();
    assert_eq!((info.space_id.as_str(), info.rev), ("from-a-file", 1));
    assert_eq!(ann.get_blob(&digest).await.unwrap().unwrap(), "content");
    server.shutdown().await.unwrap();
}

/// A server that is killed while it stores a blob leaves an unfinished file behind.
#[tokio::test]
async fn unfinished_blobs_are_removed_at_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("server.toml");
    std::fs::write(&file, toml(&token_hash(ANN))).unwrap();
    let config = ServerConfig::load(&file).unwrap();
    let blobs = BlobDir::open(&config.blobs).unwrap();
    let digest = blobs.put(b"content").unwrap();
    let hex = &digest[7..];
    let shard = config.blobs.join("sha256").join(&hex[..2]);
    let unfinished = shard.join(".incoming-Ab12Cd");
    std::fs::write(&unfinished, "cont").unwrap();

    let server = serve(config.clone()).await.unwrap();
    assert!(!unfinished.exists());
    assert_eq!(files(&config.blobs), 1);
    assert_eq!(blobs.get(&digest).unwrap().unwrap(), b"content");

    // Not by a second server, which finds the database in use: this one may be writing.
    std::fs::write(&unfinished, "cont").unwrap();
    assert!(serve(config).await.is_err());
    assert!(unfinished.exists());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn bad_configurations_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let load = |name: &str, text: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, text).unwrap();
        ServerConfig::load(&file)
    };
    let good = toml(&token_hash(ANN));
    assert!(load("a.toml", &good).is_ok());
    for (name, text) in [
        ("a.yaml", good.clone()),
        ("a.toml", good.replace("blobs =", "blob =")),
        ("a.toml", good.replace("max_wait_ms", "max_wait")),
        ("a.json", good.clone()),
    ] {
        assert!(
            matches!(load(name, &text), Err(ServerError::Config(_))),
            "{text}"
        );
    }
    let mut config = load("a.toml", &toml("plain-text-token")).unwrap();
    assert!(matches!(
        serve(config.clone()).await,
        Err(ServerError::Config(_))
    ));
    config.tokens = vec![TokenEntry::new("ann", "x"), TokenEntry::new("bob", "x")];
    assert!(matches!(
        serve(config.clone()).await,
        Err(ServerError::Config(_))
    ));
    config.tokens = vec![TokenEntry::new("nobody", "x")];
    let e = serve(config).await.err().unwrap();
    assert!(matches!(
        e,
        ServerError::Space(SpaceError::UnknownPrincipal { .. })
    ));

    let blobs = BlobDir::open(dir.path()).unwrap();
    let limits = Limits {
        max_wait_ms: 0,
        ..Limits::default()
    };
    assert!(ServerState::new(blobs.clone(), &[], limits).is_err());
    let state = ServerState::new(blobs, &[TokenEntry::new("x", "x")], Limits::default()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let kernel = Kernel::in_memory(Config::default()).unwrap();
    assert!(serve_on(listener, kernel, state).is_err());
}

/// An operator may put the token itself where its hash belongs, or elsewhere.
#[test]
fn configuration_errors_do_not_repeat_values() {
    let dir = tempfile::tempdir().unwrap();
    let hash = format!("sha256 = \"{}\"", token_hash(ANN));
    let good = toml(&token_hash(ANN));
    let entry = format!("[[tokens]]\n        principal = \"ann\"\n        {hash}");
    assert!(good.contains(&entry));
    let toml = |to: &str| ("a.toml", good.replace(&entry, to));
    let json = |tokens: &str| {
        let text = format!(r#"{{"database": "d", "blobs": "b", "tokens": {tokens}}}"#);
        ("a.json", text)
    };
    for (name, text) in [
        toml("[[tokens]]\nprincipal = 'ann'\ntoken = 'S3CRET'"),
        toml("[[tokens]]\nprincipal = 'ann'\nsha256 = 'S3CRET"),
        toml("[[tokens]]\nprincipal = 'ann'\nsha256 = S3CRET"),
        toml("tokens = ['S3CRET']"),
        toml("tokens = 'S3CRET\", expected'"),
        json(r#"[{"principal": "ann", "token": "S3CRET"}]"#),
        json(r#"["S3CRET"]"#),
        json(r#""S3CRET""#),
        json(r#"["S3CRET"#),
    ] {
        let file = dir.path().join(name);
        std::fs::write(&file, &text).unwrap();
        let e = ServerConfig::load(&file).unwrap_err();
        assert!(matches!(e, ServerError::Config(_)));
        assert!(!format!("{e} {e:?}").contains("S3CRET"), "{e}");
        assert!(e.to_string().contains("line "), "{e}");
    }
}
