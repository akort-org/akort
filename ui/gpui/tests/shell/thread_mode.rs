//! Each new thread starts Workflow-first or Direct, as its form says.

use std::any::Any;
use std::sync::Arc;

use akort_client::{AkortClient, AkortStore, DeviceScope, Inbound, MemoryDeviceStorage, Rpc, v1};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::views::home::composer_input;
use gpui::{Bounds, Entity, Pixels, TestAppContext, VisualTestContext, point, px, size};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

use crate::home_support::*;
use v1::InteractionMode::{Default as Direct, Plan};

const ALL_STAGES: &str = "workflow:research,spec,build,review,verify,ship";
const HOME_WORKFLOW: &str = "home-composer-mode:workflow-first";
const HOME_DIRECT: &str = "home-composer-mode:direct";
const MODAL_WORKFLOW: &str = "new-thread-mode:workflow-first";
const MODAL_DIRECT: &str = "new-thread-mode:direct";

type Created = Arc<Mutex<Vec<v1::CreateMissionRequest>>>;

/// The shadow host drops the interaction mode, so the requests themselves are kept.
struct RecordingClient {
    inner: Arc<dyn AkortClient>,
    created: Created,
}

impl RecordingClient {
    fn record(&self, request: &dyn Any) {
        if let Some(request) = request.downcast_ref::<v1::CreateMissionRequest>() {
            self.created.lock().push(request.clone());
        }
    }
}

macro_rules! impl_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                self.inner.$method(request)
            }
        )*)*
    };
}

macro_rules! impl_recording_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for RecordingClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.record(&request);
                    self.inner.$method(request)
                }
            )*)*

            for_each_extended_unary_rpc!(impl_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
}
for_each_unary_rpc!(impl_recording_client);

/// Swaps in a store over the same host that keeps each CreateMission request.
fn record(session: &mut DesktopSession, seeded: bool) -> Created {
    let created = Created::default();
    let client = Arc::new(RecordingClient {
        inner: session.store.client(),
        created: created.clone(),
    });
    let scope: DeviceScope = session.store.scope().clone();
    let store = AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
    if seeded {
        let ready = session.rt.block_on(bootstrap_store(&store));
        ready.expect("the recording store bootstraps");
    }
    session.store = store;
    created
}

fn open_recorded(
    cx: &mut TestAppContext,
    seeded: bool,
    prepare: impl FnOnce(&mut DesktopSession),
) -> (Entity<DesktopSession>, VisualTestContext, Created) {
    let mut created = None;
    let (session, vcx) = open_home(cx, seeded, |s| {
        created = Some(record(s, seeded));
        prepare(s);
    });
    (session, vcx, created.expect("home was prepared"))
}

/// The mode and workflow stages of the only request sent since the last call.
fn sent(
    session: &Entity<DesktopSession>,
    vcx: &mut VisualTestContext,
    created: &Created,
) -> (Option<i32>, Option<String>) {
    settle(session, vcx, |s| !s.new_thread_submitting);
    let requests = std::mem::take(&mut *created.lock());
    let [request] = requests.as_slice() else {
        panic!("one request per launch, got {}", requests.len());
    };
    let stages = request.stages_ref.as_ref().map(|r| r.id.clone());
    (request.interaction_mode, stages)
}

fn workflow(stages: &str) -> (Option<i32>, Option<String>) {
    (Some(Plan as i32), Some(stages.to_owned()))
}

fn direct() -> (Option<i32>, Option<String>) {
    (Some(Direct as i32), None)
}

fn shown(vcx: &mut VisualTestContext, on: &'static str, off: &'static str) {
    assert!(vcx.debug_bounds(on).is_some(), "{on} is on screen");
    assert!(vcx.debug_bounds(off).is_none(), "{off} is not on screen");
}

fn go_home(session: &Entity<DesktopSession>, vcx: &mut VisualTestContext) {
    session.update(vcx, |s, cx| s.open_home(cx));
    vcx.run_until_parked();
}

