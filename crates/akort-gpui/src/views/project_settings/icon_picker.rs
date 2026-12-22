//! Icon & favicon editor section for the Project Settings modal.

use gpui::{
    AnyElement, ClickEvent, Context, Entity, EntityId, Focusable as _, FontWeight,
    InteractiveElement, IntoElement, ParentElement, SharedString, Stateful,
    StatefulInteractiveElement, Styled, div, px, svg,
};

use crate::components;
use crate::favicon_cache::{FaviconCache, FaviconSurface, favicon_cache_key};
use crate::project_icon::{
    PROJECT_ICON_NAMES, icon_path_safe, project_monogram, render_project_icon,
};
use crate::project_palette::ProjectColor;
use crate::session::DesktopSession;
use crate::text_input::TextInput;
use crate::theme;
use crate::v1;

use super::{
    InputSlot, ProjectIconMode, ProjectSettingsDraft, draft_for_session, hrow, modal_input,
    mutate_draft, vcol,
};

pub const QUICK_EMOJI_PRESETS: [&str; 8] = ["🚀", "⚡", "🔥", "📦", "🛠️", "🌐", "🧪", "🎯"];
pub const AUTO_FAVICON_HELP: &str = "Auto-detected paths: favicon.svg, favicon.png, favicon.ico, brand/app-icon.svg, public/favicon.*, app/icon.*";

const MODE_OPTIONS: [(&str, &str, ProjectIconMode); 4] = [
    (
        "project-settings-mode-auto",
        "Auto Favicon",
        ProjectIconMode::AutoFavicon,
    ),
    (
        "project-settings-mode-lucide",
        "Lucide",
        ProjectIconMode::Lucide,
    ),
    (
        "project-settings-mode-emoji",
        "Emoji",
        ProjectIconMode::Emoji,
    ),
    (
        "project-settings-mode-monogram",
        "Monogram",
        ProjectIconMode::Monogram,
    ),
];

/// Builds the wire `ProjectIcon` from draft; pass `fallback_name` for live preview fallbacks.
pub(crate) fn draft_icon(
    draft: &ProjectSettingsDraft,
    fallback_name: Option<&str>,
) -> Option<v1::ProjectIcon> {
    let color = draft.color.key().to_owned();
    let kind = match draft.mode {
        ProjectIconMode::AutoFavicon => return None,
        ProjectIconMode::Lucide => v1::project_icon::Kind::Lucide(v1::ProjectIconLucide {
            name: draft.lucide_name.trim().to_owned(),
            color,
        }),
        ProjectIconMode::Emoji => {
            let trimmed = draft.emoji.trim();
            let emoji = if trimmed.is_empty() && fallback_name.is_some() {
                "🚀"
            } else {
                trimmed
            };
            v1::project_icon::Kind::Emoji(v1::ProjectIconEmoji {
                emoji: emoji.to_owned(),
                color,
            })
        }
        ProjectIconMode::Monogram => {
            let trimmed = draft.monogram.trim();
            let text = match fallback_name {
                Some(name) if trimmed.is_empty() => project_monogram(name),
                _ => trimmed.to_owned(),
            };
            v1::project_icon::Kind::Monogram(v1::ProjectIconMonogram { text, color })
        }
    };
    Some(v1::ProjectIcon { kind: Some(kind) })
}

pub fn preview_settings(draft: &ProjectSettingsDraft, project_name: &str) -> v1::ProjectSettings {
    v1::ProjectSettings {
        archived: draft.archived,
        icon: draft_icon(draft, Some(project_name)),
        favicon_path: draft.favicon_path.clone(),
        tracked_folders: draft.tracked_folders.clone(),
    }
}

fn input_box(
    id: &'static str,
    input: Entity<TextInput>,
    disabled: bool,
    cx: &mut Context<DesktopSession>,
) -> Stateful<gpui::Div> {
    let focus = input.focus_handle(cx);
    let base = div()
        .id(id)
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(theme::radius::BTN))
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::INPUT_EDGE)
        .child(input);
    if disabled {
        base.opacity(0.55).cursor_not_allowed()
    } else {
        base.cursor_text()
            .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                window.focus(&focus, cx);
            }))
    }
}

fn tile_btn(id: SharedString) -> Stateful<gpui::Div> {
    hrow()
        .id(id)
        .justify_center()
        .rounded(px(theme::radius::BTN))
}

