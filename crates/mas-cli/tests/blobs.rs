//! The hub's blob store, seen from somebody who does not trust the hub.

use mas_cli::HttpBlobStore;
use mas_client::Client;
use mas_trust::Digest;
use mas_vocab::BlobStore;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn other_content_than_asked_for_is_refused() {
    let hub = MockServer::start().await;
    let digest = Digest::of_bytes(b"a harmless kit");
    let serve = |body: &str| {
        let get = Mock::given(method("GET")).and(path(format!("/v1/blobs/{digest}")));
        get.respond_with(ResponseTemplate::new(200).set_body_bytes(body))
    };
    let blobs = HttpBlobStore::new(Client::new(&hub.uri(), "token").unwrap());

    serve("a harmless kit").mount(&hub).await;
    assert_eq!(blobs.get(&digest).await.unwrap(), b"a harmless kit");
    assert!(blobs.contains(&digest).await.unwrap());

    hub.reset().await;
    serve("another kit").mount(&hub).await;
    let error = blobs.get(&digest).await.unwrap_err().to_string();
    assert!(!error.contains("another kit"), "{error}");
    assert!(blobs.contains(&digest).await.is_err());
}
