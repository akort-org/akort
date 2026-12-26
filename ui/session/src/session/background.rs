//! Whether Akort outlives its last window, and who runs the akortd that decides it.

use gpui::Context;

use super::DesktopSession;

/// What akortd says about its tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrayIcon {
    /// Not reported yet.
    #[default]
    Pending,
    Visible,
    Unavailable,
}

/// Who runs the akortd behind this window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackgroundHost {
    #[default]
    Unknown,
    /// A desktop started it, so closing the last window may end it.
    Managed { tray: TrayIcon },
    /// Started outside the app; closing windows never ends it.
    External,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundMode {
    pub keep_running: bool,
    pub host: BackgroundHost,
}

impl BackgroundMode {
    pub fn new(keep_running: bool) -> Self {
        Self {
            keep_running,
            host: BackgroundHost::Unknown,
        }
    }

    /// Only an akortd known to follow the preference; until then a change could be saved for another one.
    pub fn is_editable(&self) -> bool {
        matches!(self.host, BackgroundHost::Managed { .. })
    }

    /// What really happens when the last window closes, whatever the preference says.
    pub fn outlives_window(&self) -> bool {
        self.keep_running || self.host == BackgroundHost::External
    }
}

impl DesktopSession {
    /// Changes nothing unless akortd is known to follow the preference.
    pub fn set_keep_running(&mut self, keep_running: bool, cx: &mut Context<Self>) {
        let Some(background) = self.background.as_mut().filter(|b| b.is_editable()) else {
            return;
        };
        if background.keep_running != keep_running {
            background.keep_running = keep_running;
            cx.notify();
        }
    }

    pub fn set_background_host(&mut self, host: BackgroundHost, cx: &mut Context<Self>) {
        let Some(background) = self.background.as_mut() else {
            return;
        };
        if background.host != host {
            background.host = host;
            cx.notify();
        }
    }

    /// Shows what is saved, whoever runs akortd.
    pub fn show_saved_keep_running(&mut self, saved: bool, cx: &mut Context<Self>) {
        let Some(background) = self.background.as_mut() else {
            return;
        };
        if background.keep_running != saved {
            background.keep_running = saved;
            cx.notify();
        }
    }

    /// Returns the switch to what is really saved and says why.
    pub fn keep_running_not_saved(&mut self, saved: bool, error: &str, cx: &mut Context<Self>) {
        self.show_saved_keep_running(saved, cx);
        self.push_error_toast(
            "Could not save Keep running in background",
            Some(error.to_owned().into()),
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_external_akortd_outlives_the_window_whatever_is_saved() {
        let mut mode = BackgroundMode::new(false);
        assert!(!mode.outlives_window());
        assert!(!mode.is_editable(), "nobody said yet whose akortd it is");
        mode.host = BackgroundHost::External;
        assert!(mode.outlives_window());
        assert!(!mode.is_editable());
    }
}
