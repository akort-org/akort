//! "Run agents without a sandbox", a choice for this Mac in `$STATE_DIR/desktop-worker-trust`.

use std::cell::Cell;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use akort_gpui::session::{DesktopSession, SettingsPage};
use akort_host_fs::desktop_state::DesktopStateProblem;
use gpui::{App, Context, Entity, Window};

use crate::storage::write_private_atomic;

const TRUST_FILE: &str = "desktop-worker-trust";
const MAX_SHOWN_CHARS: usize = 32;

fn read(state_dir: &Path) -> Result<bool, DesktopStateProblem> {
    let text = match std::fs::read_to_string(state_dir.join(TRUST_FILE)) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(DesktopStateProblem::Unreadable {
                file: TRUST_FILE,
                reason: error.to_string(),
            });
        }
    };
    match text.trim() {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(DesktopStateProblem::Unknown {
            file: TRUST_FILE,
            value: other.chars().take(MAX_SHOWN_CHARS).collect(),
        }),
    }
}

/// The saved choice; off for a missing file, and off with a problem for an unusable one.
pub fn load(state_dir: &Path) -> (bool, Option<DesktopStateProblem>) {
    match read(state_dir) {
        Ok(allow) => (allow, None),
        Err(problem) => {
            tracing::warn!(
                code = "desktop_worker_trust_unreadable",
                %problem,
                "agents do not run without a sandbox"
            );
            (false, Some(problem))
        }
    }
}

fn save(state_dir: &Path, allow: bool) -> Result<(), String> {
    let text = if allow { "on" } else { "off" };
    write_private_atomic(&state_dir.join(TRUST_FILE), text.as_bytes())
}

/// Shows the saved choice in Settings and saves what the owner changes there.
#[derive(Clone)]
pub struct LocalTrustPref {
    state_dir: PathBuf,
    /// What the file says as far as we know; the session differs from it only until its change is saved.
    saved: Rc<Cell<bool>>,
}

impl LocalTrustPref {
    /// Saves every change of the session, undoes and shows one that cannot be saved, and reads again when Settings > App opens.
    pub fn follow(session: &Entity<DesktopSession>, state_dir: PathBuf, cx: &mut App) -> Self {
        let pref = Self {
            saved: Rc::new(Cell::new(false)),
            state_dir,
        };
        session.update(cx, |session, cx| pref.show(session, cx));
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

    fn show(&self, session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
        let (allow, problem) = load(&self.state_dir);
        self.saved.set(allow);
        let problem = problem.map(|problem| problem.to_string().into());
        session.show_saved_containment(allow, problem, cx);
    }

    /// Shows what another window saved meanwhile; never writes, and leaves a change that is not saved yet alone.
    fn reread(&self, session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
        let shown = session.worker_containment.map(|c| c.allow_uncontained);
        if shown == Some(self.saved.get()) {
            self.show(session, cx);
        }
    }

    fn save_change(&self, session: &Entity<DesktopSession>, cx: &mut App) {
        let Some(containment) = session.read(cx).worker_containment else {
            return;
        };
        let allow = containment.allow_uncontained;
        if allow == self.saved.get() {
            return;
        }
        match save(&self.state_dir, allow) {
            Ok(()) => {
                self.saved.set(allow);
                session.update(cx, |session, cx| {
                    session.show_saved_containment(allow, None, cx);
                });
            }
            Err(error) => {
                tracing::error!(
                    code = "desktop_worker_trust_not_saved",
                    %error,
                    "the choice about agents without a sandbox is unchanged"
                );
                session.update(cx, |session, cx| {
                    session.containment_not_saved(self.saved.get(), &error, cx);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests;