fn open_modal(session: &Entity<DesktopSession>, vcx: &mut VisualTestContext) {
    session.update(vcx, |s, cx| s.open_new_thread_popover(cx));
    vcx.run_until_parked();
}

#[gpui::test]
fn home_launches_in_the_mode_its_pill_shows(cx: &mut TestAppContext) {
    let (session, mut vcx, created) = open_recorded(cx, true, |_| {});
    let launch = |vcx: &mut VisualTestContext, title: &str| {
        click(vcx, "home-composer-field");
        vcx.simulate_input(title);
        click(vcx, "home-start-thread");
        let request = sent(&session, vcx, &created);
        go_home(&session, vcx);
        request
    };
    shown(&mut vcx, HOME_WORKFLOW, HOME_DIRECT);
    assert_eq!(launch(&mut vcx, "By default"), workflow(ALL_STAGES));

    click(&mut vcx, HOME_WORKFLOW);
    shown(&mut vcx, HOME_DIRECT, HOME_WORKFLOW);
    assert_eq!(launch(&mut vcx, "Direct"), direct());
    // Direct is a choice for one thread, so the next one starts Workflow-first again.
    shown(&mut vcx, HOME_WORKFLOW, HOME_DIRECT);

    click(&mut vcx, HOME_WORKFLOW);
    click(&mut vcx, HOME_DIRECT);
    shown(&mut vcx, HOME_WORKFLOW, HOME_DIRECT);
    session.update(&mut vcx, |s, cx| {
        s.set_workflow_stage_enabled("Review", false, cx);
    });
    let without_review = workflow("workflow:research,spec,build,verify,ship");
    assert_eq!(launch(&mut vcx, "Toggled back"), without_review);
}

#[gpui::test]
fn a_draft_typed_during_a_direct_launch_does_not_inherit_direct(cx: &mut TestAppContext) {
    let (session, mut vcx, created) = open_recorded(cx, true, |_| {});
    click(&mut vcx, "home-composer-field");
    vcx.simulate_input("Direct");
    click(&mut vcx, HOME_WORKFLOW);
    click(&mut vcx, "home-start-thread");
    assert!(session.read_with(&vcx, |s, _| s.new_thread_submitting));
    click(&mut vcx, "home-composer-field");
    vcx.simulate_input(" and then the next one");
    assert_eq!(sent(&session, &mut vcx, &created), direct());
    go_home(&session, &mut vcx);
    let kept = vcx.update(|_, cx| composer_input(cx).read(cx).text().to_owned());
    assert_eq!(kept, "Direct and then the next one");
    shown(&mut vcx, HOME_WORKFLOW, HOME_DIRECT);
}

#[gpui::test]
fn every_way_to_submit_the_modal_sends_its_mode(cx: &mut TestAppContext) {
    let (session, mut vcx, created) = open_recorded(cx, true, |_| {});
    let submits: [fn(&mut VisualTestContext); 4] = [
        |vcx| vcx.simulate_keystrokes("enter"),
        |vcx| vcx.simulate_keystrokes("secondary-shift-enter"),
        |vcx| click(vcx, "new-thread-create-empty"),
        |vcx| click(vcx, "new-thread-submit"),
    ];
    for submit in submits {
        for toggles in 0..3 {
            go_home(&session, &mut vcx);
            open_modal(&session, &mut vcx);
            shown(&mut vcx, MODAL_WORKFLOW, MODAL_DIRECT);
            vcx.simulate_input("From the modal");
            for from in [MODAL_WORKFLOW, MODAL_DIRECT].into_iter().take(toggles) {
                click(&mut vcx, from);
            }
            let expected = if toggles == 1 {
                shown(&mut vcx, MODAL_DIRECT, MODAL_WORKFLOW);
                direct()
            } else {
                shown(&mut vcx, MODAL_WORKFLOW, MODAL_DIRECT);
                workflow(ALL_STAGES)
            };
            submit(&mut vcx);
            assert_eq!(sent(&session, &mut vcx, &created), expected);
        }
    }

    session.update(&mut vcx, |s, cx| {
        s.set_workflow_stage_enabled("Spec", false, cx);
    });
    open_modal(&session, &mut vcx);
    click(&mut vcx, "new-thread-submit");
    let without_spec = workflow("workflow:research,build,review,verify,ship");
    assert_eq!(sent(&session, &mut vcx, &created), without_spec);
}

