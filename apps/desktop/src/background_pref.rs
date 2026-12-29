//! "Keep running in background", shared with akortd in `$STATE_DIR/desktop-background`.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use akort_gpui::session::{BackgroundMode, DesktopSession, SettingsPage};
use akort_host_fs::desktop_state::{BACKGROUND_FILE, background_text, read_keep_running};
use gpui::{App, Context, Entity, Window};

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

/// Shows the saved preference in Settings and saves what the owner changes there.
#[derive(Clone)]
pub struct BackgroundPref {
    state_dir: PathBuf,
    /// What the file says as far as we know; the session differs from it only until its change is saved.
    saved: Rc<Cell<bool>>,
}

impl BackgroundPref {
    /// Saves every change of the session, undoes and shows one that cannot be saved, and reads again when Settings > App opens.
    pub fn follow(session: &Entity<DesktopSession>, state_dir: PathBuf, cx: &mut App) -> Self {
        let pref = Self {
            saved: Rc::new(Cell::new(load(&state_dir))),
            state_dir,
        };
        session.update(cx, |session, cx| {
            session.background = Some(BackgroundMode::new(pref.saved.get()));
            cx.notify();
        });
        let following = pref.clone();
        let mut shown_visit = None;
        cx.observe(session, move |session, cx| {
            following.save_change(&session, cx);
            let state = session.read(cx);
            let on_app = state.settings_open && state.settings_page == SettingsPage::App;
            let visit = on_app.then(|| state.settings_visit_seq());
            if std::mem::replace(&mut shown_visit, visit) != visit && on_app {
                session.update(cx, |session, cx| following.reread(session, cx));
            }
        })
        .detach();
        pref
    }

    pub fn reread_on_activation(
        self,
        session: &Entity<DesktopSession>,
        window: &mut Window,
        cx: &mut App,
    ) {
        session.update(cx, |_, cx| {
            cx.observe_window_activation(window, move |session, window, cx| {
                if window.is_window_active() {
                    self.reread(session, cx);
                }
            })
            .detach();
        });
    }

    /// Shows what another window saved meanwhile; never writes, and leaves a change that is not saved yet alone.
    fn reread(&self, session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
        let shown = session.background.map(|background| background.keep_running);
        if shown != Some(self.saved.get()) {
            return;
        }
        self.saved.set(load(&self.state_dir));
        session.show_saved_keep_running(self.saved.get(), cx);
    }

    fn save_change(&self, session: &Entity<DesktopSession>, cx: &mut App) {
        let Some(background) = session.read(cx).background else {
            return;
        };
        if background.keep_running == self.saved.get() {
            return;
        }
        match save(&self.state_dir, background.keep_running) {
            Ok(()) => self.saved.set(background.keep_running),
            Err(error) => {
                tracing::error!(
                    code = "desktop_background_not_saved",
                    %error,
                    "the background preference is unchanged"
                );
                session.update(cx, |session, cx| {
                    session.keep_running_not_saved(self.saved.get(), &error, cx);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use akort_gpui::session::{BackgroundHost, TrayIcon};
    use akort_ui_session::test_support::test_session;
    use gpui::TestAppContext;

    use super::*;
    use crate::handoff::tests::TempDir;

    fn managed(session: &Entity<DesktopSession>, cx: &mut TestAppContext) {
        let tray = TrayIcon::Visible;
        let host = BackgroundHost::Managed { tray };
        session.update(cx, |s, cx| s.set_background_host(host, cx));
        cx.run_until_parked();
    }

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
        cx.update(|cx| BackgroundPref::follow(&session, dir.path().to_path_buf(), cx));
        cx.run_until_parked();
        let shown = |cx: &TestAppContext| {
            session.read_with(cx, |s, _| s.background.map(|b| b.keep_running))
        };
        assert_eq!(shown(cx), Some(false));

        session.update(cx, |s, cx| s.set_keep_running(true, cx));
        cx.run_until_parked();
        assert_eq!(
            shown(cx),
            Some(false),
            "not before akortd is known to be ours"
        );
        assert_eq!(read_keep_running(dir.path()), (false, None));
        managed(&session, cx);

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

    struct Blank;

    impl gpui::Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            gpui::Empty
        }
    }

    #[gpui::test]
    fn another_windows_change_shows_on_activation_and_when_the_page_opens(cx: &mut TestAppContext) {
        let dir = TempDir::new("background-reread");
        let file = dir.path().join(BACKGROUND_FILE);
        let session = test_session(cx, true);
        let pref = cx.update(|cx| BackgroundPref::follow(&session, dir.path().to_path_buf(), cx));
        managed(&session, cx);
        let (_, cx) = cx.add_window_view(|window, cx| {
            pref.clone().reread_on_activation(&session, window, cx);
            Blank
        });
        let shown = |cx: &gpui::VisualTestContext| {
            session.read_with(cx, |s, _| s.background.unwrap().keep_running)
        };
        let activate = |cx: &mut gpui::VisualTestContext| {
            cx.deactivate_window();
            cx.update(|window, _| window.activate_window());
            cx.run_until_parked();
        };
        activate(cx);
        assert!(shown(cx) && !file.exists(), "reading writes nothing");

        std::fs::write(&file, "off\n").unwrap();
        assert!(shown(cx));
        activate(cx);
        assert!(!shown(cx));

        std::fs::write(&file, "on\n").unwrap();
        session.update(cx, |s, cx| s.open_settings(SettingsPage::Keyboard, cx));
        cx.run_until_parked();
        assert!(!shown(cx), "another page");
        for text in ["on\n", "off\n"] {
            std::fs::write(&file, text).unwrap();
            session.update(cx, |s, cx| s.open_settings(SettingsPage::App, cx));
            cx.run_until_parked();
            assert_eq!(shown(cx), text == "on\n");
        }
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "off\n",
            "never rewritten"
        );

        session.update(cx, |s, cx| {
            s.set_keep_running(true, cx);
            pref.reread(s, cx);
            assert!(
                s.background.unwrap().keep_running,
                "its save is still pending"
            );
        });
        cx.run_until_parked();
        assert_eq!(read_keep_running(dir.path()), (true, None));
        assert!(shown(cx));
    }
}
