use akort_ui_kit::theme::AgentState;

use super::ThreadStatus;
use crate::v1;

fn status_of(counts: Option<v1::AgentCounts>) -> ThreadStatus {
    ThreadStatus::of(&v1::Mission {
        counts,
        ..Default::default()
    })
}

#[test]
fn waiting_root_counts_whole_tree_without_marking_busy() {
    let status = status_of(Some(v1::AgentCounts {
        waiting: 1,
        done: 12,
        ..Default::default()
    }));
    assert_eq!(status.agent_count(), 13);
    assert_eq!(status.state(), Some(AgentState::Waiting));
    assert!(!status.is_busy());
    assert_eq!(status.summary(None), "1 Waiting · 12 Done");
    assert_eq!(status.summary(Some("SSH")), "1 Waiting · 12 Done · SSH");

    let mixed = status_of(Some(v1::AgentCounts {
        waiting: 1,
        failed: 1,
        done: 10,
        stopped: 2,
        ..Default::default()
    }));
    assert_eq!(mixed.agent_count(), 14);
    assert_eq!(mixed.state(), Some(AgentState::Waiting));
    assert!(!mixed.is_busy());
    assert_eq!(
        mixed.summary(None),
        "1 Waiting · 1 Failed · 10 Done · 2 Stopped"
    );
}

#[test]
fn running_and_needs_you_priority_and_busy_survive_finished_children() {
    let running = status_of(Some(v1::AgentCounts {
        running: 2,
        waiting: 1,
        done: 9,
        failed: 1,
        ..Default::default()
    }));
    assert_eq!(running.agent_count(), 13);
    assert_eq!(running.state(), Some(AgentState::Running));
    assert!(running.is_busy());
    assert_eq!(
        running.summary(None),
        "2 Running · 1 Waiting · 1 Failed · 9 Done"
    );

    let needs_you = status_of(Some(v1::AgentCounts {
        running: 1,
        needs_you: 1,
        queued: 2,
        done: 5,
        ..Default::default()
    }));
    assert_eq!(needs_you.agent_count(), 9);
    assert_eq!(needs_you.state(), Some(AgentState::NeedsYou));
    assert!(needs_you.is_busy());
    assert_eq!(
        needs_you.summary(None),
        "1 Running · 1 Needs you · 2 Queued · 5 Done"
    );
}

#[test]
fn all_finished_counts_agents_while_staying_idle_and_not_busy() {
    let status = status_of(Some(v1::AgentCounts {
        done: 12,
        ..Default::default()
    }));
    assert_eq!(status.agent_count(), 12);
    assert_eq!(status.state(), None);
    assert!(!status.is_busy());
    assert_eq!(status.summary(None), "12 Done");
}

#[test]
fn single_waiting_queued_only_and_empty_counts() {
    let single = status_of(Some(v1::AgentCounts {
        waiting: 1,
        ..Default::default()
    }));
    assert_eq!(single.agent_count(), 1);
    assert_eq!(single.state(), Some(AgentState::Waiting));
    assert!(!single.is_busy());
    assert_eq!(single.summary(None), "1 Waiting");

    let queued = status_of(Some(v1::AgentCounts {
        queued: 3,
        ..Default::default()
    }));
    assert_eq!(queued.agent_count(), 3);
    assert_eq!(queued.state(), Some(AgentState::Queued));
    assert!(!queued.is_busy());
    assert_eq!(queued.summary(None), "3 Queued");

    let none = status_of(None);
    assert_eq!(none.agent_count(), 0);
    assert_eq!(none.state(), None);
    assert!(!none.is_busy());
    assert_eq!(none.summary(None), "Idle");

    let zeros = status_of(Some(v1::AgentCounts::default()));
    assert_eq!(zeros.agent_count(), 0);
    assert_eq!(zeros.state(), None);
    assert!(!zeros.is_busy());
    assert_eq!(zeros.summary(None), "Idle");
}
