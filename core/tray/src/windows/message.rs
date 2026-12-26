//! What the window's messages and the texts of the system mean. Only `taskbar_created` calls the system.

use std::io;

use windows_sys::Win32::Foundation::{LPARAM, WPARAM};
use windows_sys::Win32::UI::Shell::{NIN_SELECT, NINF_KEY};
use windows_sys::Win32::UI::WindowsAndMessaging::{RegisterWindowMessageW, WM_APP, WM_CONTEXTMENU};
use windows_sys::w;

use crate::menu::ItemId;

/// The shell reports what happened to the icon.
pub(super) const ICON: u32 = WM_APP + 1;
/// The view changed.
pub(super) const VIEW: u32 = WM_APP + 2;
/// The tray must leave.
pub(super) const STOP: u32 = WM_APP + 3;

pub(super) const ICON_ID: u16 = 1;

/// `szTip` without its terminator.
const TIP_UNITS: usize = 127;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IconEvent {
    Open,
    Menu { x: i32, y: i32 },
}

const KEY_SELECT: u32 = NIN_SELECT | NINF_KEY;

/// Decodes an [`ICON`] message of `NOTIFYICON_VERSION_4`; `None` for mouse moves, balloons and other icons.
pub(super) fn icon_event(wparam: WPARAM, lparam: LPARAM) -> Option<IconEvent> {
    if high(lparam as usize) != ICON_ID {
        return None;
    }
    match u32::from(low(lparam as usize)) {
        NIN_SELECT | KEY_SELECT => Some(IconEvent::Open),
        // Monitors left of or above the primary one have negative coordinates.
        WM_CONTEXTMENU => Some(IconEvent::Menu {
            x: i32::from(low(wparam) as i16),
            y: i32::from(high(wparam) as i16),
        }),
        _ => None,
    }
}

/// Decodes a WM_COMMAND; `None` unless it comes from the menu.
pub(super) fn menu_item(wparam: WPARAM, lparam: LPARAM) -> Option<ItemId> {
    if lparam != 0 || high(wparam) != 0 {
        return None;
    }
    ItemId::from_raw(i32::from(low(wparam)))
}

fn low(value: usize) -> u16 {
    value as u16
}

fn high(value: usize) -> u16 {
    (value >> 16) as u16
}

/// A menu label: `&` would underline the next letter, a control character would split the line.
pub(super) fn label(text: &str) -> Vec<u16> {
    let plain = text.replace(char::is_control, " ").replace('&', "&&");
    plain.encode_utf16().chain([0]).collect()
}

/// As much of `text` as a tooltip holds, never half a surrogate pair.
pub(super) fn tip(text: &str) -> [u16; TIP_UNITS + 1] {
    let mut tip = [0; TIP_UNITS + 1];
    let mut used = 0;
    for character in text.chars() {
        let end = used + character.len_utf16();
        if end > TIP_UNITS {
            break;
        }
        character.encode_utf16(&mut tip[used..end]);
        used = end;
    }
    tip
}

/// The message Explorer broadcasts once it has a new, empty taskbar.
#[allow(unsafe_code)]
pub(super) fn taskbar_created() -> io::Result<u32> {
    // SAFETY: the name is a terminated static string.
    match unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) } {
        0 => Err(io::Error::last_os_error()),
        message => Ok(message),
    }
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::UI::WindowsAndMessaging::{WM_LBUTTONUP, WM_MOUSEMOVE};

    use super::*;

    fn pack(low: u16, high: u16) -> usize {
        usize::from(high) << 16 | usize::from(low)
    }

    fn event(event: u32, id: u16, at: (i16, i16)) -> Option<IconEvent> {
        icon_event(
            pack(at.0 as u16, at.1 as u16),
            pack(event as u16, id) as isize,
        )
    }

    #[test]
    fn mouse_and_keyboard_select_the_icon() {
        assert_eq!(event(NIN_SELECT, ICON_ID, (5, 5)), Some(IconEvent::Open));
        assert_eq!(event(KEY_SELECT, ICON_ID, (5, 5)), Some(IconEvent::Open));
        for ignored in [WM_LBUTTONUP, WM_MOUSEMOVE] {
            assert_eq!(event(ignored, ICON_ID, (5, 5)), None);
        }
        assert_eq!(event(NIN_SELECT, ICON_ID + 1, (5, 5)), None);
    }

    #[test]
    fn the_menu_position_is_signed() {
        for (x, y) in [(1900, 1060), (-1920, 20), (300, -1), (i16::MIN, i16::MAX)] {
            let expected = IconEvent::Menu {
                x: i32::from(x),
                y: i32::from(y),
            };
            assert_eq!(event(WM_CONTEXTMENU, ICON_ID, (x, y)), Some(expected));
        }
    }

    #[test]
    fn only_the_menu_sends_menu_items() {
        for id in ItemId::ALL {
            assert_eq!(menu_item(id.raw() as usize, 0), Some(id));
            assert_eq!(menu_item(id.raw() as usize, 1), None);
            assert_eq!(menu_item(pack(id.raw() as u16, 1), 0), None);
        }
        assert_eq!(menu_item(0, 0), None);
        assert_eq!(menu_item(99, 0), None);
    }

    #[test]
    fn a_label_shows_its_text_literally() {
        let text = |label: Vec<u16>| String::from_utf16(&label).unwrap();
        assert_eq!(text(label("R&D && more")), "R&&D &&&& more\0");
        assert_eq!(text(label("a\tb\nc\0d")), "a b c d\0");
        assert_eq!(text(label("Akort · Stopping…")), "Akort · Stopping…\0");
    }

    #[test]
    fn a_tooltip_is_cut_between_characters() {
        let text = |tip: [u16; 128]| {
            let end = tip.iter().position(|unit| *unit == 0).unwrap();
            assert!(tip[end..].iter().all(|unit| *unit == 0));
            String::from_utf16(&tip[..end]).unwrap()
        };
        assert_eq!(text(tip("")), "");
        assert_eq!(text(tip("Akort · Running")), "Akort · Running");
        assert_eq!(text(tip(&"é".repeat(127))), "é".repeat(127));
        assert_eq!(text(tip(&"é".repeat(128))), "é".repeat(127));
        let fits = format!("{}😀", "a".repeat(125));
        assert_eq!(text(tip(&format!("{fits}b"))), fits);
        assert_eq!(
            text(tip(&format!("{}😀b", "a".repeat(126)))),
            "a".repeat(126)
        );
    }
}
