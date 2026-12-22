use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    App, ClickEvent, Div, FontWeight, Global, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components;
use crate::theme;
use crate::v1;
use crate::views::shortcuts;

/// The turn an agent is running; `turn_id` is `None` until the thread's transcript has caught up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTurn {
    pub agent_id: String,
    pub turn_id: Option<String>,
}

impl ActiveTurn {
    pub fn is_same(&self, other: &Self) -> bool {
        self.agent_id == other.agent_id
            && match (&self.turn_id, &other.turn_id) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    }
}

/// A mode picked for one turn; it applies to that turn only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliverySelection {
    pub turn: ActiveTurn,
    pub mode: v1::SendDeliveryMode,
}

#[derive(Debug, Clone, Default)]
struct ThreadDeliveryState {
    selection: Option<DeliverySelection>,
    slash_popup_dismissed: bool,
}

#[derive(Default)]
struct ComposerDeliveryState {
    by_thread: HashMap<String, ThreadDeliveryState>,
    surface_threads: HashMap<ComposerSurface, String>,
}

impl Global for ComposerDeliveryState {}

/// Composers that move from one target to another; pop-outs keep theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ComposerSurface {
    Coordinator,
    InlineAgent,
}

pub fn resolve_delivery_mode(
    selected: Option<v1::SendDeliveryMode>,
    is_running: bool,
) -> v1::SendDeliveryMode {
    if !is_running {
        return v1::SendDeliveryMode::Auto;
    }
    match selected {
        Some(v1::SendDeliveryMode::Queue) => v1::SendDeliveryMode::Queue,
        Some(v1::SendDeliveryMode::Steer) => v1::SendDeliveryMode::Steer,
        Some(v1::SendDeliveryMode::Restart) => v1::SendDeliveryMode::Restart,
        None | Some(v1::SendDeliveryMode::Auto) => v1::SendDeliveryMode::Queue,
    }
}

pub(crate) fn current_selection(
    thread_id: &str,
    active: Option<&ActiveTurn>,
    cx: &App,
) -> Option<DeliverySelection> {
    let state = cx.try_global::<ComposerDeliveryState>()?;
    let selection = state.by_thread.get(thread_id)?.selection.as_ref()?;
    active
        .is_some_and(|turn| selection.turn.is_same(turn))
        .then(|| selection.clone())
}

pub fn effective_delivery_mode(
    thread_id: &str,
    active: Option<&ActiveTurn>,
    cx: &App,
) -> v1::SendDeliveryMode {
    let selected = current_selection(thread_id, active, cx).map(|selection| selection.mode);
    resolve_delivery_mode(selected, active.is_some())
}

pub(crate) fn select_delivery_mode(
    thread_id: &str,
    turn: ActiveTurn,
    mode: v1::SendDeliveryMode,
    cx: &mut App,
) {
    cx.default_global::<ComposerDeliveryState>()
        .by_thread
        .entry(thread_id.to_owned())
        .or_default()
        .selection = Some(DeliverySelection { turn, mode });
}

/// Drops the selection an accepted send used, keeping a different one made while it was in flight.
pub(crate) fn consume_selection(thread_id: &str, used: &DeliverySelection, cx: &mut App) {
    let state = cx.default_global::<ComposerDeliveryState>();
    if let Some(entry) = state.by_thread.get_mut(thread_id) {
        entry
            .selection
            .take_if(|now| now.mode == used.mode && now.turn.is_same(&used.turn));
    }
}

/// Drops selections whose turn ended and pins ones made before the turn was known.
pub(crate) fn reconcile_selections(cx: &mut App, active_turn: impl Fn(&str) -> Option<ActiveTurn>) {
    if !cx.has_global::<ComposerDeliveryState>() {
        return;
    }
    let state = cx.global_mut::<ComposerDeliveryState>();
    for (thread_id, entry) in &mut state.by_thread {
        let Some(selection) = &mut entry.selection else {
            continue;
        };
        match active_turn(thread_id) {
            Some(now) if selection.turn.is_same(&now) => {
                if now.turn_id.is_some() {
                    selection.turn = now;
                }
            }
            _ => entry.selection = None,
        }
    }
}

