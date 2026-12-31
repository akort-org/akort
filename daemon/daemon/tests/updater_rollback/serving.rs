//! A real daemon that serves while an update fails to start.

use akort_daemon_runtime::server::{
    ACTOR_HEADER, CREDENTIAL_HEADER, DEVICE_HEADER, serve_with_shutdown,
};
use akort_rpc::v1::environment_service_client::EnvironmentServiceClient;

use super::rpc::ReleaseServer;
use super::*;

const BOUND: Duration = Duration::from_secs(10);

pub(super) struct Serving {
    pub(super) daemon: Arc<AkortDaemon>,
    sessions: Rows,
}

impl Serving {
    /// Opens a daemon over the fixture's state folder with live agent sessions and no update in progress.
    pub(super) fn open(fx: &Fixture) -> Self {
        shutdown(open_daemon(&fx.state_dir, None));
        seed_live_sessions(&fx.db());
        let daemon = open_daemon(&fx.state_dir, None);
        let sessions = session_rows(&fx.db());
        assert_eq!(sessions.len(), 4);
        Self { daemon, sessions }
    }

    /// Downloads the signed update and applies it; returns its id. Nothing dispatches it yet.
    pub(super) async fn apply(&self, server: &ReleaseServer) -> String {
        stage_signed_candidate(&self.daemon, server).await;
        let receipt = apply_daemon(&self.daemon).await;
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Accepted as i32));
        receipt.result.expect("update ref").id
    }

    /// The update never reached the running daemon: nothing drained, stopped or restarted, and guarded reads work.
    pub(super) async fn assert_undisturbed(&self, hooks: &LiveHooks) {
        assert_eq!(hooks.calls(), Vec::<String>::new());
        assert!(!self.daemon.is_draining_for_update());
        assert!(!is_activation_locked(self.daemon.state_dir()));
        self.daemon
            .list_environments(&Actor::owner(), v1::ListEnvironmentsRequest::default())
            .await
            .expect("the daemon still serves");
        assert_eq!(
            session_rows(&self.daemon.state_dir().join(DATABASE_FILE)),
            self.sessions,
            "no agent stopped"
        );
    }

    /// The update is durably `Failed` and its status gives `reason`.
    pub(super) async fn assert_failed(&self, reason: &str) {
        let status = self
            .daemon
            .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
            .await
            .expect("status");
        assert_eq!(
            status_of(&status),
            (Some(v1::UpdatePhase::Failed as i32), None, None)
        );
        let shown = status.last_error.expect("a reason");
        assert!(shown.contains(reason), "{shown}");
    }

    /// `CreatePairingOffer`, which an update refuses, over a real loopback connection.
    pub(super) async fn create_pairing_offer(&self) -> Result<(), tonic::Status> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve_with_shutdown(
            listener,
            self.daemon.clone(),
            async move {
                let _ = stopped.await;
            },
        ));
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
            .expect("endpoint")
            .connect()
            .await
            .expect("connect");
        let mut request = tonic::Request::new(v1::CreatePairingOfferRequest::default());
        let token = self.daemon.owner_session_token().to_string();
        for (header, value) in [
            (ACTOR_HEADER, "owner"),
            (DEVICE_HEADER, "desktop-local"),
            (CREDENTIAL_HEADER, token.as_str()),
        ] {
            request
                .metadata_mut()
                .insert(header, value.parse().expect("header"));
        }
        let mut client = EnvironmentServiceClient::new(channel);
        let answer = tokio::time::timeout(BOUND, client.create_pairing_offer(request))
            .await
            .expect("answered in time");
        drop(client);
        stop.send(()).expect("the server runs");
        tokio::time::timeout(BOUND, server)
            .await
            .expect("the server stops in time")
            .expect("join")
            .expect("served");
        answer.map(drop)
    }
}

fn session_rows(db: &Path) -> Rows {
    all_rows(
        &read_only(db),
        "SELECT * FROM session_handles ORDER BY agent_id",
    )
}
