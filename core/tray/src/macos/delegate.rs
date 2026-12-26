use std::cell::{Cell, RefCell};
use std::thread::JoinHandle;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationDelegate, NSApplicationTerminateReply, NSEvent,
    NSEventModifierFlags, NSEventType, NSMenuItem,
};
use objc2_foundation::{
    NSArray, NSDefaultRunLoopMode, NSNotification, NSObject, NSObjectNSThreadPerformAdditions,
    NSPoint, NSRunLoopCommonModes, NSRunLoopMode,
};

use super::guarded;
use super::icon::StatusIcon;
use super::lifecycle::{End, Phase, Terminate};
use crate::TrayState;
use crate::menu::ItemId;
use crate::session::{Session, Wake};

#[derive(Clone, Default)]
enum Slot {
    #[default]
    Empty,
    Shown(StatusIcon),
    /// Closed for good; `settle:` removes it once no menu is tracking.
    Leaving(StatusIcon),
}

pub(super) struct Ivars {
    session: Session,
    phase: Cell<Phase>,
    /// Never borrowed across a call into AppKit, which may call back.
    slot: RefCell<Slot>,
    left: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and the class has no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AkortTrayDelegate"]
    #[ivars = Ivars]
    pub(super) struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl NSApplicationDelegate for Delegate {
        /// `run` may forget a `stop:` from before this point, so it is repeated.
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _: &NSNotification) {
            if self.has_left() {
                guarded("applicationDidFinishLaunching", (), || self.leave());
            }
        }

        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _: &NSApplication) -> NSApplicationTerminateReply {
            let (phase, answer) = self.ivars().phase.get().terminate();
            self.ivars().phase.set(phase);
            match answer {
                Terminate::Now => NSApplicationTerminateReply::TerminateNow,
                Terminate::Later { ask_worker } => {
                    if ask_worker {
                        guarded("applicationShouldTerminate", (), || {
                            tracing::info!("macOS asks Akort to quit");
                            self.ivars().session.clicks.item(ItemId::Quit, None);
                        });
                    }
                    NSApplicationTerminateReply::TerminateLater
                }
            }
        }
    }

    impl Delegate {
        #[unsafe(method(clicked:))]
        fn clicked(&self, row: &NSMenuItem) {
            guarded("clicked", (), || {
                let id = i32::try_from(row.tag()).ok().and_then(ItemId::from_raw);
                if let Some(id) = id {
                    self.ivars().session.clicks.item(id, None);
                }
            });
        }

        #[unsafe(method(viewChanged))]
        fn view_changed(&self) {
            guarded("viewChanged", (), || self.follow_view());
        }

        #[unsafe(method(workerEnded))]
        fn worker_ended(&self) {
            let (phase, end) = self.ivars().phase.get().worker_ended();
            self.ivars().phase.set(phase);
            match end {
                End::Leave => {
                    guarded("workerEnded", (), || self.retire());
                    self.settle_later();
                }
                End::Reply => {
                    NSApplication::sharedApplication(self.mtm())
                        .replyToApplicationShouldTerminate(true);
                }
            }
        }

        /// Runs only in the default mode, so never inside a menu's tracking loop.
        #[unsafe(method(settle))]
        fn settle(&self) {
            guarded("settle", (), || self.remove_leaving());
            if self.ivars().phase.get() == Phase::Ended {
                guarded("settle", (), || self.leave());
            } else {
                guarded("settle", (), || self.follow_view());
            }
        }
    }
);

impl Delegate {
    pub(super) fn new(mtm: MainThreadMarker, session: Session) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            session,
            phase: Cell::default(),
            slot: RefCell::default(),
            left: Cell::new(false),
        });
        // SAFETY: NSObject's init has this signature.
        unsafe { msg_send![super(this), init] }
    }

    /// Forwards the session's wakeups to this thread, also while a menu is open or AppKit waits for the reply to a logout.
    pub(super) fn relay(&self) -> std::io::Result<JoinHandle<()>> {
        let remote = Remote(self.retain());
        self.ivars().session.relay(move |wake| remote.wake(wake))
    }

    pub(super) fn set_state(&self, state: TrayState) {
        self.ivars().session.set_state(state);
    }

    /// Whether `run` was told to return.
    pub(super) fn has_left(&self) -> bool {
        self.ivars().left.get()
    }

    fn follow_view(&self) {
        let view = self.ivars().session.clicks.view();
        let wanted = view.visible && self.ivars().phase.get() != Phase::Ended;
        let slot = self.ivars().slot.borrow().clone();
        match slot {
            Slot::Empty if wanted => match StatusIcon::new(self.mtm(), &view, self) {
                Some(icon) => {
                    self.ivars().slot.replace(Slot::Shown(icon));
                    self.set_state(TrayState::Visible);
                }
                None => self.set_state(TrayState::Unavailable),
            },
            Slot::Empty => self.set_state(TrayState::Hidden),
            Slot::Shown(icon) if wanted => icon.refresh(self.mtm(), &view),
            Slot::Shown(_) => {
                self.retire();
                self.settle_later();
            }
            Slot::Leaving(_) => {}
        }
    }

    fn retire(&self) {
        let slot = self.ivars().slot.borrow().clone();
        if let Slot::Shown(icon) = slot {
            self.ivars().slot.replace(Slot::Leaving(icon.clone()));
            icon.retire(self.mtm());
        }
    }

    fn remove_leaving(&self) {
        let slot = self.ivars().slot.borrow().clone();
        if let Slot::Leaving(icon) = slot {
            self.ivars().slot.replace(Slot::Empty);
            icon.remove();
            self.set_state(TrayState::Hidden);
        }
    }

    fn settle_later(&self) {
        // SAFETY: a Foundation constant.
        let mode = unsafe { NSDefaultRunLoopMode };
        self.perform(sel!(settle), mode);
    }

    /// `stop:` takes effect only after the next event, so one is posted.
    fn leave(&self) {
        self.ivars().left.set(true);
        let app = NSApplication::sharedApplication(self.mtm());
        app.stop(None);
        let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined,
            NSPoint::new(0.0, 0.0),
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            0,
            0,
            0,
        );
        match event {
            Some(event) => app.postEvent_atStart(&event, true),
            None => tracing::warn!(
                code = "tray_stop_event_failed",
                "Akort ends only after the next system event"
            ),
        }
    }

    /// Calls a method of this class without arguments on the main thread, later. Callable from every thread.
    fn perform(&self, method: Sel, mode: &NSRunLoopMode) {
        let modes = NSArray::from_slice(&[mode]);
        // SAFETY: only this file calls it, with methods of this class that take no argument.
        unsafe {
            self.performSelectorOnMainThread_withObject_waitUntilDone_modes(
                method,
                None,
                false,
                Some(&modes),
            );
        }
    }
}

/// The relay thread's reference to the delegate.
struct Remote(Retained<Delegate>);

// SAFETY: the relay thread only calls `perform`, which is thread-safe and touches no ivars, and `serve`
// joins that thread while it still holds the delegate, so the delegate is never deallocated there.
unsafe impl Send for Remote {}

impl Remote {
    fn wake(&self, wake: Wake) {
        // SAFETY: a Foundation constant.
        let modes = unsafe { NSRunLoopCommonModes };
        autoreleasepool(|_| match wake {
            Wake::View => self.0.perform(sel!(viewChanged), modes),
            Wake::Stop => self.0.perform(sel!(workerEnded), modes),
        });
    }
}
