//! Notes on the design: where they land, what the agent reads and how it reaches the agent.

use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, NODE_MAP_VIEW, THREAD_COORDINATOR, THREAD_MAP_VIEW,
};
use akort_client::{StoreSnapshot, v1};
use akort_gpui::views::design_inspector::PendingPin;
use akort_gpui::views::design_inspector::scene::{LayerKind, PageRect};
use akort_gpui::views::design_inspector::steer::{
    DesignPin, PinDispatchMode, dispatch_pin_steer, format_pin_steer_payload,
};
use gpui::TestAppContext;
use std::sync::Arc;

use super::bench::{Bench, PIN_INPUT, Surface, first_design};

fn place_note(bench: &mut Bench<'_>, at: [f32; 2]) -> PendingPin {
    let at = bench.on_home(at);
    bench.click_at(at);
    let pin = bench.ui(|ui| ui.pending_pin.clone());
    pin.expect("the note is placed")
}

fn assert_at(pin: &PendingPin, [x, y]: [f64; 2]) {
    let is_near = (pin.x - x).abs() < 0.5 && (pin.y - y).abs() < 0.5;
    assert!(is_near, "{pin:?} is not at {x}, {y}");
}

#[gpui::test]
fn a_note_lands_where_the_owner_clicked(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    bench.click("design-pin-mode");

    let pin = place_note(&mut bench, [140.0, 134.0]);
    assert_at(&pin, [140.0, 134.0]);
    assert_eq!(pin.artboard_id, "home");
    assert_eq!(pin.layer_id.as_deref(), Some("home/card/chip"));
    assert_eq!(pin.layer_kind, Some(LayerKind::Shape));
    let chip = PageRect {
        x: 128.0,
        y: 130.0,
        width: 40.0,
        height: 12.0,
    };
    assert_eq!(pin.layer_bounds, Some(chip));

    let pin = place_note(&mut bench, [450.0, 300.0]);
    assert_at(&pin, [450.0, 300.0]);
    assert_eq!((pin.layer_id, pin.layer_kind), (None, None));

    // Beside the artboard there is nothing to put a note on.
    let before = bench.ui(|ui| ui.pending_pin.clone());
    let beside = bench.on_home([90.0, 200.0]);
    bench.click_at(beside);
    assert_eq!(bench.ui(|ui| ui.pending_pin.clone()), before);

    bench.write(PIN_INPUT, "Make this larger");
    bench.click("design-pin-send");
    bench.until("the note to arrive", |bench| bench.sent_pins().len() == 1);
}

#[gpui::test]
fn a_click_in_the_layer_list_puts_the_note_in_the_middle_of_the_layer(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    bench.click("design-pin-mode");
    bench.click("design-layer-home/card/chip");
    let pin = bench.ui(|ui| ui.pending_pin.clone()).expect("a note");
    assert_eq!((pin.x, pin.y), (148.0, 136.0));
    assert_eq!(pin.layer_id.as_deref(), Some("home/card/chip"));

    bench.click("design-inspect-mode");
    assert_eq!(bench.ui(|ui| ui.pending_pin.clone()), None);
    bench.click("design-layer-home/card/title");
    assert_eq!(bench.ui(|ui| ui.pending_pin.clone()), None);
}

fn sample_pin() -> DesignPin {
    DesignPin {
        node_id: NODE_MAP_VIEW.to_owned(),
        artifact_id: "node-map-view@1".to_owned(),
        artifact_revision: 1,
        content_digest: "sha256:abc123".to_owned(),
        artboard_id: "home".to_owned(),
        layer_id: Some("title".to_owned()),
        layer_kind: Some(LayerKind::Text),
        x: 32.5,
        y: -0.0,
        layer_bounds: Some(PageRect {
            x: 30.0,
            y: 30.0,
            width: 120.0,
            height: 24.0,
        }),
        note: "  Fix the title weight  ".to_owned(),
    }
}

#[test]
fn pin_steer_payload_is_complete_and_deterministic() {
    let pin = sample_pin();
    let payload = format_pin_steer_payload(&pin);
    assert_eq!(
        payload,
        "[design-pin]\nnode=node-map-view\nartifact=node-map-view@1\nrev=1\ndigest=sha256:abc123\nartboard=home\nlayer=title (text)\npoint=(32.5, 0)\nbounds=(30, 30, 120, 24)\nFix the title weight"
    );
    assert_eq!(format_pin_steer_payload(&pin), payload);

    let minimal = DesignPin {
        layer_id: None,
        layer_kind: None,
        layer_bounds: None,
        note: "   ".to_owned(),
        ..pin
    };
    let minimal_payload = format_pin_steer_payload(&minimal);
    assert!(!minimal_payload.contains("layer="));
    assert!(!minimal_payload.contains("bounds="));
    assert!(minimal_payload.ends_with("\nInspect pinned area"));
}

fn has_steered_pin(snapshot: &StoreSnapshot) -> bool {
    let items = snapshot.thread_transcript(THREAD_COORDINATOR);
    items.iter().any(|item| match &item.body {
        Some(v1::transcript_item::Body::Text(text)) => {
            text.text.contains("[design-pin]") && text.text.contains("node=node-without-owner")
        }
        _ => false,
    })
}

#[gpui::test]
fn dispatch_pin_steer_steers_active_turn_and_queues_when_idle(cx: &mut TestAppContext) {
    let mut bench = Bench::start(cx, Surface::Nothing);
    let pin = sample_pin();

    // The owner's thread has no active turn, so the note is queued.
    let mode = bench.on_session(|s, cx| {
        s.selected_agent_id = None;
        s.snapshot = Arc::new(StoreSnapshot {
            transcript: Arc::new(Default::default()),
            ..(*s.snapshot).clone()
        });
        dispatch_pin_steer(s, &pin, cx, |_, _, _| {})
    });
    assert_eq!(mode, Ok(PinDispatchMode::QueueMessage));
    bench.until("the queued note", |bench| {
        let snapshot = bench.store.snapshot();
        snapshot.queue.values().any(|item| {
            item.thread_id == THREAD_MAP_VIEW && item.text_preview.contains("[design-pin]")
        })
    });
    bench.session.read_with(bench.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        assert_eq!(s.snapshot.queue_view(THREAD_MAP_VIEW).len(), 1);
    });

    // The coordinator has one, so the note steers it.
    let live = bench.store.snapshot();
    let coordinator_pin = DesignPin {
        node_id: "node-without-owner".to_owned(),
        ..pin
    };
    let mode = bench.on_session(|s, cx| {
        s.selected_agent_id = Some(AGENT_COORDINATOR.to_owned());
        s.snapshot = live;
        assert!(s.current_turn(THREAD_COORDINATOR).is_some());
        dispatch_pin_steer(s, &coordinator_pin, cx, |_, _, _| {})
    });
    assert_eq!(mode, Ok(PinDispatchMode::SteerActiveTurn));
    bench.until("the steered note", |bench| {
        has_steered_pin(&bench.store.snapshot())
    });
    bench
        .session
        .read_with(bench.vcx, |s, _| assert_eq!(s.last_error, None));
}
