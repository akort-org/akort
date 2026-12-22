//! Decisions, notes and feedback stay bound to the revision the owner has on screen.

use akort_gpui::text_input::{TextInputConfig, input_for};
use akort_gpui::views::design_inspector::{confirm_feedback, pin_block};
use gpui::{Modifiers, Pixels, Point, point, px};

use super::*;

const PIN_INPUT: &str = "design-inspector-pin-note";
const FEEDBACK_INPUT: &str = "design-inspector-gate-reason";

fn version(revision: u64, digest_byte: char) -> v1::DesignArtifact {
    let mut artifact = design_artifact(
        NODE_MAP_VIEW,
        v1::design_artifact::Source::Path("ui/map.akort.design.json".to_owned()),
        digest(digest_byte),
    );
    let id = format!("{NODE_MAP_VIEW}@{revision}");
    let row = artifact.r#ref.as_mut().expect("ref");
    (row.id, row.revision, artifact.revision) = (id, revision, revision);
    artifact
}

struct Bench<'a> {
    rt: Arc<tokio::runtime::Runtime>,
    session: Entity<DesktopSession>,
    store: AkortStore,
    client: Arc<InterceptClient>,
    host: Entity<InspectorHost>,
    vcx: &'a mut VisualTestContext,
}

impl<'a> Bench<'a> {
    /// `design` is what the backend serves for `first`; `None` makes the fetch fail.
    fn open(
        cx: &'a mut TestAppContext,
        first: v1::DesignArtifact,
        design: Option<Vec<u8>>,
    ) -> Self {
        let (rt, session, store, client, _) = fetch_session(cx);
        if let Some(bytes) = design {
            serve(&client, &bytes);
        }
        session.update(cx, |_, cx| reset_ui_state(cx));
        attach(&session, cx, first);
        let (host, vcx) = cx.add_window_view(|_, _| InspectorHost {
            session: session.clone(),
            standalone: true,
        });
        let mut bench = Self {
            rt,
            session,
            store,
            client,
            host,
            vcx,
        };
        bench.draw();
        bench
    }

    fn draw(&mut self) {
        self.host.update(self.vcx, |_, cx| cx.notify());
        draw_host(&self.host, self.vcx);
    }

    fn settle(&mut self) {
        for _ in 0..50 {
            self.rt.block_on(async { tokio::task::yield_now().await });
            self.vcx.run_until_parked();
        }
        self.draw();
    }

    fn settle_loaded(&mut self) {
        self.settle();
        assert!(self.has("design-inspector-canvas"));
    }

    fn open_loaded(cx: &'a mut TestAppContext) -> Self {
        let mut bench = Self::open(cx, version(1, 'a'), Some(sample_design_json(false)));
        bench.settle_loaded();
        bench
    }

    /// Clicks through to the newer version; its preview is still loading afterwards.
    fn review_newer(&mut self) {
        serve(&self.client, &sample_design_json(false));
        self.click("design-review-newer");
    }

    fn arrive(&mut self, artifact: v1::DesignArtifact) {
        attach(&self.session, self.vcx, artifact);
        self.draw();
    }

    fn click(&mut self, selector: &'static str) {
        let bounds = self
            .vcx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is on screen"));
        self.click_at(bounds.center());
    }

    fn click_at(&mut self, at: Point<Pixels>) {
        self.vcx.simulate_click(at, Modifiers::default());
        self.draw();
    }

    fn has(&mut self, selector: &'static str) -> bool {
        self.vcx.debug_bounds(selector).is_some()
    }

    fn ui<T>(&mut self, read: impl FnOnce(&mut DesignInspectorUiState) -> T) -> T {
        self.vcx
            .update(|_, cx| read(cx.default_global::<DesignInspectorUiState>()))
    }

    fn text(&mut self, key: &str) -> String {
        self.vcx.update(|_, cx| {
            input_for(key, TextInputConfig::single_line(""), cx)
                .read(cx)
                .text()
                .to_owned()
        })
    }

    fn write(&mut self, key: &str, text: &str) {
        self.vcx.update(|_, cx| {
            input_for(key, TextInputConfig::single_line(""), cx)
                .update(cx, |input, cx| input.set_text(text, cx));
        });
        self.draw();
    }

    fn approvals(&self) -> Vec<(u64, String)> {
        let approvals = self.client.state.approvals.lock();
        approvals
            .iter()
            .map(|a| (a.artifact_revision, a.content_digest.clone()))
            .collect()
    }

