//! Not implemented yet: warns and leaves the worker without an icon.

use crate::TrayState;
use crate::session::Session;

pub(crate) fn run(session: Session) {
    tracing::warn!(
        code = "tray_not_implemented",
        "Akort has no menu bar icon on macOS yet"
    );
    session.set_state(TrayState::Unavailable);
}

/// Never called: proves that the manifest enables what the backend needs, and keeps the shared parts in use.
#[allow(dead_code, unsafe_code)]
fn contract(session: Session) {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
    use objc2::{
        AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
    };
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
        NSApplicationTerminateReply, NSEvent, NSEventModifierFlags, NSEventType, NSImage, NSMenu,
        NSMenuItem, NSStatusBar, NSVariableStatusItemLength,
    };
    use objc2_core_graphics::CGSessionCopyCurrentDictionary;
    use objc2_foundation::{
        NSActivityOptions, NSArray, NSData, NSObject, NSObjectNSThreadPerformAdditions, NSPoint,
        NSProcessInfo, NSRunLoopCommonModes, NSSize, ns_string,
    };

    use crate::{icon, menu, session::Wake};

    struct Ivars(Session);

    define_class!(
        // SAFETY: NSObject has no subclassing requirements, and the class has no Drop.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "AkortTrayContract"]
        #[ivars = Ivars]
        struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}

        unsafe impl NSApplicationDelegate for Delegate {
            #[unsafe(method(applicationShouldTerminate:))]
            fn should_terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
                self.ivars().0.clicks.item(menu::ItemId::Quit, None);
                NSApplicationTerminateReply::TerminateLater
            }
        }

        impl Delegate {
            #[unsafe(method(clicked:))]
            fn clicked(&self, item: &NSMenuItem) {
                if let Some(id) = menu::ItemId::from_raw(item.tag() as i32) {
                    self.ivars().0.clicks.item(id, None);
                }
            }
        }
    );

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let _ = CGSessionCopyCurrentDictionary().is_some();
    let info = NSProcessInfo::processInfo();
    let activity = info.beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
        ns_string!("tray"),
    );
    let _ = session.relay(|wake| match wake {
        Wake::View | Wake::Stop => {}
    });
    let view = session.clicks.view();

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let delegate: Retained<Delegate> = {
        let this = Delegate::alloc(mtm).set_ivars(Ivars(session));
        // SAFETY: NSObject's init has this signature.
        unsafe { msg_send![super(this), init] }
    };
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

    let bar = NSStatusBar::systemStatusBar();
    let item = bar.statusItemWithLength(NSVariableStatusItemLength);
    let (_, png) = icon::png_for(44);
    let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(png));
    if let (Some(button), Some(image)) = (item.button(mtm), image) {
        image.setSize(NSSize::new(22.0, 22.0));
        button.setImage(Some(&image));
        button.setToolTip(Some(ns_string!("Akort")));
    }
    let native = NSMenu::new(mtm);
    native.setAutoenablesItems(false);
    for entry in menu::items(&view) {
        let row = match entry.kind {
            menu::ItemKind::Separator => NSMenuItem::separatorItem(mtm),
            menu::ItemKind::Text { enabled, .. } => {
                let row = NSMenuItem::new(mtm);
                row.setTitle(ns_string!("label"));
                row.setEnabled(enabled);
                row.setTag(entry.id.raw() as isize);
                let target: &AnyObject = &delegate;
                // SAFETY: `clicked:` exists on the delegate and takes the sender.
                unsafe {
                    row.setTarget(Some(target));
                    row.setAction(Some(sel!(clicked:)));
                }
                row
            }
        };
        native.addItem(&row);
    }
    item.setMenu(Some(&native));

    // SAFETY: the selector exists and takes one object; the mode is a Foundation constant.
    unsafe {
        let modes = NSArray::from_slice(&[NSRunLoopCommonModes]);
        delegate.performSelectorOnMainThread_withObject_waitUntilDone_modes(
            sel!(clicked:),
            None,
            false,
            Some(&modes),
        );
    }
    native.cancelTracking();
    bar.removeStatusItem(&item);
    // SAFETY: `activity` is what beginActivity returned.
    unsafe { info.endActivity(&activity) };
    app.stop(None);
    let wake = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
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
    if let Some(wake) = wake {
        app.postEvent_atStart(&wake, true);
    }
    app.replyToApplicationShouldTerminate(true);
    app.run();
}