/// Records what `surface` now shows and drops the selection made for the thread it left.
pub(crate) fn retarget(surface: ComposerSurface, thread_id: &str, cx: &mut App) {
    let state = cx.default_global::<ComposerDeliveryState>();
    if state.surface_threads.get(&surface).map(String::as_str) == Some(thread_id) {
        return;
    }
    if let Some(left) = state.surface_threads.insert(surface, thread_id.to_owned())
        && let Some(entry) = state.by_thread.get_mut(&left)
    {
        entry.selection = None;
    }
}

pub fn is_slash_popup_dismissed(thread_id: &str, cx: &App) -> bool {
    cx.try_global::<ComposerDeliveryState>()
        .and_then(|state| state.by_thread.get(thread_id))
        .is_some_and(|entry| entry.slash_popup_dismissed)
}

pub fn set_slash_popup_dismissed(thread_id: &str, dismissed: bool, cx: &mut App) {
    cx.default_global::<ComposerDeliveryState>()
        .by_thread
        .entry(thread_id.to_owned())
        .or_default()
        .slash_popup_dismissed = dismissed;
}

/// One `Queue | Steer | Restart` control; `None` when no turn is active. Send performs `active`.
pub fn render_delivery_mode_pills(
    thread_id: &str,
    is_running: bool,
    active: v1::SendDeliveryMode,
    steer_native: bool,
    on_select: impl Fn(v1::SendDeliveryMode, &mut Window, &mut App) + 'static,
) -> Option<Div> {
    if !is_running {
        return None;
    }
    let on_select = Rc::new(on_select);
    let specs = [
        (
            v1::SendDeliveryMode::Queue,
            "Queue",
            "Send after the current turn finishes",
        ),
        (
            v1::SendDeliveryMode::Steer,
            "Steer",
            "Live steer: add to the current turn now",
        ),
        (
            v1::SendDeliveryMode::Restart,
            "Restart",
            "Stop the current turn and restart with this message",
        ),
    ];
    Some(components::segmented(specs.map(
        |(mode, label, description)| {
            let on_select = Rc::clone(&on_select);
            let segment = components::segment(
                SharedString::from(format!("delivery-mode-{thread_id}-{label}")),
                label,
                active == mode,
            )
            .text_size(px(theme::size::CHROME_SMALL))
            .on_click(move |_, window, cx| {
                on_select(mode, window, cx);
                window.refresh();
            });
            let steers = mode == v1::SendDeliveryMode::Steer;
            if steers == steer_native && mode != v1::SendDeliveryMode::Queue {
                segment.tooltip(components::tooltip_with_shortcut(
                    description,
                    shortcuts::chord("↵"),
                ))
            } else {
                segment.tooltip(components::text_tooltip(description))
            }
        },
    )))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerSlashCommand {
    ClearOnly,
    SendFresh { body: String },
}

pub fn parse_slash_command(input: &str) -> Option<ComposerSlashCommand> {
    let trimmed = input.trim();
    if trimmed == "/clear" {
        return Some(ComposerSlashCommand::ClearOnly);
    }
    let rest = trimmed.strip_prefix("/clear")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let body = rest.trim();
    if body.is_empty() {
        Some(ComposerSlashCommand::ClearOnly)
    } else {
        Some(ComposerSlashCommand::SendFresh {
            body: body.to_owned(),
        })
    }
}

pub fn should_show_slash_popup(input: &str, dismissed: bool) -> bool {
    if dismissed {
        return false;
    }
    let trimmed = input.trim_start();
    trimmed.starts_with('/') && "/clear".starts_with(trimmed)
}

pub fn render_slash_command_popup(
    input: &str,
    dismissed: bool,
    on_select_clear: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    _cx: &App,
) -> Option<Div> {
    if !should_show_slash_popup(input, dismissed) {
        return None;
    }
    Some(
        components::l5_surface()
            .flex()
            .flex_col()
            .p(px(4.0))
            .w(px(300.0))
            .child(
                div()
                    .id("slash-cmd-clear")
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(theme::radius::CHIP))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::SURFACE_ACTIVE))
                    .on_click(on_select_clear)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(components::icon("rotate-cw", 12.0, theme::ACCENT))
                            .child(
                                components::mono(theme::size::CHROME_SMALL, theme::INK, "/clear")
                                    .font_weight(FontWeight::MEDIUM),
                            ),
                    )
                    .child(components::text(
                        theme::size::TRAY_LABEL,
                        theme::MUTED,
                        "Clear context — fresh session",
                    )),
            ),
    )
}