    fn revisions(&self) -> Vec<(u64, String)> {
        let revisions = self.client.state.revisions.lock();
        revisions
            .iter()
            .map(|r| (r.artifact_revision, r.feedback.clone()))
            .collect()
    }

    fn sent_pins(&self) -> Vec<String> {
        let snapshot = self.store.snapshot();
        let queued = snapshot
            .queue
            .values()
            .map(|item| item.text_preview.clone());
        let steered = snapshot
            .transcript
            .values()
            .filter_map(|item| match &item.body {
                Some(v1::transcript_item::Body::Text(text)) => Some(text.text.clone()),
                _ => None,
            });
        queued
            .chain(steered)
            .filter(|text| text.contains("[design-pin]"))
            .collect()
    }
}

fn serve(client: &InterceptClient, bytes: &[u8]) {
    let total = bytes.len() as u64;
    client.respond(ArtifactReply::Chunks(vec![chunk(0, bytes, total, true)]));
}

fn attach(
    session: &Entity<DesktopSession>,
    cx: &mut impl gpui::AppContext,
    artifact: v1::DesignArtifact,
) {
    session.update(cx, |s, cx| {
        s.snapshot = Arc::new(snapshot_with_gate(
            &s.snapshot,
            NODE_MAP_VIEW,
            gate_with(NODE_MAP_VIEW, Some(artifact), DesignGateState::Pending),
        ));
        cx.notify();
    });
}

#[gpui::test]
fn approve_needs_the_loaded_preview_and_waits_for_the_backend(cx: &mut TestAppContext) {
    let mut bench = Bench::open(cx, version(1, 'a'), None);
    bench.click("design-approve");
    bench.click("design-revise");
    assert_eq!(bench.approvals(), [], "the preview is still loading");
    assert_eq!(bench.ui(|ui| ui.feedback_mode), None);

    bench.settle();
    assert!(!bench.has("design-inspector-canvas"), "the fetch failed");
    bench.click("design-approve");
    bench.click("design-revise");
    assert_eq!(bench.approvals(), [], "the preview failed");
    assert_eq!(bench.ui(|ui| ui.feedback_mode), None);
    let key = ArtifactCacheKey::new(NODE_MAP_VIEW, &version(1, 'a'));
    let direct = bench
        .session
        .update(bench.vcx, |s, cx| trigger_approve(s, &key, cx));
    assert_eq!(
        direct,
        Err("The preview did not open. Refresh to try again")
    );

    serve(&bench.client, &sample_design_json(false));
    bench.session.update(bench.vcx, |s, cx| {
        retry_artifact_fetch(s, NODE_MAP_VIEW, cx)
    });
    bench.settle_loaded();
    bench.click("design-approve");
    assert_eq!(
        bench.ui(|ui| ui.last_status.clone()).as_deref(),
        Some("Sending your approval")
    );
    bench.click("design-approve");
    bench.settle();
    assert_eq!(bench.approvals(), [(1, digest('a'))], "sent once");
    // The shadow backend holds no such design, so it refuses the decision.
    let status = bench.ui(|ui| ui.last_status.clone()).unwrap_or_default();
    assert!(
        !status.is_empty() && !status.contains("approved"),
        "{status}"
    );
    assert!(bench.ui(|ui| ui.pending_decisions.is_empty()));
    bench.store.close();
}

#[gpui::test]
fn a_newer_revision_is_offered_and_must_be_reviewed_before_approval(cx: &mut TestAppContext) {
    let mut bench = Bench::open_loaded(cx);
    assert!(!bench.has("design-review-newer"));

    bench.arrive(version(2, 'b'));
    assert!(bench.has("design-review-newer"));
    let shown = bench.ui(|ui| ui.displayed.clone()).expect("design shown");
    assert_eq!(shown.key.revision, 1, "the inspected version stays put");
    bench.click("design-approve");
    bench.click("design-revise");
    assert_eq!(bench.approvals(), []);
    assert_eq!(bench.ui(|ui| ui.feedback_mode), None);
    let unseen = ArtifactCacheKey::new(NODE_MAP_VIEW, &version(2, 'b'));
    let direct = bench
        .session
        .update(bench.vcx, |s, cx| trigger_approve(s, &unseen, cx));
    assert_eq!(direct, Err("Open this version first"));

    bench.review_newer();
    bench.click("design-approve");
    assert_eq!(bench.approvals(), [], "version 2 is still loading");
    bench.settle_loaded();
    assert!(!bench.has("design-review-newer"));
    bench.click("design-approve");
    bench.settle();
    assert_eq!(bench.approvals(), [(2, digest('b'))]);
    bench.store.close();
}

