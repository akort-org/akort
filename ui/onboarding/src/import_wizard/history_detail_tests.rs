//! The buttons of one import, as drawn.

use std::sync::Arc;

use gpui::{Entity, Render, TestAppContext, VisualTestContext, size};

use akort_client::shadow::atlas::IMPORT_SHADOW_CODEX as MANIFEST;
use akort_ui_session::test_support::test_session;

use super::*;

const COMMIT: &str = "import-wizard-commit";
const CANCEL: &str = "import-wizard-cancel-staged";
const REMOVE: &str = "import-wizard-remove";

struct Detail(Entity<DesktopSession>);

impl Render for Detail {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.0.update(cx, |session, cx| {
            let manifest = session.import_manifest(MANIFEST).cloned();
            let detail = manifest.map(|manifest| {
                render_manifest_detail(session, &manifest, v1::DuplicatePolicy::Skip, 0.0, cx)
            });
            div().children(detail)
        })
    }
}

fn reference(kind: &str, id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision: 2,
        ..Default::default()
    })
}

/// The demo's import in this state; its items were read by its id, so they are newer than the list.
fn list(session: &mut DesktopSession, status: v1::ImportStatus, cx: &mut Context<DesktopSession>) {
    session.publish_edit_for_test(
        |next| {
            let manifests = Arc::make_mut(&mut next.import_manifests);
            manifests.get_mut(MANIFEST).expect("listed").status = Some(status as i32);
            for item in Arc::make_mut(&mut next.import_items).values_mut() {
                item.copy_ref = reference("threads", "copy-1");
            }
        },
        cx,
    );
}

fn record_commit(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let id = format!("{:020}-{:032x}", 1, 1);
    let row = v1::ActivityEvent {
        r#ref: reference("activity", &id),
        kind: Some(v1::ActivityKind::ImportCommitted as i32),
        severity: Some(v1::ActivitySeverity::Success as i32),
        subject: reference("imports", MANIFEST),
        ..Default::default()
    };
    session.publish_edit_for_test(
        |next| Arc::make_mut(&mut next.activity).rows = [(id, row)].into(),
        cx,
    );
}

fn shown(host: &Entity<Detail>, vcx: &mut VisualTestContext) -> [bool; 3] {
    host.update(vcx, |_, cx| cx.notify());
    vcx.run_until_parked();
    [COMMIT, CANCEL, REMOVE].map(|button| vcx.debug_bounds(button).is_some())
}

#[gpui::test]
fn a_proven_import_offers_nothing_until_a_list_shows_it(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.apply_initial_view("imports").expect("a known view");
        s.detach_store_feed();
        list(s, v1::ImportStatus::Staged, cx);
    });
    let (host, vcx) = cx.add_window_view(|_, _| Detail(session.clone()));
    vcx.simulate_resize(size(px(900.0), px(900.0)));
    assert_eq!(shown(&host, vcx), [true, true, false]);
    session.update(vcx, record_commit);
    assert_eq!(shown(&host, vcx), [false; 3]);
    session.update(vcx, |s, cx| list(s, v1::ImportStatus::Committed, cx));
    assert_eq!(shown(&host, vcx), [false, false, true]);
}
