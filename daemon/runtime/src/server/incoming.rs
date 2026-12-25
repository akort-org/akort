//! Accepted plaintext TCP connections; tonic applies its own `tcp_nodelay` only to listeners it binds.

use std::io;

use akort_mesh::tcp::disable_nagle;
use tokio::net::{TcpListener, TcpStream};
use tokio_stream::wrappers::TcpListenerStream;
use tokio_stream::{Stream, StreamExt};

pub(super) fn nodelay(listener: TcpListener) -> impl Stream<Item = io::Result<TcpStream>> {
    TcpListenerStream::new(listener).map(|accepted| accepted.inspect(disable_nagle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn accepted_connections_have_nodelay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut incoming = std::pin::pin!(nodelay(listener));
        let _client = TcpStream::connect(addr).await.expect("connect");
        let accepted = incoming.next().await.expect("open").expect("accept");
        assert!(accepted.nodelay().expect("nodelay"));
    }
}
