//! Thread context menu and inline rename for sidebar rows, driven by mouse and keyboard.

use std::collections::HashMap;

use gpui::{
    Anchor, AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable as _, FontWeight,
    Global, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Subscription, Window, anchored, deferred, div, point, px,
};

use super::rows::MissionRow;
use super::{col, hrow};
use crate::views::shell::{ShellUiState, ThreadMenu};
use akort_ui_kit::components;
use akort_ui_kit::text_input::{
    TextInput, TextInputConfig, TextInputEvent, input_for, prune_text_inputs,
};
use akort_ui_kit::theme::{self, radius};
use akort_ui_session::session::{DesktopSession, MenuAnchor};

const RENAME_INPUT_PREFIX: &str = "rail-thread-rename-";
const MENU_W: f32 = 220.0;
const MENU_ITEM_COUNT: usize = 2;

struct ActiveRename {
    thread_id: String,
    original_title: String,
    input: Entity<TextInput>,
    _submit: Subscription,
}

#[derive(Default)]
struct ThreadMenuUi {
    row_focuses: HashMap<String, FocusHandle>,
    menu_focus: Option<FocusHandle>,
    selected_index: usize,
    renaming: Option<ActiveRename>,
}

impl Global for ThreadMenuUi {}

pub(super) fn row_focus(key: &str, cx: &mut App) -> FocusHandle {
    let ui = cx.default_global::<ThreadMenuUi>();
    if let Some(handle) = ui.row_focuses.get(key) {
        return handle.clone();
    }
    let handle = cx.focus_handle();
    cx.default_global::<ThreadMenuUi>()
        .row_focuses
        .insert(key.to_owned(), handle.clone());
    handle
}

fn menu_focus(cx: &mut App) -> FocusHandle {
    if let Some(handle) = cx
        .try_global::<ThreadMenuUi>()
        .and_then(|ui| ui.menu_focus.clone())
    {
        return handle;
    }
    let handle = cx.focus_handle();
    cx.default_global::<ThreadMenuUi>().menu_focus = Some(handle.clone());
    handle
}

pub(crate) fn is_row_focused(focused: Option<&FocusHandle>, cx: &App) -> bool {
    let Some(focused) = focused else {
        return false;
    };
    cx.try_global::<ThreadMenuUi>()
        .is_some_and(|ui| ui.row_focuses.values().any(|handle| handle == focused))
}

pub(crate) fn renaming_thread_id(cx: &App) -> Option<String> {
    cx.try_global::<ThreadMenuUi>()
        .and_then(|ui| ui.renaming.as_ref().map(|r| r.thread_id.clone()))
}

pub(crate) fn selected_menu_index(cx: &App) -> usize {
    cx.try_global::<ThreadMenuUi>()
        .map_or(0, |ui| ui.selected_index)
}

pub(super) fn renaming_input(thread_id: &str, cx: &App) -> Option<Entity<TextInput>> {
    cx.try_global::<ThreadMenuUi>()
        .and_then(|ui| ui.renaming.as_ref())
        .filter(|r| r.thread_id == thread_id)
        .map(|r| r.input.clone())
}

pub(super) fn open_menu(
    thread_id: String,
    anchor: MenuAnchor,
    shell_ui: &Entity<ShellUiState>,
    window: &mut Window,
    cx: &mut App,
) {
    let focus = menu_focus(cx);
    cx.default_global::<ThreadMenuUi>().selected_index = 0;
    shell_ui.update(cx, |ui, cx| {
        ui.pause_menu_open = false;
        ui.thread_menu = Some(ThreadMenu { thread_id, anchor });
        cx.notify();
    });
    window.focus(&focus, cx);
}

pub(super) fn close_menu(
    shell_ui: &Entity<ShellUiState>,
    restore_focus_for: Option<&str>,
    window: &mut Window,
    cx: &mut App,
) {
    shell_ui.update(cx, |ui, cx| {
        ui.thread_menu = None;
        cx.notify();
    });
    if let Some(thread_id) = restore_focus_for {
        let handle = row_focus(thread_id, cx);
        window.focus(&handle, cx);
    }
}