#[gpui::test]
fn a_note_placed_on_an_older_revision_is_kept_but_not_sent(cx: &mut TestAppContext) {
    let mut bench = Bench::open_loaded(cx);
    bench.click("design-pin-mode");
    let canvas = bench
        .vcx
        .debug_bounds("design-inspector-canvas")
        .expect("canvas");
    bench.click_at(canvas.center());
    bench.write(PIN_INPUT, "Make this larger");
    assert_eq!(
        bench.ui(|ui| ui.pending_pin.as_ref().map(|pin| pin.artifact.revision)),
        Some(1)
    );

    bench.arrive(version(2, 'b'));
    bench.click("design-pin-send");
    bench.review_newer();
    bench.settle_loaded();
    bench.click("design-pin-send");
    bench.settle();
    assert_eq!(bench.sent_pins(), Vec::<String>::new());
    assert_eq!(bench.text(PIN_INPUT), "Make this larger");
    let blocked = bench.session.read_with(bench.vcx, pin_block);
    assert_eq!(
        blocked,
        Some("This note belongs to an older version. Place it again on the latest one")
    );

    let canvas = bench
        .vcx
        .debug_bounds("design-inspector-canvas")
        .expect("canvas");
    bench.click_at(point(canvas.center().x, canvas.center().y + px(4.0)));
    bench.click("design-pin-send");
    bench.settle();
    let sent = bench.sent_pins();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("rev=2"), "{sent:?}");
    assert!(!sent[0].contains(&digest('a')), "{sent:?}");
    assert_eq!(bench.text(PIN_INPUT), "");
    bench.store.close();
}

#[gpui::test]
fn a_refused_note_stays_placed_and_written_and_is_sent_once(cx: &mut TestAppContext) {
    let mut bench = Bench::open_loaded(cx);
    bench.click("design-pin-mode");
    let canvas = bench
        .vcx
        .debug_bounds("design-inspector-canvas")
        .expect("canvas");
    bench.click_at(canvas.center());
    bench.write(PIN_INPUT, "Make this larger");
    let placed = bench.ui(|ui| ui.pending_pin.clone());
    assert!(placed.is_some());

    let state = Arc::clone(&bench.client.state);
    state.refuse_messages.store(true, Ordering::SeqCst);
    bench.click("design-pin-send");
    bench.click("design-pin-send");
    assert_eq!(bench.ui(|ui| ui.pending_pin.clone()), placed);
    assert_eq!(bench.text(PIN_INPUT), "Make this larger");
    bench.click("design-inspect-mode");
    bench.settle();
    assert_eq!(state.messages.load(Ordering::SeqCst), 1, "sent once");
    assert_eq!(
        bench.ui(|ui| (ui.pin_mode, ui.pending_pin.clone())),
        (true, placed)
    );
    assert_eq!(bench.text(PIN_INPUT), "Make this larger");
    let status = bench.ui(|ui| ui.last_status.clone()).unwrap_or_default();
    assert!(
        status.contains("not sent") && status.contains("already ended"),
        "{status}"
    );

    // The send published the backend's snapshot, which has no design; put it back.
    bench.arrive(version(1, 'a'));
    state.refuse_messages.store(false, Ordering::SeqCst);
    bench.click("design-pin-send");
    bench.settle();
    assert_eq!(state.messages.load(Ordering::SeqCst), 2);
    assert_eq!(bench.sent_pins().len(), 1);
    assert_eq!(bench.ui(|ui| ui.pending_pin.clone()), None);
    assert_eq!(bench.text(PIN_INPUT), "");
    bench.store.close();
}

#[gpui::test]
fn a_change_request_must_be_confirmed_for_a_newer_revision(cx: &mut TestAppContext) {
    let mut bench = Bench::open_loaded(cx);
    bench.click("design-revise");
    bench.write(FEEDBACK_INPUT, "Tighten the padding");

    bench.arrive(version(2, 'b'));
    bench.click("design-gate-submit");
    bench.review_newer();
    bench.settle_loaded();
    bench.click("design-gate-submit");
    bench.click("design-gate-cancel");
    bench.click("design-revise");
    bench.click("design-gate-submit");
    bench.settle();
    assert_eq!(bench.revisions(), [], "written for version 1");
    assert_eq!(bench.text(FEEDBACK_INPUT), "Tighten the padding");

    bench.click("design-confirm-feedback");
    assert!(!bench.has("design-confirm-feedback"));
    bench.click("design-gate-submit");
    bench.settle();
    assert_eq!(bench.revisions(), [(2, "Tighten the padding".to_owned())]);
    assert_eq!(
        bench.text(FEEDBACK_INPUT),
        "Tighten the padding",
        "a refused request keeps its text"
    );
    bench.store.close();
}

