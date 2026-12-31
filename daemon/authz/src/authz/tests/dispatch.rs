use akort_proto::v1;

use super::roles::{agent_command, spawn_tree};
use crate::authz::actions::CommandAction;
use crate::authz::command::MISROUTED;
use crate::authz::roles::CanonicalRole;

fn every_action() -> Vec<CommandAction> {
    let id = String::new;
    vec![
        CommandAction::StageBatch,
        CommandAction::SetPermissions,
        CommandAction::DeclareResource,
        CommandAction::UpdateScope {
            criteria: Vec::new(),
        },
        CommandAction::DocsWrite,
        CommandAction::UpsertScheduledTask {
            scheduled_task_id: None,
            project_id: None,
            bound_mission_id: None,
            clear_bound_mission: false,
        },
        CommandAction::DeleteScheduledTask {
            scheduled_task_id: id(),
        },
        CommandAction::RunScheduledTaskNow {
            scheduled_task_id: id(),
        },
        CommandAction::UpdateStage {
            check_id: id(),
            waive: false,
            evidence_ref: None,
        },
        CommandAction::UpdateTodo { todo_id: id() },
        CommandAction::AskParent { context_ref: None },
        CommandAction::Escalate,
        CommandAction::AnswerRequest { request_id: id() },
        CommandAction::Spawn {
            parent_id: id(),
            child_role_key: id(),
            wave_id: None,
            action: None,
            task_ref: None,
        },
        CommandAction::OpenWave { parent_id: id() },
        CommandAction::SealWave { wave_id: id() },
        CommandAction::AgentControl {
            queue_item_id: None,
            allow_thread_fallback: false,
        },
        CommandAction::StopSubtree { scope_ref: None },
        CommandAction::StopAll { scope_ref: None },
        CommandAction::RootTreeControl,
        CommandAction::SetWatcher {
            rule_ref: None,
            action: None,
        },
        CommandAction::NotifyWatcherParent { watcher_id: id() },
        CommandAction::PlanEdit { patch_ref: None },
        CommandAction::RunReady {
            selection_ref: None,
        },
        CommandAction::ReviewDelta,
        CommandAction::AttachDesign,
        CommandAction::PlanCompact {
            selection: Vec::new(),
            selection_ref: None,
        },
        CommandAction::GrantFiles,
        CommandAction::ReleaseFiles { grant_id: None },
        CommandAction::PublishContract {
            signature_ref: None,
        },
        CommandAction::LeaseAcquire { holder_id: id() },
        CommandAction::LeaseRelease { lease_id: id() },
        CommandAction::LeaseCancelWait { waiter_id: id() },
        CommandAction::PlanVerifyLane,
        CommandAction::ReviewSubmit {
            reviewed_sha: id(),
            review_slot_id: id(),
            review_round: 0,
            verdict: None,
        },
        CommandAction::TriageFinding {
            disposition: None,
            assignee: None,
            prerequisite: None,
        },
        CommandAction::UpdateFinding { evidence_ref: None },
        CommandAction::LaneComplete,
        CommandAction::RetryLanding {
            stage_receipt: None,
        },
        CommandAction::PrMutate {
            pr_id: None,
            thread_id: None,
        },
        CommandAction::OwnerOnly("Method"),
        CommandAction::OwnerOrDeviceOnly("Method"),
        CommandAction::BrowserBinding("Method"),
    ]
}

#[test]
fn every_action_reaches_an_arm_of_its_family() {
    let state = spawn_tree(&[]);
    let actions = every_action();
    let kinds: std::collections::HashSet<_> = actions.iter().map(std::mem::discriminant).collect();
    assert_eq!(kinds.len(), 43);
    for role in CanonicalRole::ALL {
        for action in &actions {
            let result =
                agent_command(&state, None, ("lead", role), action, &v1::Target::default());
            if let Err(status) = result {
                assert_ne!(status.message(), MISROUTED, "{role:?} {action:?}");
            }
        }
    }
}
