//! Whether this window still runs the version its host runs; an update replaces both, but an open window stays old.

use std::cell::RefCell;
use std::cmp::Ordering;

use gpui::Context;
use semver::Version;

use super::{BackgroundHost, BackgroundMode, DesktopSession};

pub(super) struct AppVersion {
    text: &'static str,
    /// The host version last warned about, because the notice is worked out on every frame.
    warned: RefCell<Option<String>>,
}

impl AppVersion {
    /// How this window compares with the host; `None` when a version cannot be parsed, which is logged once per host version.
    fn cmp_host(&self, host: &str) -> Option<Ordering> {
        let error = match (Version::parse(self.text), Version::parse(host)) {
            (Ok(app), Ok(host)) => return Some(app.cmp_precedence(&host)),
            (Err(error), _) | (_, Err(error)) => error,
        };
        if self.is_first_failure(host) {
            tracing::warn!(
                code = "app_version_not_comparable",
                app = self.text,
                host,
                %error,
                "cannot tell whether this window or its host is newer"
            );
        }
        None
    }

    fn is_first_failure(&self, host: &str) -> bool {
        let mut warned = self.warned.borrow_mut();
        let is_first = warned.as_deref() != Some(host);
        if is_first {
            *warned = Some(host.to_owned());
        }
        is_first
    }
}

fn neutral_text(app: &str, host: &str) -> String {
    format!(
        "This window is version {app}, the host is version {host}. This window and the host have different versions. Update both to the same one."
    )
}

fn notice(app: &AppVersion, host: &str, background: BackgroundMode) -> Option<String> {
    if host.is_empty() || host == app.text {
        return None;
    }
    let tray = match background.host {
        BackgroundHost::Unknown => return None,
        BackgroundHost::Managed { tray } => Some(tray),
        BackgroundHost::External => None,
    };
    let order = app.cmp_host(host);
    match (order, tray) {
        (Some(Ordering::Equal), _) => None,
        (None, _) | (_, None) => Some(neutral_text(app.text, host)),
        (Some(Ordering::Greater), Some(tray)) => Some(format!(
            "Akort {} is open, but its host still runs {host}. To finish the update, {}",
            app.text,
            tray.new_host_steps()
        )),
        (Some(Ordering::Less), Some(_)) => {
            let stops = if background.outlives_window() {
                ""
            } else {
                " This stops running agents."
            };
            Some(format!(
                "Akort was updated to {host}. Close all Akort windows and open Akort again to use it.{stops}"
            ))
        }
    }
}

impl DesktopSession {
    /// The version of this process, set only next to a local host.
    pub fn set_app_version(&mut self, version: &'static str, cx: &mut Context<Self>) {
        if self.app_version.as_ref().map(|app| app.text) != Some(version) {
            self.app_version = Some(AppVersion {
                text: version,
                warned: RefCell::default(),
            });
            cx.notify();
        }
    }

    /// What to say while the host reports another version than this window's; `None` while they agree or one is unknown.
    pub fn version_notice(&self) -> Option<String> {
        let app = self.app_version.as_ref()?;
        let host = self.update_status()?.current_version.trim();
        notice(app, host, self.background?)
    }
}

#[cfg(test)]
mod tests;
