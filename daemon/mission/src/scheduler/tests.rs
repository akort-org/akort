use super::*;

#[test]
fn spawn_triggers_design_gate_covers_implement_and_ui_scoped_fanout() {
    let request = |action, owned: &[&str]| v1::SpawnRequest {
        action: Some(action as i32),
        owned_files: owned.iter().map(|p| (*p).to_owned()).collect(),
        ..Default::default()
    };
    assert!(spawn_triggers_design_gate(&request(
        v1::SpawnAction::Implement,
        &["src/lib.rs"]
    )));
    for path in ["src/App.tsx", "src/components/Button.rs", "ui/App.rs"] {
        assert!(
            spawn_triggers_design_gate(&request(v1::SpawnAction::Fanout, &[path])),
            "{path}"
        );
    }
    assert!(spawn_triggers_design_gate(&request(
        v1::SpawnAction::Fanout,
        &[]
    )));
    assert!(!spawn_triggers_design_gate(&request(
        v1::SpawnAction::Fanout,
        &["src/lib.rs", "crates/daemon/src/main.rs"]
    )));
    for action in [v1::SpawnAction::Research, v1::SpawnAction::RequestReview] {
        assert!(!spawn_triggers_design_gate(&request(
            action,
            &["src/App.tsx"]
        )));
    }
}

#[test]
fn stale_approvals_map_to_a_revision_conflict_in_scheduler_tests() {
    assert_eq!(
        crate::mcp::tools::spawn::governance_rejection(
            crate::routing::governance::GovernanceError::Stale
        )
        .code(),
        Some(IssueCode::RevisionConflict)
    );
}

#[test]
fn a_pending_route_command_without_a_device_is_refused() {
    let pending = |command_id: &str, actor: &str, device_id: &str| PendingRouteSwitch {
        route_bytes: Vec::new(),
        account_key: None,
        context_policy: 0,
        requested_generation: 1,
        command_id: command_id.to_owned(),
        actor: actor.to_owned(),
        device_id: device_id.to_owned(),
        target_bytes: Vec::new(),
    };
    let device =
        |command_id, actor, device_id| pending_route_device(&pending(command_id, actor, device_id));
    assert_eq!(
        device("command-1", "owner", "").unwrap_err().code(),
        Some(IssueCode::InvalidArgument)
    );
    assert_eq!(
        device("command-1", "owner", "device-1").unwrap().as_deref(),
        Some("device-1")
    );
    assert_eq!(device("", "", "").unwrap(), None);
}
