use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, MainThreadMarker, sel};
use objc2_app_kit::{
    NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{NSData, NSSize, NSString, ns_string};

use crate::menu::{self, APP_NAME, ItemKind, MenuItem};
use crate::{TrayView, icon};

/// The bitmap has twice the points, for Retina displays.
const POINTS: f64 = 22.0;
const PIXELS: u32 = 44;

/// The icon in the menu bar with its menu; a clone is the same icon.
#[derive(Clone)]
pub(super) struct StatusIcon {
    item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    rows: Vec<Retained<NSMenuItem>>,
}

impl StatusIcon {
    /// `None` when the menu bar gives no button. `target` has the method `clicked:` and outlives the icon.
    pub(super) fn new(mtm: MainThreadMarker, view: &TrayView, target: &AnyObject) -> Option<Self> {
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(NSVariableStatusItemLength);
        let Some(button) = item.button(mtm) else {
            tracing::warn!(
                code = "tray_no_button",
                "the menu bar has no place for the icon"
            );
            bar.removeStatusItem(&item);
            return None;
        };
        if let Some(image) = image() {
            button.setImage(Some(&image));
        } else {
            tracing::warn!(
                code = "tray_icon_unreadable",
                "the menu bar shows the name instead of the icon"
            );
            button.setTitle(ns_string!(APP_NAME));
        }
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        let rows = menu::items(view).map(|entry| row(mtm, &entry, target));
        for row in &rows {
            menu.addItem(row);
        }
        item.setMenu(Some(&menu));
        let icon = Self {
            item,
            menu,
            rows: rows.into(),
        };
        icon.refresh(mtm, view);
        Some(icon)
    }

    /// Changes the rows in place, so that an open menu follows too.
    pub(super) fn refresh(&self, mtm: MainThreadMarker, view: &TrayView) {
        for (row, entry) in self.rows.iter().zip(menu::items(view)) {
            if let ItemKind::Text { label, enabled } = entry.kind {
                row.setTitle(&NSString::from_str(&label));
                row.setEnabled(enabled);
            }
        }
        if let Some(button) = self.item.button(mtm) {
            let status = Some(view.status.as_str()).filter(|status| !status.is_empty());
            let tip = NSString::from_str(status.unwrap_or(APP_NAME));
            button.setToolTip(Some(&tip));
        }
    }

    /// Closes the menu and keeps it closed until `remove`.
    pub(super) fn retire(&self, mtm: MainThreadMarker) {
        if let Some(button) = self.item.button(mtm) {
            button.setEnabled(false);
        }
        self.menu.cancelTracking();
    }

    pub(super) fn remove(self) {
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

fn image() -> Option<Retained<NSImage>> {
    let (_, png) = icon::png_for(PIXELS);
    let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(png))?;
    image.setSize(NSSize::new(POINTS, POINTS));
    image.setAccessibilityDescription(Some(ns_string!(APP_NAME)));
    Some(image)
}

fn row(mtm: MainThreadMarker, entry: &MenuItem, target: &AnyObject) -> Retained<NSMenuItem> {
    if entry.kind == ItemKind::Separator {
        return NSMenuItem::separatorItem(mtm);
    }
    let row = NSMenuItem::new(mtm);
    row.setTag(entry.id.raw() as isize);
    // SAFETY: the caller's target implements `clicked:`, which takes the sending menu item.
    unsafe {
        row.setTarget(Some(target));
        row.setAction(Some(sel!(clicked:)));
    }
    row
}
