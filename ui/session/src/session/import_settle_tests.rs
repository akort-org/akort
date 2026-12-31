//! Import reads that report back exactly once, whether they worked or not.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use akort_client::shadow::atlas::{ENV_LOCAL, IMPORT_SHADOW_T3};
use akort_client::{ClientError, Rpc, ScenarioInput};
use gpui::{Context, Entity, TestAppContext};
use tokio::runtime::Runtime;

use super::receipts::BackgroundCall;
use super::{DesktopSession, PreviewEnd};
use crate::test_support::{shadow_session, wait_until};
use crate::v1;

const REPO: &str = "/fixture/settle-repo";

/// What one callback saw: its result, and the manifests and items the session showed then.
#[derive(Clone, Debug, PartialEq)]
struct ReadResult {
    result: Result<(), String>,
    manifests: usize,
    items: usize,
}

type Calls = Rc<RefCell<Vec<ReadResult>>>;
type WhenRead =
    Box<dyn FnOnce(&mut DesktopSession, Result<(), String>, &mut Context<DesktopSession>)>;

struct Fixture {
    rt: Arc<Runtime>,
    session: Entity<DesktopSession>,
    calls: Calls,
}

impl Fixture {
    /// The store feed is off, so only the runner can bring rows into the session.
    fn new(cx: &mut TestAppContext) -> Self {
        let (rt, _, session) = shadow_session(cx);
        session.update(cx, |s, _| {
            s.detach_store_feed();
            s.set_last_error_for_test(Some("send: offline".into()));
            s.status_notice = Some("Saved".into());
        });
        Self {
            rt,
            session,
            calls: Calls::default(),
        }
    }

    fn seed_manifests(&self, cx: &mut TestAppContext) {
        self.session.update(cx, |s, _| {
            s.shadow
                .as_ref()
                .expect("shadow controls")
                .seed_onboarding_imports();
        });
    }

    fn seed_repo(&self, cx: &mut TestAppContext) {
        let shadow = self.session.read_with(cx, |s, _| s.shadow.clone());
        let source = ScenarioInput::SeedImportSource {
            kind: "repo".into(),
            path: REPO.into(),
            fingerprint: "fp-settle".into(),
            title: "settle-repo".into(),
            item_ids: Vec::new(),
        };
        self.rt
            .block_on(shadow.expect("shadow controls").inject(source))
            .expect("source is seeded");
    }

    /// Starts one read, then returns what its only callback saw.
    fn settle(
        &self,
        cx: &mut TestAppContext,
        start: impl FnOnce(&mut DesktopSession, WhenRead, &mut Context<DesktopSession>),
    ) -> ReadResult {
        self.settle_after(cx, Duration::ZERO, start)
    }

    /// Like `settle`, once `wait` has passed on GPUI's clock.
    fn settle_after(
        &self,
        cx: &mut TestAppContext,
        wait: Duration,
        start: impl FnOnce(&mut DesktopSession, WhenRead, &mut Context<DesktopSession>),
    ) -> ReadResult {
        let calls = self.calls.clone();
        let on_settled: WhenRead = Box::new(move |s, result, _| {
            calls.borrow_mut().push(ReadResult {
                result,
                manifests: s.snapshot.import_manifests.len(),
                items: s.snapshot.import_items.len(),
            });
        });
        self.session.update(cx, |s, cx| start(s, on_settled, cx));
        cx.run_until_parked();
        cx.executor().advance_clock(wait);
        let calls = self.calls.clone();
        wait_until(cx, &self.rt, &self.session, |_| !calls.borrow().is_empty());
        for _ in 0..20 {
            self.rt.block_on(tokio::task::yield_now());
            cx.run_until_parked();
        }
        self.session.read_with(cx, |s, _| {
            assert_eq!(s.last_error.as_deref(), Some("send: offline"));
            assert_eq!(s.status_notice.as_deref(), Some("Saved"));
        });
        let mut seen = self.calls.take();
        assert_eq!(seen.len(), 1, "settled once: {seen:?}");
        seen.remove(0)
    }

    /// Runs the preview chain on a preview RPC of the test's own.
    fn settle_preview(&self, cx: &mut TestAppContext, rpc: Rpc<v1::Receipt>) -> ReadResult {
        self.settle(cx, |s, done, cx| {
            let call = BackgroundCall::new("preview import", REPO);
            s.settle_preview(call, rpc, cx, |_, _, _| {}, done);
        })
    }
}

/// Previews a repo of the shadow host through the store.
fn preview(s: &mut DesktopSession, id: &str, done: WhenRead, cx: &mut Context<DesktopSession>) {
    let command = s.import_preview_command(reference("repo", id));
    let command = command.expect("a valid source");
    s.preview_import_then(command, cx, |_, _, _| {}, done);
}

fn reference(kind: &str, id: &str) -> v1::Ref {
    v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        environment_id: ENV_LOCAL.to_owned(),
        ..Default::default()
    }
}

fn answered(phase: v1::ReceiptPhase, result: Option<v1::Ref>) -> Rpc<v1::Receipt> {
    let receipt = v1::Receipt {
        phase: Some(phase as i32),
        result,
        ..Default::default()
    };
    Box::pin(async move { Ok(receipt) })
}

fn error(settled: &ReadResult) -> &str {
    settled.result.as_ref().expect_err("the read failed")
}

