//! The order of the rules, and that each ask is decided by what holds at that moment.

use super::*;
use crate::permissions::rules::{READ_ONLY, TURN_OVER};

const MODES: [Option<RuntimeMode>; 3] = [
    None,
    Some(RuntimeMode::FullAccess),
    Some(RuntimeMode::ApprovalRequired),
];

#[tokio::test]
async fn a_mode_change_applies_to_the_next_ask() {
    let rig = Rig::new("permit-mode", "implementer", None).await;
    assert_eq!(rig.decided(bash("unset")).await, Verdict::Allow);
    rig.set_mode(Some(RuntimeMode::FullAccess)).await;
    assert_eq!(rig.decided(bash("full")).await, Verdict::Allow);
    assert!(rig.cards().is_empty(), "an allowed ask writes nothing");

    rig.set_mode(Some(RuntimeMode::ApprovalRequired)).await;
    let ticket = rig.waiting(bash("asked")).await;
    rig.decide(ApprovalDecision::Deny).await;
    assert!(matches!(verdict(ticket).await, Verdict::Deny { .. }));

    rig.set_mode(Some(RuntimeMode::FullAccess)).await;
    assert_eq!(rig.decided(bash("full-again")).await, Verdict::Allow);
    assert_eq!(rig.cards().len(), 1);
}

#[tokio::test]
async fn a_read_only_role_may_only_read_in_every_mode() {
    for mode in MODES {
        let rig = Rig::new("permit-read-only", "reviewer", mode).await;
        for effect in [ToolEffect::Write, ToolEffect::Execute, ToolEffect::Other] {
            let refused = rig.decided(ask("no", "Tool", effect)).await;
            assert_eq!(refused, rules::deny(READ_ONLY), "{mode:?} {effect:?}");
        }
        let own = ask("akort", "mcp__akort__todo_update", ToolEffect::AkortTool);
        assert_eq!(rig.decided(own).await, Verdict::Allow, "{mode:?}");
        assert!(rig.cards().is_empty());

        let read = ask("read", "Read", ToolEffect::Read);
        if mode == Some(RuntimeMode::ApprovalRequired) {
            drop(rig.waiting(read).await);
        } else {
            assert_eq!(rig.decided(read).await, Verdict::Allow, "{mode:?}");
        }
    }
}

#[tokio::test]
async fn a_remembered_approval_does_not_widen_a_read_only_role() {
    let rig = Rig::asking("permit-remembered").await;
    let ticket = rig.waiting(bash("first")).await;
    rig.decide(ApprovalDecision::AllowScope).await;
    assert_eq!(verdict(ticket).await, Verdict::Allow);
    assert_eq!(rig.decided(bash("second")).await, Verdict::Allow);

    rig.tx(|tx| {
        let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
        agent.role_key = "reviewer".into();
        crate::mission::bump(&mut agent.r#ref);
        tx.put(agent);
        Ok(())
    })
    .await;
    let refused = rig.decided(bash("third")).await;
    assert_eq!(refused, rules::deny(READ_ONLY));
}

#[tokio::test]
async fn an_approval_for_the_session_covers_only_its_tool_and_its_session() {
    let rig = Rig::asking("permit-scope").await;
    let ticket = rig.waiting(bash("first")).await;
    rig.decide(ApprovalDecision::AllowScope).await;
    assert_eq!(verdict(ticket).await, Verdict::Allow);
    assert_eq!(rig.decided(bash("same-tool")).await, Verdict::Allow);
    let hub = PermissionHub::new(rig.daemon.clone());
    assert!(
        matches!(
            hub.record(bash("after-restart")).await,
            Recorded::Decided(Verdict::Allow)
        ),
        "the memory is in the database, not in the hub"
    );
    drop(rig.waiting(ask("other", "Edit", ToolEffect::Write)).await);
    rig.decide(ApprovalDecision::Deny).await;

    let mut next = ts::handle(&session(), HandleState::Warm);
    next.session_gen = 2;
    ts::seed(&rig.daemon, next).await;
    rig.set_active(Some(active(1, 2))).await;
    let mut later = bash("next-session");
    later.key.session_gen = 2;
    drop(rig.waiting(later).await);
}

#[tokio::test]
async fn an_ask_from_an_old_attempt_or_session_is_denied() {
    // No mode set: every current ask would be allowed.
    let rig = Rig::new("permit-fence", "implementer", None).await;
    let over = rules::deny(TURN_OVER);
    let mut old_turn = bash("old-turn");
    old_turn.key.attempt = attempt(9);
    assert_eq!(rig.decided(old_turn).await, over);
    let mut old_session = bash("old-session");
    old_session.key.session_gen = 9;
    assert_eq!(rig.decided(old_session).await, over);

    for state in [
        HandleState::RecoveryHold,
        HandleState::Hibernated,
        HandleState::Closed,
    ] {
        ts::seed(&rig.daemon, ts::handle(&session(), state)).await;
        assert_eq!(rig.decided(bash("not-live")).await, over, "{state:?}");
    }
    ts::seed(&rig.daemon, ts::handle(&session(), HandleState::Warm)).await;
    assert_eq!(rig.decided(bash("live")).await, Verdict::Allow);
    rig.set_active(None).await;
    assert_eq!(rig.decided(bash("no-turn")).await, over);
}
