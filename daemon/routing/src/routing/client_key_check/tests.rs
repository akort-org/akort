use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::*;

const KEY: &str = "client-secret";
const LIMIT: Duration = Duration::from_secs(5);

/// Answers one request with `answer`, or never when that is `None`, and returns the request's head.
async fn proxy(answer: Option<&'static str>) -> (String, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let served = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(socket.read_u8().await.expect("request"));
        }
        match answer {
            Some(answer) => socket.write_all(answer.as_bytes()).await.expect("answer"),
            None => std::future::pending().await,
        }
        String::from_utf8(head).expect("text")
    });
    (base, served)
}

#[tokio::test]
async fn only_200_accepts_and_only_401_and_403_refuse() {
    for (answer, expected) in [
        ("200 OK", Some(KeyAnswer::Accepted)),
        ("401 Unauthorized", Some(KeyAnswer::Refused)),
        ("403 Forbidden", Some(KeyAnswer::Refused)),
        ("204 No Content", None),
        ("404 Not Found", None),
        ("429 Too Many Requests", None),
        ("500 Internal Server Error", None),
    ] {
        let reply = format!("HTTP/1.1 {answer}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let (base, served) = proxy(Some(reply.leak())).await;
        let checked = check_client_key(&base, KEY, LIMIT).await;
        assert_eq!(checked.ok(), expected, "{answer}");
        let head = tokio::time::timeout(LIMIT, served).await;
        let head = head.expect("bounded").expect("served");
        assert!(head.starts_with("GET /v1/models HTTP/1.1\r\n"), "{head}");
        let bearer = format!("Bearer {KEY}");
        assert!(head.contains(&bearer), "{head}");
    }
}

#[tokio::test]
async fn a_redirect_is_not_followed_and_proves_nothing() {
    let elsewhere = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let target = elsewhere.local_addr().expect("address");
    let reply = format!(
        "HTTP/1.1 302 Found\r\nLocation: http://{target}/v1/models\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let (base, _served) = proxy(Some(reply.leak())).await;
    assert!(check_client_key(&base, KEY, LIMIT).await.is_err());
    let followed = tokio::time::timeout(Duration::from_millis(100), elsewhere.accept()).await;
    assert!(followed.is_err(), "the key went to another address");
}

#[tokio::test]
async fn a_silent_unreachable_or_unsafe_proxy_is_an_error_without_the_key() {
    let (base, served) = proxy(None).await;
    let silent = check_client_key(&base, KEY, Duration::from_millis(200)).await;
    served.abort();
    let closed = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let gone = format!("http://{}", closed.local_addr().expect("address"));
    drop(closed);
    let unreachable = check_client_key(&gone, KEY, LIMIT).await;
    let cleartext = check_client_key("http://proxy.example", KEY, LIMIT).await;
    for failed in [silent, unreachable, cleartext] {
        let reason = failed.expect_err("proves nothing");
        assert!(!reason.contains(KEY), "{reason}");
    }
}