#[gpui::test]
fn the_modal_opens_in_the_mode_asked_for_and_forgets_it(cx: &mut TestAppContext) {
    let (session, mut vcx, created) = open_recorded(cx, true, |_| {});
    open_modal(&session, &mut vcx);
    click(&mut vcx, MODAL_WORKFLOW);
    vcx.simulate_keystrokes("escape");
    open_modal(&session, &mut vcx);
    shown(&mut vcx, MODAL_WORKFLOW, MODAL_DIRECT);
    vcx.simulate_keystrokes("escape");

    session.update(&mut vcx, |s, cx| {
        s.open_new_thread_popover_with_mode(Direct, cx);
    });
    vcx.run_until_parked();
    shown(&mut vcx, MODAL_DIRECT, MODAL_WORKFLOW);
    click(&mut vcx, "new-thread-submit");
    assert_eq!(sent(&session, &mut vcx, &created), direct());
    open_modal(&session, &mut vcx);
    shown(&mut vcx, MODAL_WORKFLOW, MODAL_DIRECT);
}

#[gpui::test]
fn a_failed_direct_draft_comes_back_direct(cx: &mut TestAppContext) {
    let (session, mut vcx, created) = open_recorded(cx, false, ghost);
    open_modal(&session, &mut vcx);
    click(&mut vcx, MODAL_WORKFLOW);
    vcx.simulate_input("Keep this draft");
    vcx.simulate_keystrokes("enter escape");
    assert_eq!(sent(&session, &mut vcx, &created), direct());
    open_modal(&session, &mut vcx);
    shown(&mut vcx, MODAL_DIRECT, MODAL_WORKFLOW);
    vcx.simulate_keystrokes("enter");
    assert_eq!(sent(&session, &mut vcx, &created), direct());
}

fn inside(outer: Bounds<Pixels>, inner: Bounds<Pixels>) -> bool {
    inner.left() >= outer.left()
        && inner.right() <= outer.right()
        && inner.top() >= outer.top()
        && inner.bottom() <= outer.bottom()
}

#[gpui::test]
fn the_controls_fit_at_every_width(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, false, |s| {
        let long = "A project whose name is far too long for its chip";
        Arc::make_mut(&mut s.projects).push(project("project-long", long));
        Arc::make_mut(&mut s.projects).push(project("project-other", "Other"));
    });
    for (height, width) in [700.0, 1600.0]
        .into_iter()
        .flat_map(|h| (480..=1500).step_by(20).map(move |w| (h, w as f32)))
    {
        vcx.simulate_resize(size(px(width), px(height)));
        vcx.run_until_parked();
        let mut bounds = |selector| vcx.debug_bounds(selector).expect(selector);
        let field = bounds("home-composer-field");
        let controls = [
            field,
            bounds("home-composer-project"),
            bounds("home-composer-worktree"),
            bounds(HOME_WORKFLOW),
            bounds("home-start-thread"),
        ];
        let page = Bounds::new(point(px(24.0), px(0.0)), size(px(width - 48.0), px(height)));
        let at = format!("{width}x{height}: {controls:?}");
        assert!(field.size.width >= px(200.0), "{at}");
        for (ix, control) in controls.iter().enumerate() {
            assert!(inside(page, *control), "{at}");
            let mut rest = controls[ix + 1..].iter();
            assert!(rest.all(|other| !control.intersects(other)), "{at}");
        }

        open_modal(&session, &mut vcx);
        let card = vcx.debug_bounds("new-thread-card").expect("the modal");
        let chip = vcx.debug_bounds(MODAL_WORKFLOW).expect("the mode chip");
        assert!(inside(card, chip), "{width}x{height}: {chip:?} in {card:?}");
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
    }
}
