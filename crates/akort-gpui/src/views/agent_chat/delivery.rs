use std::collections::HashMap;

use gpui::{
    App, ClickEvent, Div, FontWeight, Global, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components;
use crate::theme;
use crate::v1;

#[derive(Debug, Clone, Default)]
pub struct ThreadDeliveryState {
    pub selected_mode: Option<v1::SendDeliveryMode>,
    pub slash_popup_dismissed: bool,
}

#[derive(Default)]
pub struct ComposerDeliveryState {
    by_thread: HashMap<String, ThreadDeliveryState>,
}

impl Global for ComposerDeliveryState {}

impl ComposerDeliveryState {
    pub fn selected_mode(&self, thread_id: &str) -> Option<v1::SendDeliveryMode> {
        self.by_thread.get(thread_id).and_then(|e| e.selected_mode)
    }

    pub fn set_mode(&mut self, thread_id: &str, mode: v1::SendDeliveryMode) {
        self.by_thread
            .entry(thread_id.to_owned())
            .or_default()
            .selected_mode = Some(mode);
    }

    pub fn reset_mode(&mut self, thread_id: &str) {
        if let Some(entry) = self.by_thread.get_mut(thread_id) {
            entry.selected_mode = None;
        }
    }

    pub fn is_slash_popup_dismissed(&self, thread_id: &str) -> bool {
        self.by_thread
            .get(thread_id)
            .is_some_and(|e| e.slash_popup_dismissed)
    }

    pub fn set_slash_popup_dismissed(&mut self, thread_id: &str, dismissed: bool) {
        self.by_thread
            .entry(thread_id.to_owned())
            .or_default()
            .slash_popup_dismissed = dismissed;
    }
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

pub fn effective_delivery_mode(
    thread_id: &str,
    is_running: bool,
    cx: &App,
) -> v1::SendDeliveryMode {
    let selected = cx
        .try_global::<ComposerDeliveryState>()
        .and_then(|s| s.selected_mode(thread_id));
    resolve_delivery_mode(selected, is_running)
}

pub fn set_delivery_mode(thread_id: &str, mode: v1::SendDeliveryMode, cx: &mut App) {
    cx.default_global::<ComposerDeliveryState>()
        .set_mode(thread_id, mode);
}

pub fn reset_delivery_mode(thread_id: &str, cx: &mut App) {
    if cx.has_global::<ComposerDeliveryState>() {
        cx.global_mut::<ComposerDeliveryState>()
            .reset_mode(thread_id);
    }
}

pub fn is_slash_popup_dismissed(thread_id: &str, cx: &App) -> bool {
    cx.try_global::<ComposerDeliveryState>()
        .is_some_and(|s| s.is_slash_popup_dismissed(thread_id))
}

pub fn set_slash_popup_dismissed(thread_id: &str, dismissed: bool, cx: &mut App) {
    cx.default_global::<ComposerDeliveryState>()
        .set_slash_popup_dismissed(thread_id, dismissed);
}

fn mode_colors(
    mode: v1::SendDeliveryMode,
    selected: bool,
) -> (gpui::Hsla, theme::Token, gpui::Hsla) {
    if !selected {
        return (theme::PANEL.hsla(), theme::MUTED, theme::PANEL.hsla());
    }
    match mode {
        v1::SendDeliveryMode::Steer => (
            theme::STATUS_PURPLE.hsla(),
            theme::ACCENT,
            theme::ACCENT.alpha(0.55),
        ),
        v1::SendDeliveryMode::Restart => (
            theme::STATUS_RED.hsla(),
            theme::DANGER,
            theme::BRAND.alpha(0.6),
        ),
        v1::SendDeliveryMode::Queue | v1::SendDeliveryMode::Auto => (
            theme::SURFACE_ACTIVE.hsla(),
            theme::INK,
            theme::HOVER_EDGE.hsla(),
        ),
    }
}

pub fn render_delivery_mode_pills(thread_id: &str, is_running: bool, cx: &App) -> Option<Div> {
    if !is_running {
        return None;
    }
    let active = effective_delivery_mode(thread_id, is_running, cx);
    let specs = [
        (v1::SendDeliveryMode::Queue, "Queue", "list-plus"),
        (v1::SendDeliveryMode::Steer, "Steer", "zap"),
        (v1::SendDeliveryMode::Restart, "Restart", "rotate-cw"),
    ];
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded_full()
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE);
    for (mode, label, icon_name) in specs {
        let selected = active == mode;
        let tid = thread_id.to_owned();
        let (fill, text_color, edge) = mode_colors(mode, selected);
        let pill = div()
            .id(SharedString::from(format!(
                "delivery-mode-{thread_id}-{label}"
            )))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .h(px(22.0))
            .px(px(8.0))
            .rounded_full()
            .bg(fill)
            .border_1()
            .border_color(edge)
            .text_color(text_color)
            .font_family(theme::FONT_SANS)
            .text_size(px(theme::size::TRAY_LABEL))
            .font_weight(if selected {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            })
            .cursor_pointer()
            .hover(|s| s.bg(theme::RAISED).text_color(theme::INK))
            .on_click(move |_, window, cx| {
                set_delivery_mode(&tid, mode, cx);
                window.refresh();
            })
            .child(components::icon(icon_name, 11.0, text_color))
            .child(label);
        row = row.child(pill);
    }
    Some(row)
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
                    .rounded(px(6.0))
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
