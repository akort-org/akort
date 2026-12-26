use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::provider_catalog::AccountModels;
use akort_daemon_kernel::state::{AccountEndpoint, SecretRef};
use akort_providers::probe::MAX_MODEL_KEY_BYTES;
use akort_providers::provider::{
    DiscoveryAccount, DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::LocalV1Config;
use crate::models::{LIST_MAX_BYTES, LocalV1Models, MAX_MODELS};

const BOUND: Duration = Duration::from_secs(10);

struct Server {
    url: String,
    requests: mpsc::UnboundedReceiver<String>,
}

/// Answers every request with `status` and `body`; `None` accepts and never answers.
async fn serve(answer: Option<(u16, String)>) -> Server {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let (seen, requests) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read_u8().await {
                    Ok(byte) => head.push(byte),
                    Err(_) => break,
                }
            }
            let _ = seen.send(String::from_utf8_lossy(&head).to_lowercase());
            let Some((status, body)) = &answer else {
                held.push(stream);
                continue;
            };
            let reply = format!(
                "HTTP/1.1 {status} X\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    Server { url, requests }
}

fn listing(ids: &[&str]) -> Option<(u16, String)> {
    let rows: Vec<_> = ids.iter().map(|id| json!({ "id": id })).collect();
    Some((200, json!({ "data": rows }).to_string()))
}

fn account(key: &str, url: &str) -> DiscoveryAccount {
    DiscoveryAccount {
        account_key: key.into(),
        endpoint: Some(AccountEndpoint {
            url: url.into(),
            secret: None,
        }),
        home: None,
    }
}

async fn discover(accounts: Vec<DiscoveryAccount>) -> Result<ModelListing, DiscoveryError> {
    let models =
        LocalV1Models::new(LocalV1Config::default()).with_timeout(Duration::from_millis(1500));
    let request = DiscoveryRequest {
        host: Arc::new(ProcfsHost),
        accounts,
    };
    tokio::time::timeout(BOUND, models.discover(&request))
        .await
        .expect("discovery is bounded")
}

fn exactly(keys: &[&str]) -> AccountModels {
    AccountModels::Exactly(keys.iter().map(|key| (*key).to_owned()).collect())
}

fn keys(listing: &ModelListing) -> Vec<&str> {
    let keys = listing.models.iter();
    keys.map(|model| model.model_key.as_str()).collect()
}

#[tokio::test]
async fn a_server_list_becomes_the_models() {
    let mut server = serve(listing(&["qwen3", "llama"])).await;
    let found = discover(vec![account("a", &format!("{}/v1", server.url))])
        .await
        .expect("listed");
    let table = ModelListing::from_table(&[("qwen3", "qwen3"), ("llama", "llama")]);
    let accounts = Some([("a".into(), exactly(&["llama", "qwen3"]))].into());
    assert_eq!(found, ModelListing { accounts, ..table });
    let asked = server.requests.recv().await.expect("one request");
    assert!(asked.starts_with("get /v1/models http/1.1"), "{asked}");
    assert!(!asked.contains("authorization"), "{asked}");
}

#[cfg(unix)]
#[tokio::test]
async fn the_accounts_own_key_is_sent_and_an_unreadable_one_is_not_named() {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let dir = std::env::temp_dir().join(format!("akort-lv1-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&dir).expect("dir");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("mode");
    let path = dir.join("key");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .expect("key file");
    std::io::Write::write_all(&mut file, b"sk-test").expect("key");
    let mut server = serve(listing(&["m"])).await;
    let mut keyed = account("a", &server.url);
    let secret = |path: &std::path::Path| Some(SecretRef::File(path.display().to_string()));
    keyed.endpoint.as_mut().expect("endpoint").secret = secret(&path);
    let found = discover(vec![keyed.clone()]).await;
    keyed.endpoint.as_mut().expect("endpoint").secret = secret(&dir.join("gone"));
    let unreadable = discover(vec![keyed]).await;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(keys(&found.expect("listed")), ["m"]);
    let asked = server.requests.recv().await.expect("one request");
    assert!(asked.contains("authorization: bearer sk-test"), "{asked}");
    let refused = DiscoveryError("account a: its API key could not be read".into());
    assert_eq!(unreadable, Err(refused));
    assert!(
        server.requests.try_recv().is_err(),
        "nothing went out keyless"
    );
}

#[tokio::test]
async fn every_failure_is_named_without_the_address() {
    let wide = json!({ "data": [{ "id": "m" }], "pad": "x".repeat(LIST_MAX_BYTES) });
    for (answer, problem) in [
        (
            Some((401, "sk-echo".into())),
            "its server refused the API key (HTTP 401)",
        ),
        (
            Some((500, "sk-echo".into())),
            "its server answered HTTP 500",
        ),
        (Some((302, String::new())), "its server answered HTTP 302"),
        (
            Some((200, "nope".into())),
            "its server did not answer with JSON",
        ),
        (
            Some((200, "{}".into())),
            "its server did not answer with a model list",
        ),
        (listing(&[]), "its server lists no models"),
        (
            listing(&["a\nb"]),
            "its server lists no model with a usable id",
        ),
        (Some((200, wide.to_string())), "its model list is too large"),
        (None, "its server did not answer within 1.5s"),
    ] {
        let server = serve(answer).await;
        let failed = discover(vec![account("a", &server.url)]).await;
        assert_eq!(failed, Err(DiscoveryError(format!("account a: {problem}"))));
    }
}

#[tokio::test]
async fn accounts_are_merged_and_a_broken_one_only_degrades() {
    let first = serve(listing(&["shared", "one"])).await;
    let second = serve(listing(&["two", "shared"])).await;
    let down = serve(Some((500, String::new()))).await;
    let mut bare = account("e", "");
    bare.endpoint = None;
    let found = discover(vec![
        account("a", &first.url),
        account("b", &down.url),
        account("c", &second.url),
        account("d", "http://not-loopback.test"),
        bare,
    ])
    .await
    .expect("two servers answer");
    assert_eq!(keys(&found), ["shared", "one", "two"]);
    assert_eq!(
        found.degraded,
        [
            "account b: its server answered HTTP 500",
            "account d: its endpoint cannot be used",
            "account e: it has no endpoint to ask"
        ]
    );
    let said = [
        ("a".into(), exactly(&["one", "shared"])),
        ("b".into(), AccountModels::Failed),
        ("c".into(), exactly(&["shared", "two"])),
        ("d".into(), AccountModels::Failed),
        ("e".into(), exactly(&[])),
    ];
    assert_eq!(found.accounts, Some(said.into()));
}

#[tokio::test]
async fn an_unreachable_server_fails_and_a_missing_endpoint_is_not_asked() {
    let closed = {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        format!("http://{}", listener.local_addr().expect("addr"))
    };
    let failed = discover(vec![account("a", &closed)]).await;
    let unreachable = "account a: its server could not be reached";
    assert_eq!(failed, Err(DiscoveryError(unreachable.into())));

    let mut bare = account("a", "");
    bare.endpoint = None;
    let none = DiscoveryError("no Local /v1 account has an endpoint to ask for its models".into());
    assert_eq!(discover(vec![bare]).await, Err(none.clone()));
    assert_eq!(discover(Vec::new()).await, Err(none));
}

#[tokio::test]
async fn unusable_and_excess_rows_degrade_the_list() {
    let long = "x".repeat(MAX_MODEL_KEY_BYTES + 1);
    let server = serve(listing(&["ok", " ", &long, "b\u{7}"])).await;
    let found = discover(vec![account("a", &server.url)])
        .await
        .expect("one");
    assert_eq!(keys(&found), ["ok"]);
    let some = AccountModels::AtLeast(["ok".to_owned()].into());
    assert_eq!(found.accounts, Some([("a".into(), some)].into()));
    assert_eq!(
        found.degraded,
        ["account a: 3 listed models have no usable id"]
    );

    let many: Vec<String> = (0..MAX_MODELS + 2).map(|n| format!("m{n}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let server = serve(listing(&many)).await;
    let found = discover(vec![account("a", &server.url)])
        .await
        .expect("many");
    assert_eq!(found.models.len(), MAX_MODELS);
    assert_eq!(
        found.degraded,
        ["account a: 2 models beyond 512 were left out"]
    );
}