fn render_mode_controls(
    sid: EntityId,
    draft: &ProjectSettingsDraft,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let disabled = draft.saving;
    match draft.mode {
        ProjectIconMode::AutoFavicon => {
            let field = input_box(
                "project-settings-favicon-path",
                modal_input(InputSlot::FaviconPath, cx),
                disabled,
                cx,
            );
            let mut col = vcol()
                .gap(px(6.0))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "Custom relative favicon path",
                ))
                .child(field)
                .child(components::text(
                    theme::size::TRAY_LABEL + bump,
                    theme::TERTIARY,
                    AUTO_FAVICON_HELP,
                ));
            if draft.favicon_path_dirty {
                col = col.child(components::text(
                    theme::size::TRAY_LABEL + bump,
                    theme::MUTED,
                    "Preview shows the saved favicon until changes are saved.",
                ));
            }
            col.into_any_element()
        }
        ProjectIconMode::Lucide => {
            let color = draft.color;
            let items = PROJECT_ICON_NAMES.iter().copied().map(|name| {
                let selected = draft.lucide_name == name;
                let (bg, edge, glyph) = if selected {
                    (
                        color.tile_bg(),
                        color.swatch().hsla(),
                        color.swatch().hsla(),
                    )
                } else {
                    (
                        theme::RAISED.hsla(),
                        theme::CARD_EDGE.hsla(),
                        theme::BODY.hsla(),
                    )
                };
                let icon_el = svg()
                    .path(icon_path_safe(name))
                    .size(px(15.0))
                    .text_color(glyph)
                    .flex_none();
                let btn = tile_btn(format!("project-settings-lucide-{name}").into())
                    .size(px(30.0))
                    .bg(bg)
                    .border_1()
                    .border_color(edge)
                    .tooltip(components::text_tooltip(name))
                    .child(icon_el);
                if disabled {
                    btn.opacity(0.55).cursor_not_allowed()
                } else {
                    btn.cursor_pointer()
                        .hover(|s| s.border_color(theme::HOVER_EDGE))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            mutate_draft(sid, cx, |d| {
                                d.lucide_name = name.to_owned();
                                d.error = None;
                            });
                            cx.notify();
                        }))
                }
            });
            hrow()
                .flex_wrap()
                .gap(px(6.0))
                .children(items)
                .into_any_element()
        }
        ProjectIconMode::Emoji => {
            let input = modal_input(InputSlot::Emoji, cx);
            let field =
                input_box("project-settings-emoji-input", input.clone(), disabled, cx).w(px(160.0));
            let presets: Vec<_> = QUICK_EMOJI_PRESETS
                .iter()
                .copied()
                .enumerate()
                .map(|(idx, preset)| {
                    let selected = draft.emoji.trim() == preset;
                    let (bg, edge) = if selected {
                        (theme::TINT, theme::PRIMARY)
                    } else {
                        (theme::RAISED, theme::CARD_EDGE)
                    };
                    let handle = input.clone();
                    let btn = tile_btn(format!("project-settings-emoji-preset-{idx}").into())
                        .h(px(28.0))
                        .min_w(px(32.0))
                        .px(px(8.0))
                        .bg(bg)
                        .border_1()
                        .border_color(edge)
                        .text_size(px(14.0))
                        .child(preset);
                    if disabled {
                        btn.opacity(0.55).cursor_not_allowed()
                    } else {
                        btn.cursor_pointer()
                            .hover(|s| s.border_color(theme::HOVER_EDGE))
                            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                if draft_for_session(sid, cx).saving {
                                    return;
                                }
                                handle.update(cx, |i, cx| i.sync_external(preset, cx));
                                mutate_draft(sid, cx, |d| {
                                    d.emoji = preset.to_owned();
                                    d.error = None;
                                });
                                cx.notify();
                            }))
                    }
                })
                .collect();
            vcol()
                .gap(px(8.0))
                .child(field)
                .child(hrow().flex_wrap().gap(px(6.0)).children(presets))
                .into_any_element()
        }
        ProjectIconMode::Monogram => {
            let field = input_box(
                "project-settings-monogram-input",
                modal_input(InputSlot::Monogram, cx),
                disabled,
                cx,
            )
            .w(px(180.0));
            let count = format!("{}/3 chars", draft.monogram.trim().chars().count());
            hrow()
                .gap(px(10.0))
                .child(field)
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    count,
                ))
                .into_any_element()
        }
    }
}