pub(super) fn start_rename(
    thread_id: String,
    current_title: String,
    bump: f32,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) {
    close_rename(cx);
    let mut config = TextInputConfig::single_line("Thread title");
    config.font_size = theme::size::NODE_TITLE + bump;
    let key = format!("{RENAME_INPUT_PREFIX}{thread_id}");
    let input = input_for(&key, config, cx);
    input.update(cx, |input, cx| input.sync_external(&current_title, cx));
    let submit = cx.subscribe(&input, |session, _, event: &TextInputEvent, cx| {
        if *event == TextInputEvent::Submit {
            save_rename(session, cx);
        }
    });
    let focus = input.focus_handle(cx);
    cx.default_global::<ThreadMenuUi>().renaming = Some(ActiveRename {
        thread_id,
        original_title: current_title,
        input,
        _submit: submit,
    });
    window.focus(&focus, cx);
    cx.notify();
}

pub(super) fn save_rename(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let Some(active) = cx.default_global::<ThreadMenuUi>().renaming.take() else {
        return;
    };
    let next = active.input.read(cx).text().trim().to_owned();
    prune_text_inputs(RENAME_INPUT_PREFIX, None, cx);
    if next != active.original_title.trim() {
        session.rename_mission(active.thread_id, next, cx);
    }
    cx.notify();
}

pub(super) fn cancel_rename(window: &mut Window, cx: &mut Context<DesktopSession>) {
    let thread_id = cx
        .default_global::<ThreadMenuUi>()
        .renaming
        .take()
        .map(|r| r.thread_id);
    prune_text_inputs(RENAME_INPUT_PREFIX, None, cx);
    if let Some(id) = thread_id {
        let handle = row_focus(&id, cx);
        window.focus(&handle, cx);
    }
    cx.notify();
}

pub(crate) fn cancel_rename_if_active(
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) -> bool {
    if renaming_thread_id(cx).is_none() {
        return false;
    }
    cancel_rename(window, cx);
    true
}

fn close_rename(cx: &mut App) {
    if cx
        .default_global::<ThreadMenuUi>()
        .renaming
        .take()
        .is_some()
    {
        prune_text_inputs(RENAME_INPUT_PREFIX, None, cx);
    }
}

/// The thread a menu was opened for, as its items need it.
struct MenuThread<'a> {
    id: &'a str,
    title: &'a str,
    archived: bool,
    revision: u64,
    archive_disabled: bool,
}

fn activate_menu_item(
    index: usize,
    thread: &MenuThread<'_>,
    bump: f32,
    shell_ui: &Entity<ShellUiState>,
    session: &mut DesktopSession,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) {
    match index {
        0 => {
            close_menu(shell_ui, None, window, cx);
            start_rename(
                thread.id.to_owned(),
                thread.title.to_owned(),
                bump,
                window,
                cx,
            );
        }
        1 if thread.archived => {
            close_menu(shell_ui, Some(thread.id), window, cx);
            session.restore_mission(thread.id.to_owned(), thread.revision, cx);
        }
        1 if thread.archive_disabled => {}
        1 => {
            close_menu(shell_ui, None, window, cx);
            session.archive_mission(thread.id.to_owned(), thread.revision, cx);
        }
        _ => {}
    }
}

