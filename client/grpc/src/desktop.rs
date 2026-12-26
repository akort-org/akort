//! The desktop's presence stream; it is outside `AkortClient` because only local IPC serves it.

use std::path::Path;

use akort_proto::v1::desktop_service_client::DesktopServiceClient;

use crate::{BackendMode, ClientError, GrpcTransport, v1};

/// Attached until the returned stream is dropped; `IncompatibleProtocol` means an akortd too old to serve it.
pub async fn attach_desktop(
    mode: &BackendMode,
    token_file: Option<&Path>,
    actor: &str,
    device_id: &str,
    instance_id: &str,
) -> Result<tonic::Streaming<v1::DesktopEvent>, ClientError> {
    let endpoint = mode.local_ipc_endpoint()?.ok_or_else(|| {
        ClientError::InvalidArgument("a desktop attaches over local IPC only".into())
    })?;
    let auth = mode.load_auth(token_file, actor, device_id)?;
    let transport = GrpcTransport::connect_with_auth(&endpoint, auth).await?;
    let request = v1::AttachDesktopRequest {
        instance_id: instance_id.to_owned(),
    };
    transport
        .call(false, request, |channel, request| async move {
            DesktopServiceClient::new(channel)
                .attach_desktop(request)
                .await
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn attach(mode: &BackendMode) -> ClientError {
        attach_desktop(mode, None, "owner", "desktop-local", "ui-1")
            .await
            .expect_err("nothing serves this attach")
    }

    #[tokio::test]
    async fn only_local_ipc_backends_attach() {
        for flag in [
            "shadow",
            "grpc://127.0.0.1:1",
            "grpcs://127.0.0.1:1",
            "coord+wss://127.0.0.1:1/v1/tunnel",
        ] {
            let mode = BackendMode::parse(flag).expect(flag);
            assert!(
                matches!(attach(&mode).await, ClientError::InvalidArgument(m) if m.contains("local IPC")),
                "{flag}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_older_akortd_is_an_incompatible_protocol() {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let socket = std::env::temp_dir().join(format!("ak-att-{}.sock", &id[id.len() - 8..]));
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind uds");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            tonic::transport::Server::builder()
                .add_routes(tonic::service::Routes::default())
                .serve_with_incoming(tokio_stream::once(Ok::<_, std::io::Error>(stream)))
                .await
                .map_err(std::io::Error::other)
        });
        let mode = BackendMode::Unix {
            path: socket.clone(),
        };
        let error = tokio::time::timeout(std::time::Duration::from_secs(20), attach(&mode))
            .await
            .expect("answers in time");
        server.abort();
        let _ = std::fs::remove_file(&socket);
        assert!(
            matches!(error, ClientError::IncompatibleProtocol(_)),
            "{error:?}"
        );
    }
}