#[gpui::test]
fn renumbering_the_same_design_keeps_the_review_going(cx: &mut TestAppContext) {
    let mut bench = Bench::open_loaded(cx);
    bench.click("design-revise");
    let fetched = bench.client.requests().len();
    bench.arrive(version(2, 'a'));
    assert!(!bench.has("design-review-newer"));
    assert!(bench.has("design-inspector-canvas"));
    assert_eq!(bench.client.requests().len(), fetched, "same bytes");
    assert_eq!(
        bench.ui(|ui| ui.feedback_artifact.as_ref().map(|key| key.revision)),
        Some(2)
    );
    let confirmed = bench
        .session
        .update(bench.vcx, |s, cx| confirm_feedback(s, cx));
    assert_eq!(confirmed, Ok(()));
    bench.click("design-gate-cancel");
    bench.click("design-approve");
    bench.settle();
    assert_eq!(bench.approvals(), [(2, digest('a'))]);
    bench.store.close();
}

#[gpui::test]
fn zoom_out_shrinks_a_design_fitted_below_the_usual_minimum(cx: &mut TestAppContext) {
    let huge = serde_json::json!({
        "schema_version": 1,
        "artboards": [{"id": "wall", "width": 20_000, "height": 20_000}]
    });
    let bytes = serde_json::to_vec(&huge).expect("json");
    let mut bench = Bench::open(cx, version(1, 'a'), Some(bytes));
    bench.settle_loaded();
    assert_eq!(bench.ui(|ui| ui.canvas_zoom), None);
    bench.click("design-zoom-out");
    let first = bench.ui(|ui| ui.canvas_zoom).expect("zoomed out");
    assert!(first < 0.05, "zoom out enlarged the design to {first}");
    bench.click("design-zoom-out");
    let second = bench.ui(|ui| ui.canvas_zoom).expect("zoomed out");
    assert!(second < first);
    bench.store.close();
}

impl Bench<'_> {
    fn place(&mut self, at: impl FnOnce(gpui::Bounds<Pixels>) -> Point<Pixels>) {
        let canvas = self
            .vcx
            .debug_bounds("design-inspector-canvas")
            .expect("canvas");
        self.click_at(at(canvas));
    }

    /// Places the note on another layer than the one it is on.
    fn move_note(&mut self) {
        let before = self.ui(|ui| ui.pending_pin.clone());
        for step in 1..40 {
            self.place(|canvas| {
                let part = step as f32 / 40.0;
                point(
                    canvas.origin.x + canvas.size.width * part,
                    canvas.origin.y + canvas.size.height * part,
                )
            });
            let now = self.ui(|ui| ui.pending_pin.clone());
            if now.is_some() && now != before {
                return;
            }
        }
        panic!("no other layer on the canvas");
    }

    fn write_note(&mut self) {
        self.click("design-pin-mode");
        self.place(|canvas| canvas.center());
        self.write(PIN_INPUT, "Make this larger");
    }

    fn hold_next(&mut self) -> tokio::sync::oneshot::Sender<()> {
        let (release, held) = tokio::sync::oneshot::channel();
        *self.client.state.hold_next.lock() = Some(held);
        release
    }

    fn sent_ids(&self) -> Vec<String> {
        self.client.state.sent.lock().clone()
    }

    fn pass_a_minute(&mut self) {
        self.vcx
            .executor()
            .advance_clock(std::time::Duration::from_secs(61));
        self.vcx.run_until_parked();
        // Publishing the send replaced the test's design with the backend's; put it back.
        self.arrive(version(1, 'a'));
    }

    fn status(&mut self) -> String {
        self.ui(|ui| ui.last_status.clone()).unwrap_or_default()
    }
}