pub(super) fn render_thread_menu(
    menu: &ThreadMenu,
    row: &MissionRow,
    selected: usize,
    shell_ui: &Entity<ShellUiState>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let thread_id = menu.thread_id.clone();
    let title = row.title.to_string();
    let archived = row.archived;
    let revision = row.revision;
    let archive_disabled = !archived && row.status.has_open_agents();
    let (anchor_x, anchor_y) = menu.anchor.as_tuple();
    let focus = menu_focus(cx);

    let rename_row = menu_item_row(
        "rail-thread-menu-rename",
        "pencil",
        "Rename",
        None,
        selected == 0,
        false,
        bump,
    )
    .on_click(cx.listener({
        let thread_id = thread_id.clone();
        let title = title.clone();
        let shell_ui = shell_ui.clone();
        move |_, _: &ClickEvent, window, cx| {
            cx.stop_propagation();
            close_menu(&shell_ui, None, window, cx);
            start_rename(thread_id.clone(), title.clone(), bump, window, cx);
        }
    }));

    let second_row = if archived {
        menu_item_row(
            "rail-thread-menu-restore",
            "rotate-ccw",
            "Restore",
            None,
            selected == 1,
            false,
            bump,
        )
        .on_click(cx.listener({
            let thread_id = thread_id.clone();
            let shell_ui = shell_ui.clone();
            move |session, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                close_menu(&shell_ui, Some(&thread_id), window, cx);
                session.restore_mission(thread_id.clone(), revision, cx);
            }
        }))
    } else if archive_disabled {
        menu_item_row(
            "rail-thread-menu-archive",
            "archive",
            "Archive",
            Some("Stop its agents first"),
            selected == 1,
            true,
            bump,
        )
        .tooltip(components::text_tooltip("Stop its agents first"))
        .on_click(|_: &ClickEvent, _, cx| cx.stop_propagation())
    } else {
        menu_item_row(
            "rail-thread-menu-archive",
            "archive",
            "Archive",
            None,
            selected == 1,
            false,
            bump,
        )
        .on_click(cx.listener({
            let thread_id = thread_id.clone();
            let shell_ui = shell_ui.clone();
            move |session, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                close_menu(&shell_ui, None, window, cx);
                session.archive_mission(thread_id.clone(), revision, cx);
            }
        }))
    };

    let card = components::l5_surface()
        .id("rail-thread-menu")
        .debug_selector(|| "rail-thread-menu".to_owned())
        .occlude()
        .track_focus(&focus)
        .flex()
        .flex_col()
        .w(px(MENU_W))
        .p(px(6.0))
        .gap(px(2.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_key_down(cx.listener({
            let shell_ui = shell_ui.clone();
            let thread_id = thread_id.clone();
            let title = title.clone();
            move |session, event: &KeyDownEvent, window, cx| {
                let ks = &event.keystroke;
                if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
                    return;
                }
                match ks.key.as_str() {
                    "down" | "tab" if !ks.modifiers.shift => {
                        let ui = cx.default_global::<ThreadMenuUi>();
                        ui.selected_index = (ui.selected_index + 1) % MENU_ITEM_COUNT;
                        cx.stop_propagation();
                        cx.notify();
                    }
                    "up" | "tab" => {
                        let ui = cx.default_global::<ThreadMenuUi>();
                        ui.selected_index =
                            (ui.selected_index + MENU_ITEM_COUNT - 1) % MENU_ITEM_COUNT;
                        cx.stop_propagation();
                        cx.notify();
                    }
                    "enter" | "space" => {
                        let index = selected_menu_index(cx);
                        cx.stop_propagation();
                        activate_menu_item(
                            index,
                            &MenuThread {
                                id: &thread_id,
                                title: &title,
                                archived,
                                revision,
                                archive_disabled,
                            },
                            bump,
                            &shell_ui,
                            session,
                            window,
                            cx,
                        );
                    }
                    "escape" => {
                        cx.stop_propagation();
                        close_menu(&shell_ui, Some(&thread_id), window, cx);
                        cx.notify();
                    }
                    _ => {}
                }
            }
        }))
        .child(rename_row)
        .child(second_row);

    let backdrop = div()
        .id("rail-thread-menu-backdrop")
        .occlude()
        .w(px(10000.0))
        .h(px(10000.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener({
            let shell_ui = shell_ui.clone();
            let thread_id = thread_id.clone();
            move |_, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                close_menu(&shell_ui, Some(&thread_id), window, cx);
            }
        }));

    div()
        .child(
            deferred(
                anchored()
                    .anchor(Anchor::TopLeft)
                    .position(point(px(0.0), px(0.0)))
                    .child(backdrop),
            )
            .with_priority(9),
        )
        .child(
            deferred(
                anchored()
                    .anchor(Anchor::TopLeft)
                    .position(point(px(anchor_x), px(anchor_y)))
                    .snap_to_window_with_margin(px(8.0))
                    .child(card),
            )
            .with_priority(10),
        )
        .into_any_element()
}

fn menu_item_row(
    id: &'static str,
    icon_name: &'static str,
    label: &'static str,
    detail: Option<&'static str>,
    selected: bool,
    disabled: bool,
    bump: f32,
) -> gpui::Stateful<gpui::Div> {
    let fg = if disabled {
        theme::DISABLED
    } else {
        theme::INK
    };
    let icon_fg = if disabled {
        theme::DISABLED
    } else {
        theme::TERTIARY
    };
    let mut row = hrow()
        .id(id)
        .debug_selector(move || id.to_owned())
        .gap(px(8.0))
        .min_h(px(32.0))
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(radius::BTN))
        .child(components::icon(icon_name, 13.0, icon_fg))
        .child(
            col()
                .flex_1()
                .min_w_0()
                .child(
                    components::text(theme::size::CHROME + bump, fg, label).font_weight(
                        if selected {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        },
                    ),
                )
                .children(detail.map(|text| {
                    components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, text)
                })),
        );
    if disabled {
        row = row.cursor_not_allowed();
    } else {
        row = row.cursor_pointer().hover(|s| s.bg(theme::RAISED));
    }
    if selected && !disabled {
        row = row.bg(theme::RAISED);
    }
    row
}
