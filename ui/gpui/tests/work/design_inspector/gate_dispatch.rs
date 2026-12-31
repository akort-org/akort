//! Attach, approve, revise, waive and revoke against the shadow backend.

use akort_client::ScenarioInput;
use akort_client::shadow::atlas::{NODE_MAP_VIEW, PROJECT_ATLAS};
use akort_client::v1::design_artifact::Source;
use akort_gpui::v1::DesignGateState;
use akort_gpui::views::design_inspector::{
    trigger_approve, trigger_revise, trigger_revoke_waiver, trigger_waive,
};
use gpui::TestAppContext;

use super::bench::{Bench, Surface, first_design};

fn gate_state(bench: &mut Bench<'_>) -> Option<i32> {
    bench.session.read_with(bench.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        s.design_gate(NODE_MAP_VIEW).and_then(|gate| gate.state)
    })
}

fn until_gate(bench: &mut Bench<'_>, state: DesignGateState) {
    bench.until(&format!("the gate to be {state:?}"), |bench| {
        gate_state(bench) == Some(state as i32)
    });
}

fn receipts(bench: &Bench<'_>) -> usize {
    bench.store.snapshot().receipts.len()
}

/// The backend checks the digest, so this also proves that the viewer approves what it fetched.
fn attach(bench: &mut Bench<'_>) {
    let (path, digest) = ("web/map.akd", first_design().digest());
    bench.client.serve(&first_design());
    let seeds = [
        ScenarioInput::SetProjectRoot {
            project_id: PROJECT_ATLAS.to_owned(),
            root_path: "/repo".to_owned(),
        },
        ScenarioInput::SeedDesignFile {
            path: format!("/repo/{path}"),
            content_digest: digest.clone(),
            valid_json: true,
        },
    ];
    for seed in seeds {
        let injected = bench.rt.block_on(bench.controls.inject(seed));
        injected.expect("the backend is seeded");
    }
    bench.on_session(|s, cx| {
        s.attach_design_path(NODE_MAP_VIEW, path, &digest, cx);
    });
    until_gate(bench, DesignGateState::Pending);
    bench.session.read_with(bench.vcx, |s, _| {
        let gate = s.design_gate(NODE_MAP_VIEW).expect("gate cached");
        let artifact = gate.artifact.as_ref().expect("artifact metadata");
        assert_eq!(artifact.content_digest, digest);
        assert_eq!(artifact.source, Some(Source::Path(path.to_owned())));
    });
    bench.until_drawn();
}

#[gpui::test]
fn design_gate_approve_revise_waive_revoke_dispatch_against_shadow(cx: &mut TestAppContext) {
    let mut bench = Bench::start(cx, Surface::Inspector);
    attach(&mut bench);
    let step = bench.step_revision();

    // A waiver that does not exist cannot be revoked.
    let before = receipts(&bench);
    let refused =
        bench.on_session(|s, cx| trigger_revoke_waiver(s, NODE_MAP_VIEW, step, "why", cx));
    assert_eq!(refused, Err("design gate is not waived"));
    assert_eq!(receipts(&bench), before);

    let shown = bench.ui(|ui| ui.displayed.clone()).expect("on screen").key;
    let window = bench.window_id();
    bench.on_session(|s, cx| {
        assert_eq!(trigger_approve(s, &shown, window, cx), Ok(()));
        let second = trigger_approve(s, &shown, window, cx);
        assert_eq!(
            second,
            Err("Sending your approval"),
            "one decision at a time"
        );
    });
    assert_eq!(
        bench.status(),
        "Sending your approval",
        "nothing is approved before the backend answers"
    );
    until_gate(&mut bench, DesignGateState::Approved);
    bench.until("the approval to be answered", |bench| {
        bench.status() == "Design approved"
    });

    // Empty feedback is refused without a request.
    bench.click("design-revise");
    let before = receipts(&bench);
    let refused = bench.on_session(|s, cx| trigger_revise(s, "   ", cx));
    assert_eq!(refused, Err("revise feedback is required"));
    assert_eq!(receipts(&bench), before);
    let sent = bench.on_session(|s, cx| trigger_revise(s, "Tighten the card padding", cx));
    assert_eq!(sent, Ok(()));
    until_gate(&mut bench, DesignGateState::Revise);
    bench.until("the request to be answered", |bench| {
        bench.ui(|ui| ui.pending_decisions.is_empty())
    });

    // So is an empty reason.
    let before = receipts(&bench);
    let refused = bench.on_session(|s, cx| trigger_waive(s, NODE_MAP_VIEW, step, " ", cx));
    assert_eq!(refused, Err("waiver reason is required"));
    assert_eq!(receipts(&bench), before);
    let sent =
        bench.on_session(|s, cx| trigger_waive(s, NODE_MAP_VIEW, step, "Backend-only change", cx));
    assert_eq!(sent, Ok(()));
    until_gate(&mut bench, DesignGateState::Waived);
    bench.until("the waiver to be answered", |bench| {
        bench.ui(|ui| ui.pending_decisions.is_empty())
    });

    let sent = bench.on_session(|s, cx| {
        trigger_revoke_waiver(s, NODE_MAP_VIEW, step, "Waiver no longer applies", cx)
    });
    assert_eq!(sent, Ok(()));
    bench.until("the waiver to be revoked", |bench| {
        gate_state(bench).is_some_and(|state| state != DesignGateState::Waived as i32)
            && bench.ui(|ui| ui.pending_decisions.is_empty())
    });
    let again = bench
        .on_session(|s, cx| trigger_revoke_waiver(s, NODE_MAP_VIEW, step, "Already revoked", cx));
    assert_eq!(again, Err("design gate is not waived"));
    let unknown =
        bench.on_session(|s, cx| trigger_revoke_waiver(s, "node-without-gate", step, "why", cx));
    assert_eq!(unknown, Err("no design gate cached for node"));
}
