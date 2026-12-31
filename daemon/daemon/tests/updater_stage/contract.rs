//! Every install replaces the app and the host together.

use std::sync::Arc;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::bound::update_status::dispatch_pending_activation;
use akort_daemon_updater::updater::control::{UpdaterRuntimeOverrides, install_runtime_overrides};
use akort_proto::v1;
use parking_lot::Mutex;

use super::support::*;

const VERSION: &str = "1.9.0";

#[tokio::test]
async fn an_apply_installs_the_full_bundle_and_refuses_the_desktop_alone() {
    let full_bundle = [None, Some(v1::UpdateApplyTarget::Daemon as i32)];
    for apply_target in full_bundle {
        let dir = TempDir::new("contract");
        let daemon = open_daemon(&dir);
        let owner = Actor::owner();
        let (signing_key, public_key) = test_keypair(41);
        let release = start_release(&signing_key, VERSION).await;
        let plans = Arc::new(Mutex::new(Vec::new()));
        let handed = plans.clone();
        let _overrides = install_runtime_overrides(
            daemon.state_dir(),
            UpdaterRuntimeOverrides {
                public_key_b64url: Some(public_key),
                current_version: Some("1.0.0".into()),
                allow_http_loopback: true,
                activation_hook: Some(Arc::new(move |plan| {
                    handed.lock().push(plan);
                    Ok(())
                })),
                ..Default::default()
            },
        );
        check_and_stage(&daemon, &owner, &release, VERSION).await;
        let apply = |apply_target| v1::ApplyUpdateRequest {
            meta: cmd_meta(&owner, daemon.environment_id()),
            version: VERSION.into(),
            apply_target,
            drain_mode: None,
            grace_secs: None,
        };
        let status = async || {
            daemon
                .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
                .await
                .expect("status")
        };

        let desktop_only = apply(Some(v1::UpdateApplyTarget::DesktopOnly as i32));
        let refused = daemon.submit(&owner, desktop_only).await.expect("receipt");
        assert_refused(
            refused,
            "Akort updates the app and the host together. Choose Update host.",
        );
        let untouched = status().await;
        assert_eq!(untouched.phase, Some(v1::UpdatePhase::Staged as i32));
        assert_eq!(untouched.active_update_id, None);
        let nothing = dispatch_pending_activation(&daemon).await;
        assert_eq!(nothing.expect("nothing to dispatch"), None);

        let accepted = daemon.submit(&owner, apply(apply_target)).await;
        let accepted = accepted.expect("receipt");
        assert_eq!(accepted.phase, Some(v1::ReceiptPhase::Accepted as i32));
        let update_id = accepted.result.expect("update ref").id;
        let draining = status().await;
        assert_eq!(draining.phase, Some(v1::UpdatePhase::Draining as i32));
        assert_eq!(
            draining.pending_target,
            Some(v1::UpdateApplyTarget::Daemon as i32)
        );
        let dispatched = dispatch_pending_activation(&daemon).await;
        assert_eq!(dispatched.expect("dispatched"), Some(update_id));
        let versions: Vec<_> = plans.lock().iter().map(|p| p.version.clone()).collect();
        assert_eq!(versions, [VERSION], "{apply_target:?}");
        daemon.shutdown();
    }
}
