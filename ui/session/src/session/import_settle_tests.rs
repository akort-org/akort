//! Import reads that report back exactly once, whether they worked or not.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{ENV_LOCAL, IMPORT_SHADOW_T3};
use akort_client::{ClientError, Rpc, ScenarioInput};
use gpui::{Context, Entity, TestAppContext};
use tokio::runtime::Runtime;

use super::DesktopSession;
use super::receipts::BackgroundCall;
use crate::test_support::{shadow_session, wait_until};
use crate::v1;

const REPO: &str = "/fixture/settle-repo";

/// What one callback saw: its result, and the manifests and items the session showed then.
#[derive(Clone, Debug, PartialEq)]
struct Settled {
    result: Result<(), String>,
    manifests: usize,
    items: usize,
}

type Calls = Rc<RefCell<Vec<Settled>>>;
type OnSettled =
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
            s.last_error = Some("send: offline".into());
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
        start: impl FnOnce(&mut DesktopSession, OnSettled, &mut Context<DesktopSession>),
    ) -> Settled {
        let calls = self.calls.clone();
        let on_settled: OnSettled = Box::new(move |s, result, _| {
            calls.borrow_mut().push(Settled {
                result,
                manifests: s.snapshot.import_manifests.len(),
                items: s.snapshot.import_items.len(),
            });
        });
        self.session.update(cx, |s, cx| start(s, on_settled, cx));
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
    fn settle_preview(&self, cx: &mut TestAppContext, rpc: Rpc<v1::Receipt>) -> Settled {
        self.settle(cx, |s, done, cx| {
            s.settle_preview(preview_call(Duration::from_secs(5)), rpc, cx, done);
        })
    }
}

fn preview_call(timeout: Duration) -> BackgroundCall {
    BackgroundCall {
        timeout,
        ..BackgroundCall::new("preview import", REPO)
    }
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

fn error(settled: &Settled) -> &str {
    settled.result.as_ref().expect_err("the read failed")
}

#[gpui::test]
fn refreshed_manifests_and_items_are_shown_when_the_callback_runs(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    fixture.seed_manifests(cx);
    let refreshed = fixture.settle(cx, |s, done, cx| s.refresh_imports_then(cx, done));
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
        s.preview_import_then(reference("repo", REPO), cx, done);
    });
    assert_eq!(settled.result, Ok(()));
    assert_eq!((settled.manifests, settled.items), (1, 1));
}

#[gpui::test]
fn a_preview_the_host_refuses_settles_with_its_reason(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    fixture.seed_manifests(cx);
    let settled = fixture.settle(cx, |s, done, cx| {
        s.preview_import_then(reference("repo", "/fixture/absent"), cx, done);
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

#[gpui::test]
fn an_rpc_that_never_answers_settles_when_its_time_is_up(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    let settled = fixture.settle(cx, |s, done, cx| {
        let call = preview_call(Duration::from_millis(20));
        s.settle_preview(call, Box::pin(std::future::pending()), cx, done);
    });
    assert_eq!(error(&settled), "preview import: timed out after 20ms");
}
