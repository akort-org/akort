//! TCP sockets without Nagle's algorithm, which holds small gRPC frames back for up to 40 ms.

use std::io;

use tokio::net::{TcpStream, ToSocketAddrs};

pub async fn connect(addr: impl ToSocketAddrs) -> io::Result<TcpStream> {
    let stream = TcpStream::connect(addr).await?;
    disable_nagle(&stream);
    Ok(stream)
}

/// A refusal only costs latency, so the connection is kept and the failure is logged.
pub fn disable_nagle(stream: &TcpStream) {
    if let Err(error) = stream.set_nodelay(true) {
        tracing::warn!(%error, peer = ?stream.peer_addr().ok(), "could not set TCP_NODELAY; small frames may be delayed");
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn dialed_and_accepted_sockets_have_nodelay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let dialed = connect(listener.local_addr().expect("addr"))
            .await
            .expect("connect");
        assert!(dialed.nodelay().expect("nodelay"));

        let (accepted, _) = listener.accept().await.expect("accept");
        assert!(!accepted.nodelay().expect("nodelay"), "off by default");
        disable_nagle(&accepted);
        assert!(accepted.nodelay().expect("nodelay"));
    }
}