#[gpui::test]
fn refreshed_manifests_and_items_are_shown_when_the_callback_runs(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    fixture.seed_manifests(cx);
    let refreshed = fixture.settle(cx, |s, done, cx| {
        s.refresh_imports_then(cx, |s, listed, cx| {
            done(s, listed.map(|complete| assert!(complete)), cx);
        });
    });
    assert_eq!(refreshed.result, Ok(()));
    assert_eq!((refreshed.manifests, refreshed.items), (3, 0));

    let manifest_ref = reference("imports", IMPORT_SHADOW_T3);
    let listed = fixture.settle(cx, |s, done, cx| {
        s.refresh_import_items_then(manifest_ref, cx, done);
    });
    assert_eq!(listed.result, Ok(()));
    assert!(listed.items > 0);
}

#[gpui::test]
fn a_preview_settles_after_its_manifest_and_items_arrived(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    fixture.seed_repo(cx);
    let settled = fixture.settle(cx, |s, done, cx| {
        preview(s, REPO, done, cx);
    });
    assert_eq!(settled.result, Ok(()));
    assert_eq!((settled.manifests, settled.items), (1, 1));
}

#[gpui::test]
fn a_preview_the_host_refuses_settles_with_its_reason(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    fixture.seed_manifests(cx);
    let settled = fixture.settle(cx, |s, done, cx| {
        preview(s, "/fixture/absent", done, cx);
    });
    assert_eq!(error(&settled), "preview import: target not found");
    assert_eq!(settled.manifests, 0, "no later step ran");
}

#[gpui::test]
fn a_preview_without_a_manifest_runs_no_later_step(cx: &mut TestAppContext) {
    use v1::ReceiptPhase::{Completed, Failed, Rejected};
    let fixture = Fixture::new(cx);
    fixture.seed_manifests(cx);
    let nameless = "preview import: the receipt names no import manifest";
    let manifest = || Some(reference("imports", IMPORT_SHADOW_T3));
    for (phase, result, expected) in [
        (Rejected, manifest(), "preview import: rejected"),
        (Failed, manifest(), "preview import: failed"),
        (Completed, None, nameless),
        (Completed, Some(reference("projects", "p-1")), nameless),
        (Completed, Some(reference("imports", "")), nameless),
    ] {
        let settled = fixture.settle_preview(cx, answered(phase, result));
        assert_eq!(error(&settled), expected);
        assert_eq!(settled.manifests, 0, "no later step ran");
    }
}

#[gpui::test]
fn a_preview_whose_import_is_not_listed_fails(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    fixture.seed_manifests(cx);
    let unlisted = Some(reference("imports", "import-unlisted"));
    let read = fixture.settle_preview(cx, answered(v1::ReceiptPhase::Completed, unlisted));
    assert_eq!(
        error(&read),
        "preview import: the new import is not among the listed ones"
    );
}

#[gpui::test]
fn a_dead_or_failing_rpc_still_settles(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    let refused = Box::pin(async { Err(ClientError::Closed) });
    let settled = fixture.settle_preview(cx, refused);
    assert_eq!(error(&settled), "preview import: stream closed");

    let panics = Box::pin(async { panic!("rpc died") });
    let settled = fixture.settle_preview(cx, panics);
    assert!(error(&settled).contains("rpc died"), "{settled:?}");
}

#[gpui::test]
fn items_of_a_ref_that_names_no_manifest_settle_with_an_error(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    let settled = fixture.settle(cx, |s, done, cx| {
        s.refresh_import_items_then(reference("projects", "p-1"), cx, done);
    });
    let error = error(&settled);
    assert!(
        error.starts_with("refresh import items: invalid argument"),
        "{error}"
    );
}

/// Sets its flag when the RPC that owns it is dropped.
struct Dropped(Arc<AtomicBool>);

impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

const DEADLINE: Duration = Duration::from_secs(120);

#[gpui::test]
fn a_read_that_never_answers_ends_when_its_time_is_up(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = Dropped(dropped.clone());
    let rpc: Rpc<()> = Box::pin(async move {
        let _guard = guard;
        std::future::pending().await
    });
    let read = fixture.settle_after(cx, DEADLINE, |s, done, cx| {
        let call = BackgroundCall::new("refresh imports", "all manifests");
        s.run_background(call, rpc, cx, Ok, done);
    });
    assert_eq!(error(&read), "refresh imports: timed out after 120s");
    assert!(dropped.load(Ordering::SeqCst), "nothing reads on");
}

#[gpui::test]
fn a_preview_past_its_deadline_runs_on_and_reports_its_end_once(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    for end in [PreviewEnd::Refused, PreviewEnd::Unanswered] {
        let (send, answer) = tokio::sync::oneshot::channel::<v1::Receipt>();
        let rpc = Box::pin(async move { answer.await.map_err(|_| ClientError::Closed) });
        let ended = Rc::new(RefCell::new(Vec::new()));
        let seen = ended.clone();
        let read = fixture.settle_after(cx, DEADLINE, |s, done, cx| {
            let call = BackgroundCall::new("preview import", REPO);
            let on_ended = move |_: &mut DesktopSession, end, _: &mut Context<_>| {
                seen.borrow_mut().push(end);
            };
            s.settle_preview(call, rpc, cx, on_ended, done);
        });
        assert_eq!(error(&read), "preview import: timed out after 120s");
        assert!(ended.borrow().is_empty(), "its outcome is unknown");

        if end == PreviewEnd::Refused {
            let refused = v1::Receipt {
                phase: Some(v1::ReceiptPhase::Rejected as i32),
                ..Default::default()
            };
            send.send(refused).expect("the RPC still runs");
        } else {
            drop(send);
        }
        wait_until(cx, &fixture.rt, &fixture.session, |_| {
            !ended.borrow().is_empty()
        });
        assert_eq!(*ended.borrow(), [end]);
        assert!(fixture.calls.borrow().is_empty(), "the caller hears once");
    }
}