pub fn render_context_cleared_divider(notice: &v1::MarkerNotice) -> Div {
    let label = if notice.label.trim().is_empty() {
        akort_proto::CONTEXT_CLEARED_MARKER_LABEL
    } else {
        notice.label.trim()
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .w_full()
        .py(px(8.0))
        .child(div().flex_1().child(components::hairline_h()))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_none()
                .gap(px(5.0))
                .h(px(22.0))
                .px(px(10.0))
                .rounded_full()
                .bg(theme::RAISED)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::icon("rotate-cw", 11.0, theme::TERTIARY))
                .child(components::text(
                    theme::size::TRAY_LABEL,
                    theme::MUTED,
                    label.to_owned(),
                )),
        )
        .child(div().flex_1().child(components::hairline_h()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_slash_command_handles_clear_variants_and_rejects_non_matches() {
        assert_eq!(
            parse_slash_command("/clear"),
            Some(ComposerSlashCommand::ClearOnly)
        );
        assert_eq!(
            parse_slash_command("   /clear   "),
            Some(ComposerSlashCommand::ClearOnly)
        );
        assert_eq!(
            parse_slash_command("/clear start fresh on tests"),
            Some(ComposerSlashCommand::SendFresh {
                body: "start fresh on tests".to_owned(),
            })
        );
        assert_eq!(
            parse_slash_command(" /clear\nnew prompt "),
            Some(ComposerSlashCommand::SendFresh {
                body: "new prompt".to_owned(),
            })
        );
        assert_eq!(parse_slash_command("/clearance"), None);
        assert_eq!(parse_slash_command("please /clear"), None);
        assert_eq!(parse_slash_command(""), None);
    }

    #[test]
    fn slash_popup_matches_clear_prefixes_only_when_not_dismissed() {
        for prefix in ["/", "/c", "/cl", "/cle", "/clea", "/clear", "  /cl"] {
            assert!(should_show_slash_popup(prefix, false), "prefix `{prefix}`");
            assert!(
                !should_show_slash_popup(prefix, true),
                "dismissed `{prefix}`"
            );
        }
        for non_match in ["", "hello", "/clear ", "/clear fix", "/help", "/clearance"] {
            assert!(
                !should_show_slash_popup(non_match, false),
                "non-match `{non_match}`"
            );
        }
    }

    #[test]
    fn effective_delivery_mode_transitions_cleanly_between_idle_and_running() {
        use v1::SendDeliveryMode as M;
        for (sel, running, expected) in [
            (None, false, M::Auto),
            (Some(M::Auto), false, M::Auto),
            (Some(M::Steer), false, M::Auto),
            (Some(M::Queue), false, M::Auto),
            (Some(M::Restart), false, M::Auto),
            (None, true, M::Queue),
            (Some(M::Auto), true, M::Queue),
            (Some(M::Queue), true, M::Queue),
            (Some(M::Steer), true, M::Steer),
            (Some(M::Restart), true, M::Restart),
        ] {
            assert_eq!(resolve_delivery_mode(sel, running), expected);
        }
    }
}
