//! The workflow stages switched off, a device-local preference in `$STATE_DIR/desktop-workflow-stages-off`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use akort_gpui::session::DesktopSession;
use gpui::{App, Entity};

use crate::storage::write_private_atomic;

const STAGES_OFF_FILE: &str = "desktop-workflow-stages-off";

/// One stage name per line; a missing file means every stage is on.
fn load(state_dir: &Path) -> Vec<String> {
    match std::fs::read_to_string(state_dir.join(STAGES_OFF_FILE)) {
        Ok(raw) => raw
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            tracing::warn!(
                code = "desktop_workflow_stages_unreadable",
                %error,
                "keeping every workflow stage on"
            );
            Vec::new()
        }
    }
}

fn save(state_dir: &Path, off: &[&str]) -> Result<(), String> {
    let text: String = off.iter().map(|name| format!("{name}\n")).collect();
    write_private_atomic(&state_dir.join(STAGES_OFF_FILE), text.as_bytes())
}

/// Tells a change the owner made from what the file already says.
pub struct WorkflowStagesPref {
    state_dir: PathBuf,
    handled: Vec<&'static str>,
}

impl WorkflowStagesPref {
    /// Applies the saved opt-outs to `session` without writing them back.
    pub fn restore(session: &Entity<DesktopSession>, state_dir: PathBuf, cx: &mut App) -> Self {
        let off = load(&state_dir);
        let handled = session.update(cx, |session, cx| {
            if !off.is_empty() {
                session.opt_out_workflow_stages(&off, cx);
            }
            session.opted_out_workflow_stages()
        });
        Self { state_dir, handled }
    }

    /// Saves the opt-outs when they changed; a failed save is reported once per change.
    pub fn save_change(&mut self, session: &DesktopSession) {
        let off = session.opted_out_workflow_stages();
        if off == self.handled {
            return;
        }
        if let Err(error) = save(&self.state_dir, &off) {
            tracing::warn!(
                code = "desktop_workflow_stages_not_saved",
                %error,
                "the workflow stages last only until Akort closes"
            );
        }
        self.handled = off;
    }
}

#[cfg(test)]
mod tests {
    use akort_ui_session::test_support::test_session;
    use gpui::TestAppContext;

    use super::*;
    use crate::handoff::tests::TempDir;

    /// A session that restores and saves its stages as the desktop does.
    fn start(dir: &TempDir, cx: &mut TestAppContext) -> Entity<DesktopSession> {
        let session = test_session(cx, false);
        cx.update(|cx| {
            let mut pref = WorkflowStagesPref::restore(&session, dir.path().to_path_buf(), cx);
            cx.observe(&session, move |session, cx| {
                pref.save_change(session.read(cx));
            })
            .detach();
        });
        cx.run_until_parked();
        session
    }

    fn off(session: &Entity<DesktopSession>, cx: &TestAppContext) -> Vec<&'static str> {
        session.read_with(cx, |s, _| s.opted_out_workflow_stages())
    }

    #[gpui::test]
    fn opt_outs_survive_a_restart(cx: &mut TestAppContext) {
        let dir = TempDir::new("workflow-stages-restart");
        let file = dir.path().join(STAGES_OFF_FILE);
        let session = start(&dir, cx);
        for stage in ["Verify", "Research"] {
            session.update(cx, |s, cx| s.set_workflow_stage_enabled(stage, false, cx));
            cx.run_until_parked();
        }
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "Research\nVerify\n"
        );

        let session = start(&dir, cx);
        assert_eq!(off(&session, cx), ["Research", "Verify"]);
        session.update(cx, |s, cx| s.restore_default_workflow_stages(cx));
        cx.run_until_parked();
        assert!(load(dir.path()).is_empty());
        let session = start(&dir, cx);
        assert!(off(&session, cx).is_empty());
    }

    #[gpui::test]
    fn a_missing_file_keeps_every_stage_on_and_is_not_created(cx: &mut TestAppContext) {
        let dir = TempDir::new("workflow-stages-missing");
        let session = start(&dir, cx);
        session.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert!(off(&session, cx).is_empty());
        assert!(!dir.path().join(STAGES_OFF_FILE).exists());
    }

    #[gpui::test]
    fn an_unknown_name_is_skipped_and_the_file_is_not_rewritten(cx: &mut TestAppContext) {
        const SAVED: &str = "Deploy\n\n Ship \n";
        let dir = TempDir::new("workflow-stages-unknown");
        let file = dir.path().join(STAGES_OFF_FILE);
        std::fs::write(&file, SAVED).unwrap();
        let session = start(&dir, cx);
        session.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(off(&session, cx), ["Ship"]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), SAVED);
    }

    #[gpui::test]
    fn an_unreadable_file_keeps_every_stage_on(cx: &mut TestAppContext) {
        let dir = TempDir::new("workflow-stages-unreadable");
        std::fs::write(dir.path().join(STAGES_OFF_FILE), [0xff, 0xfe]).unwrap();
        let session = start(&dir, cx);
        assert!(off(&session, cx).is_empty());
    }
}