pub fn render_icon_picker_section(
    session: &DesktopSession,
    project_id: &str,
    project_name: &str,
    draft: &ProjectSettingsDraft,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let sid = cx.entity_id();
    let preview = preview_settings(draft, project_name);
    let saved_project = session.project_by_id(project_id);
    let saved_revision = saved_project
        .as_ref()
        .and_then(|p| p.r#ref.as_ref())
        .map_or(draft.base_revision, |r| r.revision);
    let saved_favicon_path = saved_project
        .as_ref()
        .and_then(|p| p.settings.as_ref())
        .map_or("", |s| s.favicon_path.as_str());
    // Key the cache strictly by the saved project revision/path so unsaved edits never thrash the sidebar.
    let cached = if draft.mode == ProjectIconMode::AutoFavicon {
        let key = favicon_cache_key(saved_revision, saved_favicon_path);
        FaviconCache::ensure_loaded(
            FaviconSurface::ProjectSettings,
            project_id,
            &key,
            session,
            cx,
        )
    } else {
        None
    };
    let summary = match draft.mode {
        ProjectIconMode::AutoFavicon if draft.favicon_path.trim().is_empty() => {
            "Auto Favicon · workspace auto-detect".into()
        }
        ProjectIconMode::AutoFavicon => format!("Auto Favicon · {}", draft.favicon_path.trim()),
        ProjectIconMode::Lucide => {
            format!("Lucide · {} · {}", draft.lucide_name, draft.color.label())
        }
        ProjectIconMode::Emoji => format!("Emoji · {}", draft.color.label()),
        ProjectIconMode::Monogram => format!("Monogram · {}", draft.color.label()),
    };

    let preview_row = hrow()
        .gap(px(12.0))
        .p(px(10.0))
        .rounded(px(theme::radius::INPUT))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(render_project_icon(
            project_name,
            Some(&preview),
            cached,
            40.0,
        ))
        .child(
            vcol()
                .gap(px(2.0))
                .min_w_0()
                .child(
                    components::text(
                        theme::size::NODE_TITLE + bump,
                        theme::INK,
                        project_name.to_owned(),
                    )
                    .font_weight(FontWeight::SEMIBOLD)
                    .truncate(),
                )
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, summary)
                        .truncate(),
                ),
        );

    let disabled = draft.saving;
    let mode_row = hrow()
        .flex_wrap()
        .gap(px(6.0))
        .children(MODE_OPTIONS.into_iter().map(|(id, label, mode)| {
            let chip = components::pill_chip(label, draft.mode == mode).id(id);
            if disabled {
                chip.opacity(0.55).cursor_not_allowed()
            } else {
                chip.cursor_pointer()
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        mutate_draft(sid, cx, |d| {
                            d.mode = mode;
                            d.error = None;
                        });
                        cx.notify();
                    }))
            }
        }));

    let swatches = ProjectColor::ALL.into_iter().map(|color| {
        let selected = draft.color == color;
        let edge = if selected {
            theme::INK.hsla()
        } else {
            color.tile_border()
        };
        let mut btn = tile_btn(format!("project-settings-color-{}", color.key()).into())
            .size(px(24.0))
            .bg(color.tile_bg())
            .border_color(edge)
            .tooltip(components::text_tooltip(color.label()))
            .child(div().size(px(12.0)).rounded_full().bg(color.swatch()));
        btn = if selected {
            btn.border_2()
        } else {
            btn.border_1()
        };
        if disabled {
            btn.opacity(0.55).cursor_not_allowed()
        } else {
            btn.cursor_pointer()
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    mutate_draft(sid, cx, |d| {
                        d.color = color;
                        d.error = None;
                    });
                    cx.notify();
                }))
        }
    });
    let swatch_row = vcol()
        .gap(px(6.0))
        .child(
            hrow()
                .justify_between()
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "Palette color",
                ))
                .child(components::text(
                    theme::size::TRAY_LABEL + bump,
                    theme::TERTIARY,
                    draft.color.label(),
                )),
        )
        .child(hrow().flex_wrap().gap(px(6.0)).children(swatches));

    vcol()
        .gap(px(10.0))
        .child(components::section_label("ICON & FAVICON"))
        .child(preview_row)
        .child(mode_row)
        .child(swatch_row)
        .child(render_mode_controls(sid, draft, bump, cx))
        .into_any_element()
}
