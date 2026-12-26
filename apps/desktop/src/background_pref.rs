//! "Keep running in background", shared with akortd in `$STATE_DIR/desktop-background`.

use std::path::{Path, PathBuf};

use akort_gpui::session::{BackgroundMode, DesktopSession};
use akort_proto::desktop_state::{BACKGROUND_FILE, background_text, read_keep_running};
use gpui::{App, Entity};

use crate::storage::write_private_atomic;

pub fn load(state_dir: &Path) -> bool {
    let (keep_running, problem) = read_keep_running(state_dir);
    if let Some(problem) = problem {
        tracing::warn!(
            code = "desktop_background_unreadable",
            %problem,
            keep_running,
            "using the default background preference"
        );
    }
    keep_running
}

fn save(state_dir: &Path, keep_running: bool) -> Result<(), String> {
    write_private_atomic(
        &state_dir.join(BACKGROUND_FILE),
        background_text(keep_running).as_bytes(),
    )
}

/// Offers the preference in Settings and saves every change; one that cannot be saved is undone and shown.
pub fn follow(session: &Entity<DesktopSession>, state_dir: PathBuf, cx: &mut App) {
    let mut saved = load(&state_dir);
    session.update(cx, |session, cx| {
        session.background = Some(BackgroundMode::new(saved));
        cx.notify();
    });
    cx.observe(session, move |session, cx| {
        let Some(background) = session.read(cx).background else {
            return;
        };
        if background.keep_running == saved {
            return;
        }
        match save(&state_dir, background.keep_running) {
            Ok(()) => saved = background.keep_running,
            Err(error) => {
                tracing::error!(
                    code = "desktop_background_not_saved",
                    %error,
                    "the background preference is unchanged"
                );
                session.update(cx, |session, cx| {
                    session.keep_running_not_saved(saved, &error, cx);
                });
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use akort_ui_session::test_support::test_session;
    use gpui::TestAppContext;

    use super::*;
    use crate::handoff::tests::TempDir;

    #[test]
    fn the_preference_round_trips_and_defaults_to_on() {
        let dir = TempDir::new("background-pref");
        assert!(load(dir.path()), "missing");
        for keep_running in [false, true] {
            save(dir.path(), keep_running).unwrap();
            assert_eq!(load(dir.path()), keep_running);
            assert_eq!(read_keep_running(dir.path()), (keep_running, None));
        }
        std::fs::write(dir.path().join(BACKGROUND_FILE), "maybe").unwrap();
        assert!(load(dir.path()), "an unknown value keeps agents running");
    }

    #[gpui::test]
    fn a_toggle_is_saved_and_a_failed_save_is_undone_and_shown(cx: &mut TestAppContext) {
        let dir = TempDir::new("background-follow");
        save(dir.path(), false).unwrap();
        let session = test_session(cx, true);
        cx.update(|cx| follow(&session, dir.path().to_path_buf(), cx));
        cx.run_until_parked();
        let shown = |cx: &TestAppContext| {
            session.read_with(cx, |s, _| s.background.map(|b| b.keep_running))
        };
        assert_eq!(shown(cx), Some(false));

        session.update(cx, |s, cx| s.set_keep_running(true, cx));
        cx.run_until_parked();
        assert_eq!(read_keep_running(dir.path()), (true, None));

        let file = dir.path().join(BACKGROUND_FILE);
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        session.update(cx, |s, cx| s.set_keep_running(false, cx));
        cx.run_until_parked();
        assert_eq!(shown(cx), Some(true), "back to the saved value");
        let toasts = session.read_with(cx, |s, _| s.toasts.len());
        assert_eq!(toasts, 1);

        std::fs::remove_dir(&file).unwrap();
        session.update(cx, |s, cx| s.set_keep_running(false, cx));
        cx.run_until_parked();
        assert_eq!(read_keep_running(dir.path()), (false, None));
    }
}
