//! The wizard goes by what the host lists, also when the journal says something else.

use std::sync::Arc;

use gpui::{Entity, Render, TestAppContext, VisualTestContext, size};

use akort_client::shadow::atlas::IMPORT_SHADOW_CODEX as MANIFEST;
use akort_ui_session::session::WorkspaceImportOp;
use akort_ui_session::test_support::test_session;

use crate::import_wizard::{build_workspace_import_plan, set_selected_workspace_paths};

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
fn the_buttons_follow_the_host_and_not_the_journal(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.apply_initial_view("imports").expect("a known view");
        s.detach_store_feed();
        list(s, v1::ImportStatus::Committed, cx);
        record_commit(s, cx);
    });
    let (host, vcx) = cx.add_window_view(|_, _| Detail(session.clone()));
    vcx.simulate_resize(size(px(900.0), px(900.0)));
    assert_eq!(shown(&host, vcx), [false, false, true]);
    // A restored backup has the import staged again.
    session.update(vcx, |s, cx| list(s, v1::ImportStatus::Staged, cx));
    assert_eq!(shown(&host, vcx), [true, true, false]);
}

#[gpui::test]
fn a_second_workspace_is_planned_although_the_journal_has_the_commit(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.apply_initial_view("imports").expect("a known view");
        s.detach_store_feed();
        list(s, v1::ImportStatus::Staged, cx);
        s.publish_edit_for_test(
            |next| {
                let items = Arc::make_mut(&mut next.import_items).values_mut();
                let own = items.filter(|item| item.manifest_id == MANIFEST);
                for (at, item) in own.enumerate() {
                    item.disposition = Some(v1::ImportItemDisposition::New as i32);
                    item.selected = Some(at == 0);
                    let root = if at == 0 { "/repos/a" } else { "/repos/b" };
                    item.workspace_root = Some(root.to_owned());
                }
            },
            cx,
        );
        record_commit(s, cx);
        set_selected_workspace_paths(["/repos/b".to_owned()], cx);
        let (plan, selected) = build_workspace_import_plan(s, cx);
        assert_eq!(selected, 1);
        let is_planned = plan.history.iter().any(|op| {
            matches!(op, WorkspaceImportOp::RestageAndCommit { manifest_ref, .. } if manifest_ref.id == MANIFEST)
        });
        assert!(is_planned, "{:?}", plan.history);
    });
}