#[gpui::test]
fn a_late_note_and_its_retry_are_one_note(cx: &mut TestAppContext) {
    let mut bench = Bench::open_loaded(cx);
    bench.write_note();
    let release = bench.hold_next();
    bench.click("design-pin-send");
    bench.settle();
    assert_eq!(bench.sent_ids().len(), 1);

    bench.pass_a_minute();
    assert_eq!(bench.status(), "Still waiting for a reply…");
    let blocked = bench.session.read_with(bench.vcx, pin_block);
    assert_eq!(blocked, Some("Sending your note"), "never released");
    assert_eq!(bench.text(PIN_INPUT), "Make this larger");
    bench.click("design-pin-send");
    bench.settle();
    release.send(()).expect("the first try still waits");
    bench.settle();
    let ids = bench.sent_ids();
    assert!(ids.len() == 2 && ids[0] == ids[1], "{ids:?}");
    assert_eq!(bench.sent_pins().len(), 1);
    assert_eq!(bench.text(PIN_INPUT), "");
    assert_eq!(bench.ui(|ui| ui.pending_pin.clone()), None);
    bench.store.close();
}

#[gpui::test]
fn an_accepted_note_leaves_only_if_nothing_changed(cx: &mut TestAppContext) {
    for moved in [true, false] {
        let mut bench = Bench::open_loaded(cx);
        bench.write_note();
        let release = bench.hold_next();
        bench.click("design-pin-send");
        bench.settle();
        bench.arrive(version(1, 'a'));
        if moved {
            bench.move_note();
        } else {
            bench.write(PIN_INPUT, "Make this much larger");
        }
        let changed = (bench.ui(|ui| ui.pending_pin.clone()), bench.text(PIN_INPUT));
        assert!(changed.0.is_some());
        release.send(()).expect("the note still waits");
        bench.settle();
        assert_eq!(bench.sent_pins().len(), 1);
        let kept = (bench.ui(|ui| ui.pending_pin.clone()), bench.text(PIN_INPUT));
        assert_eq!(kept, changed, "moved: {moved}");
        bench.store.close();
    }
}

#[gpui::test]
fn an_unanswered_review_is_retried_never_repeated(cx: &mut TestAppContext) {
    for approve in [true, false] {
        let mut bench = Bench::open_loaded(cx);
        let release = bench.hold_next();
        if approve {
            bench.click("design-approve");
        } else {
            bench.click("design-revise");
            bench.write(FEEDBACK_INPUT, "Tighten the padding");
            bench.click("design-gate-submit");
        }
        bench.settle();
        bench.pass_a_minute();
        assert_eq!(bench.status(), "Still waiting for a reply…");
        let key = ArtifactCacheKey::new(NODE_MAP_VIEW, &version(1, 'a'));
        let second = bench
            .session
            .update(bench.vcx, |s, cx| trigger_approve(s, &key, cx));
        assert_eq!(second, Err("Still waiting for a reply…"));

        bench.session.update(bench.vcx, |_, cx| {
            akort_gpui::views::design_inspector::select_node(None, cx);
            akort_gpui::views::design_inspector::select_node(Some(NODE_MAP_VIEW.into()), cx);
        });
        serve(&bench.client, &sample_design_json(false));
        bench.settle();
        assert!(!bench.ui(|ui| ui.pending_decisions.is_empty()), "kept");

        bench.click("design-decision-retry");
        bench.settle();
        release.send(()).expect("the first try still waits");
        bench.settle();
        let ids = bench.sent_ids();
        assert!(ids.len() == 2 && ids[0] == ids[1], "{ids:?}");
        assert!(bench.ui(|ui| ui.pending_decisions.is_empty()));
        bench.store.close();
    }
}

#[gpui::test]
fn an_accepted_change_request_keeps_the_text_carried_to_a_newer_revision(cx: &mut TestAppContext) {
    for carried in [true, false] {
        let mut bench = Bench::open_loaded(cx);
        bench
            .client
            .state
            .accept_revisions
            .store(true, Ordering::SeqCst);
        bench.click("design-revise");
        bench.write(FEEDBACK_INPUT, "Tighten the padding");
        let release = bench.hold_next();
        bench.click("design-gate-submit");
        bench.settle();
        if carried {
            bench.arrive(version(2, 'b'));
            bench.review_newer();
            bench.settle_loaded();
            bench.click("design-confirm-feedback");
        } else {
            bench.arrive(version(2, 'a'));
        }
        release.send(()).expect("the request still waits");
        bench.settle();
        assert_eq!(bench.revisions().len(), 1);
        let kept = if carried { "Tighten the padding" } else { "" };
        assert_eq!(bench.text(FEEDBACK_INPUT), kept, "carried: {carried}");
        let written_for = bench.ui(|ui| ui.feedback_artifact.as_ref().map(|key| key.revision));
        assert_eq!(written_for, carried.then_some(2));
        bench.store.close();
    }
}
