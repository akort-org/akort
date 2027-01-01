use gpui::{Context, Entity, IntoElement, Render, TestAppContext, Window, px, size};

use akort_ui_session::session::DesktopSession;
use akort_ui_session::test_support::test_session;

use super::{CANCEL_STAGED_COPY, render_manifest_detail};
use crate::v1;

const NOTE_SELECTOR: &str = "import-wizard-cancel-staged-note";

struct DetailHost {
    session: Entity<DesktopSession>,
    manifest: v1::ImportManifest,
}

impl Render for DetailHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let manifest = self.manifest.clone();
        self.session.update(cx, |session, cx| {
            render_manifest_detail(session, &manifest, v1::DuplicatePolicy::Skip, 0.0, cx)
        })
    }
}

fn manifest_with_status(status: v1::ImportStatus) -> v1::ImportManifest {
    v1::ImportManifest {
        r#ref: Some(v1::Ref {
            kind: "imports".to_owned(),
            id: "import-staged-note".to_owned(),
            revision: 2,
            environment_id: "env-local".to_owned(),
        }),
        source_ref: Some(v1::Ref {
            kind: "codex".to_owned(),
            id: "/src/codex".to_owned(),
            revision: 0,
            environment_id: "env-local".to_owned(),
        }),
        status: Some(status as i32),
        ..Default::default()
    }
}

#[gpui::test]
fn cancel_staged_note_is_shown_only_for_staged_manifests(cx: &mut TestAppContext) {
    assert!(CANCEL_STAGED_COPY.contains("already imported"));
    assert!(CANCEL_STAGED_COPY.contains("Akort"));

    let session = test_session(cx, false);
    let (host, vcx) = cx.add_window_view(|_, _| DetailHost {
        session: session.clone(),
        manifest: manifest_with_status(v1::ImportStatus::Staged),
    });
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(800.0), px(600.0)));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds(NOTE_SELECTOR).is_some());

    for status in [
        v1::ImportStatus::Previewed,
        v1::ImportStatus::Committed,
        v1::ImportStatus::Cancelled,
    ] {
        host.update(&mut vcx, |view, cx| {
            view.manifest = manifest_with_status(status);
            cx.notify();
        });
        vcx.run_until_parked();
        assert!(
            vcx.debug_bounds(NOTE_SELECTOR).is_none(),
            "cancel-staged note must not show for {status:?}"
        );
    }
}
