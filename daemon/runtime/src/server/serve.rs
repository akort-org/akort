use std::sync::Arc;

use akort_daemon_authz::authz::{ActorKind, ReadScope};
#[cfg(unix)]
use akort_daemon_kernel::ipc::bind_uds;
use akort_proto::v1;
use tonic::Status;

use super::incoming;
use crate::daemon::{Actor, AkortDaemon};
use crate::{paging, scheduler};

impl AkortDaemon {
    pub async fn resume_all(
        &self,
        actor: &Actor,
        request: v1::ResumeAllRequest,
    ) -> Result<v1::ResumeAllResponse, Status> {
        if matches!(
            actor.kind,
            ActorKind::Agent { .. } | ActorKind::Bridge { .. }
        ) {
            return Err(Status::permission_denied(
                "agent actors may not invoke ResumeAll",
            ));
        }
        if self.is_device_revoked(&actor.device) {
            return Err(Status::permission_denied("device revoked"));
        }
        self.refuse_while_updating()?;
        let principal = actor.principal.clone();
        let req = request.clone();
        let outcomes = self
            .host(move |tx| scheduler::resume_all(tx, &principal, &req))
            .await?
            .map_err(|rejection| {
                let code = rejection.code().unwrap_or(v1::IssueCode::InvalidArgument);
                match code {
                    v1::IssueCode::NotFound => Status::not_found("recovery batch"),
                    v1::IssueCode::IdempotencyConflict => {
                        Status::already_exists("idempotency_key was used for a different selection")
                    }
                    _ => Status::invalid_argument(code.as_str_name()),
                }
            })?;
        drop(outcomes);
        self.list_recovery_outcomes(
            actor,
            v1::ListRecoveryOutcomesRequest {
                recovery_id: request.recovery_id,
                idempotency_key: request.idempotency_key,
                page: None,
            },
        )
        .await
    }

    pub async fn list_recovery_outcomes(
        &self,
        actor: &Actor,
        request: v1::ListRecoveryOutcomesRequest,
    ) -> Result<v1::ResumeAllResponse, Status> {
        let recovery_id = request.recovery_id.clone();
        let key = request.idempotency_key.clone();
        let (outcomes, remaining) = self
            .read_sql_authorized(actor, ReadScope::HostAdmin, move |conn| {
                let remaining = scheduler::load_attempt_remaining(conn, &recovery_id, &key)?;
                let outcomes = scheduler::load_outcomes(conn, &recovery_id, &key)?;
                Ok((outcomes, remaining))
            })
            .await?;
        let remaining = remaining.ok_or_else(|| Status::not_found("recovery attempt"))?;
        let cut = self.cut();
        let rows: Vec<(String, &v1::RecoveryLeadOutcome)> = outcomes
            .iter()
            .enumerate()
            .map(|(ordinal, outcome)| (format!("{ordinal:012}"), outcome))
            .collect();
        let scope = format!(
            "recovery_outcomes:{}:{}",
            request.recovery_id, request.idempotency_key
        );
        let (outcomes, page_info) = paging::page_plain(&cut, request.page.as_ref(), &scope, rows)?;
        Ok(v1::ResumeAllResponse {
            recovery_id: request.recovery_id,
            outcomes,
            page_info: Some(page_info),
            remaining_unresolved: remaining,
        })
    }
}

pub async fn serve(
    listener: tokio::net::TcpListener,
    daemon: Arc<AkortDaemon>,
) -> Result<(), crate::DaemonError> {
    serve_with_shutdown(listener, daemon, std::future::pending()).await
}

pub async fn serve_with_shutdown(
    listener: tokio::net::TcpListener,
    daemon: Arc<AkortDaemon>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), crate::DaemonError> {
    daemon.check_plaintext_listener(listener.local_addr()?)?;
    let scoped_worker = daemon.try_spawn_configured_outbox_worker();
    let incoming = incoming::nodelay(listener);
    let served = crate::router(daemon)
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await;
    if let Some((stop_tx, handle)) = scoped_worker {
        stop_tx.send_replace(true);
        let _ = handle.await;
    }
    served?;
    Ok(())
}

#[cfg(unix)]
pub async fn serve_unix_listener_with_shutdown(
    listener: tokio::net::UnixListener,
    daemon: Arc<AkortDaemon>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), crate::DaemonError> {
    let scoped_worker = daemon.try_spawn_configured_outbox_worker();
    let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
    let served = crate::router(daemon)
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await;
    if let Some((stop_tx, handle)) = scoped_worker {
        stop_tx.send_replace(true);
        let _ = handle.await;
    }
    served?;
    Ok(())
}

#[cfg(windows)]
pub async fn serve_named_pipe_with_shutdown(
    listener: akort_daemon_kernel::ipc::NamedPipeListener,
    daemon: Arc<AkortDaemon>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), crate::DaemonError> {
    let scoped_worker = daemon.try_spawn_configured_outbox_worker();
    let (incoming, fatal_rx) = listener.into_incoming_with_errors();
    let served = serve_until_fatal(
        crate::router(daemon).serve_with_incoming_shutdown(incoming, shutdown),
        fatal_rx,
    )
    .await;
    if let Some((stop_tx, handle)) = scoped_worker {
        stop_tx.send_replace(true);
        let _ = handle.await;
    }
    served
}

/// Resolves on a fatal accept error without waiting for graceful drain, which an open stream can hold forever.
#[cfg(any(windows, test))]
async fn serve_until_fatal<S>(
    serve: S,
    fatal_rx: tokio::sync::oneshot::Receiver<std::io::Error>,
) -> Result<(), crate::DaemonError>
where
    S: std::future::Future<Output = Result<(), tonic::transport::Error>>,
{
    tokio::select! {
        biased;
        Ok(fatal) = fatal_rx => Err(crate::DaemonError::Io(fatal)),
        served = serve => served.map_err(crate::DaemonError::from),
    }
}

#[cfg(unix)]
pub async fn serve_uds_with_shutdown(
    socket_path: impl AsRef<std::path::Path>,
    daemon: Arc<AkortDaemon>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), crate::DaemonError> {
    let socket_path = socket_path.as_ref().to_path_buf();
    let listener = bind_uds(&socket_path).await?;
    let served = serve_unix_listener_with_shutdown(listener, daemon, shutdown).await;
    let _ = std::fs::remove_file(&socket_path);
    served
}

#[cfg(test)]
mod fatal_tests {
    #[tokio::test]
    async fn a_fatal_accept_error_ends_serving_while_a_stream_holds_drain_open() {
        let (fatal_tx, fatal_rx) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(super::serve_until_fatal(std::future::pending(), fatal_rx));
        fatal_tx
            .send(std::io::Error::other("pipe rollover failed"))
            .expect("fatal sent");
        match serving.await.expect("serve task") {
            Err(crate::DaemonError::Io(error)) => {
                assert_eq!(error.to_string(), "pipe rollover failed");
            }
            other => panic!("expected the fatal io error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_dropped_fatal_sender_leaves_serving_to_the_server() {
        let (fatal_tx, fatal_rx) = tokio::sync::oneshot::channel::<std::io::Error>();
        drop(fatal_tx);
        super::serve_until_fatal(std::future::ready(Ok(())), fatal_rx)
            .await
            .expect("clean serve result");
    }
}
