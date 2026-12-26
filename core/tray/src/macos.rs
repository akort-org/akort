//! The icon as an NSStatusItem. AppKit runs here on the main thread; only wakeups come from other threads.

#[allow(unsafe_code)]
mod delegate;
#[allow(unsafe_code)]
mod icon;
mod lifecycle;

use std::panic::{AssertUnwindSafe, catch_unwind};

use objc2::MainThreadMarker;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_core_graphics::CGSessionCopyCurrentDictionary;
use objc2_foundation::{NSActivityOptions, NSProcessInfo, ns_string};

use self::delegate::Delegate;
use crate::TrayState;
use crate::session::Session;

/// Returns after the worker has ended, or at once when there can be no icon. During a logout the process ends in here.
pub(crate) fn run(session: Session) {
    autoreleasepool(|_| serve(session));
}

fn serve(session: Session) {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::warn!(
            code = "tray_not_main_thread",
            "AppKit needs the main thread, so no menu bar icon"
        );
        return session.set_state(TrayState::Unavailable);
    };
    // Without a window server NSApplication ends the process.
    if CGSessionCopyCurrentDictionary().is_none() {
        tracing::warn!(
            code = "tray_no_window_server",
            "no graphical session, so no menu bar icon"
        );
        return session.set_state(TrayState::Unavailable);
    }
    let _awake = Activity::begin();
    let app = NSApplication::sharedApplication(mtm);
    if !app.setActivationPolicy(NSApplicationActivationPolicy::Accessory) {
        tracing::warn!(
            code = "tray_activation_policy_refused",
            "Akort may show an icon in the Dock"
        );
    }
    // AppKit holds the delegate weakly: this binding keeps it alive.
    let delegate = Delegate::new(mtm, session);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    match delegate.relay() {
        Ok(relay) => {
            while !delegate.has_left() {
                app.run();
            }
            // The relay's reference to the delegate must not be the last one: AppKit objects die on this thread.
            if relay.join().is_err() {
                tracing::warn!(
                    code = "tray_relay_panicked",
                    "the menu bar icon's relay failed"
                );
            }
        }
        Err(error) => {
            tracing::warn!(code = "tray_relay_failed", %error, "running without a menu bar icon");
            delegate.set_state(TrayState::Unavailable);
        }
    }
    app.setDelegate(None);
}

/// Unwinding into Objective-C frames is not allowed; `fallback` stands in for the result of a panic.
fn guarded<T>(callback: &'static str, fallback: T, body: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(body)).unwrap_or_else(|_| {
        tracing::error!(
            code = "tray_callback_panicked",
            callback,
            "a menu bar icon callback failed"
        );
        fallback
    })
}

/// Keeps App Nap away from the daemon in this process; the idle Mac may still sleep.
struct Activity {
    info: Retained<NSProcessInfo>,
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl Activity {
    fn begin() -> Self {
        let info = NSProcessInfo::processInfo();
        let token = info.beginActivityWithOptions_reason(
            NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
            ns_string!("Akort runs agents in the background"),
        );
        Self { info, token }
    }
}

impl Drop for Activity {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: the token is what beginActivity of the same object returned, and it is ended once.
        unsafe { self.info.endActivity(&self.token) };
    }
}
