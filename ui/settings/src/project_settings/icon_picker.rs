//! The icon of a project page: what to show, the row that sets it, and its color.

use akort_proto::MAX_ICON_MONOGRAM_CHARS;
use gpui::{
    AnyElement, Context, Div, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString,
    Stateful, StatefulInteractiveElement, Styled, div, px, svg,
};

use super::inputs::{InputSlot, field};
use super::{ProjectIconMode, ProjectSettingsDraft, editable, setting};
use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::form::{row, rows_card, section};
use akort_ui_kit::project_icon::{
    PROJECT_ICON_NAMES, icon_path_safe, project_monogram, render_project_icon,
};
use akort_ui_kit::project_palette::ProjectColor;
use akort_ui_kit::theme;
use akort_ui_session::favicon_cache::{
    FaviconCache, FaviconState, FaviconSurface, favicon_cache_key,
};
use akort_ui_session::session::DesktopSession;

pub const QUICK_EMOJI_PRESETS: [&str; 8] = ["🚀", "⚡", "🔥", "📦", "🛠️", "🌐", "🧪", "🎯"];
const FAVICON_HELP: &str = "Leave this empty to look for favicon.svg, favicon.png, favicon.ico, brand/app-icon.svg, public/favicon.* and app/icon.*";

const MODE_OPTIONS: [(&str, &str, ProjectIconMode); 4] = [
    (
        "project-settings-mode-auto",
        "Favicon",
        ProjectIconMode::AutoFavicon,
    ),
    (
        "project-settings-mode-lucide",
        "Icon",
        ProjectIconMode::Lucide,
    ),
    (
        "project-settings-mode-emoji",
        "Emoji",
        ProjectIconMode::Emoji,
    ),
    (
        "project-settings-mode-monogram",
        "Letters",
        ProjectIconMode::Monogram,
    ),
];

pub(super) fn mode_label(mode: ProjectIconMode) -> &'static str {
    MODE_OPTIONS
        .iter()
        .find(|(_, _, option)| *option == mode)
        .map_or("", |(_, label, _)| *label)
}

/// Builds the wire `ProjectIcon` from draft; pass `fallback_name` for live preview fallbacks.
pub(super) fn draft_icon(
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

/// The icon as the draft has it, and what to know when it is not the chosen favicon.
pub(super) fn live_icon(
    session: &DesktopSession,
    project: &v1::Project,
    name: &str,
    draft: &ProjectSettingsDraft,
    cx: &mut Context<DesktopSession>,
) -> (Div, Option<&'static str>) {
    let preview = v1::ProjectSettings {
        icon: draft_icon(draft, Some(name)),
        ..Default::default()
    };
    let (mut favicon, mut note) = (None, None);
    if draft.mode == ProjectIconMode::AutoFavicon {
        // Keyed by the stored revision and path, so typing never reloads the sidebar's icons.
        let key = favicon_cache_key(
            project.r#ref.as_ref().map_or(0, |r| r.revision),
            project
                .settings
                .as_ref()
                .map_or("", |s| s.favicon_path.as_str()),
        );
        favicon = FaviconCache::ensure_loaded(
            FaviconSurface::ProjectSettings,
            &draft.project_id,
            &key,
            session,
            cx,
        );
        let state = cx
            .try_global::<FaviconCache>()
            .and_then(|cache| cache.state(&draft.project_id, &key));
        note = match state {
            _ if draft.favicon_path_dirty => Some("The new favicon shows after you save."),
            Some(FaviconState::Empty) => Some("No favicon found, so a letter is shown."),
            Some(FaviconState::Failed) => {
                Some("The favicon could not be loaded, so a letter is shown.")
            }
            _ => None,
        };
    }
    let tile = render_project_icon(name, Some(&preview), favicon, 40.0);
    (tile, note)
}

/// `chosen` is the edge of the picked tile.
fn tile_button(id: String, chosen: Option<Hsla>) -> Stateful<Div> {
    let selector = id.clone();
    let edge = chosen.unwrap_or(theme::CARD_EDGE.hsla());
    let hover_edge = chosen.unwrap_or(theme::HOVER_EDGE.hsla());
    row()
        .id(SharedString::from(id))
        .debug_selector(move || selector)
        .flex_none()
        .justify_center()
        .rounded(px(theme::radius::BTN))
        .bg(theme::RAISED)
        .border_1()
        .border_color(edge)
        .hover(move |s| s.border_color(hover_edge))
}

fn favicon_row(
    draft: &ProjectSettingsDraft,
    note: Option<&'static str>,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let input = field(InputSlot::FaviconPath, false, draft.saving, cx);
    let input = if narrow {
        input.w_full()
    } else {
        input.w(px(320.0))
    };
    let detail = match note {
        Some(note) => format!("{FAVICON_HELP}\n{note}"),
        None => FAVICON_HELP.to_owned(),
    };
    setting("Favicon path", Some(detail.into()), input, narrow, bump)
}

fn icon_row(draft: &ProjectSettingsDraft, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let color = draft.color;
    let mut grid = row().flex_wrap().gap(px(6.0));
    for name in PROJECT_ICON_NAMES.iter().copied() {
        let selected = draft.lucide_name == name;
        let chosen = selected.then(|| color.swatch().hsla());
        let mut tile = tile_button(format!("project-settings-lucide-{name}"), chosen)
            .size(px(30.0))
            .tooltip(components::text_tooltip(name))
            .child(
                svg()
                    .path(icon_path_safe(name))
                    .size(px(15.0))
                    .text_color(chosen.unwrap_or(theme::BODY.hsla()))
                    .flex_none(),
            );
        if selected {
            tile = tile.bg(color.tile_bg()).border_color(color.swatch().hsla());
        }
        grid = grid.child(editable(tile, draft.saving, cx, move |d| {
            d.lucide_name = name.to_owned();
        }));
    }
    setting("Icon", None, grid, true, bump)
}

fn emoji_row(
    draft: &ProjectSettingsDraft,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let mut choices = row().flex_wrap().gap(px(6.0));
    for (idx, preset) in QUICK_EMOJI_PRESETS.into_iter().enumerate() {
        let selected = draft.emoji.trim() == preset;
        let chosen = selected.then(|| theme::INK.hsla());
        let mut tile = tile_button(format!("project-settings-emoji-preset-{idx}"), chosen)
            .size(px(32.0))
            .text_size(px(14.0))
            .text_color(theme::INK)
            .child(preset);
        if selected {
            tile = tile.bg(theme::SURFACE_ACTIVE);
        }
        choices = choices.child(editable(tile, draft.saving, cx, move |d| {
            d.emoji = preset.to_owned();
        }));
    }
    let input = field(InputSlot::Emoji, false, draft.saving, cx).w(px(80.0));
    setting("Emoji", None, choices.child(input), narrow, bump)
}

fn letters_row(draft: &ProjectSettingsDraft, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let count = draft.monogram.trim().chars().count();
    let control = row()
        .gap(px(12.0))
        .child(
            components::metadata(
                theme::size::CHROME_SMALL + bump,
                format!("{count} of {MAX_ICON_MONOGRAM_CHARS}"),
            )
            .flex_none(),
        )
        .child(field(InputSlot::Monogram, false, draft.saving, cx).w(px(80.0)));
    setting("Letters", None, control, false, bump)
}

fn color_row(
    draft: &ProjectSettingsDraft,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let mut swatches = row().flex_wrap().gap(px(6.0));
    for color in ProjectColor::ALL {
        let chosen = (draft.color == color).then(|| theme::INK.hsla());
        let tile = tile_button(format!("project-settings-color-{}", color.key()), chosen)
            .size(px(24.0))
            .tooltip(components::text_tooltip(color.label()))
            .child(div().size(px(12.0)).rounded_full().bg(color.swatch()));
        swatches = swatches.child(editable(tile, draft.saving, cx, move |d| d.color = color));
    }
    setting("Color", None, swatches, narrow, bump)
}

pub(super) fn render_icon(
    draft: &ProjectSettingsDraft,
    favicon_note: Option<&'static str>,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let modes = MODE_OPTIONS.map(|(id, label, mode)| {
        let segment = components::segment(id, label, draft.mode == mode)
            .debug_selector(move || id.to_owned());
        editable(segment, draft.saving, cx, move |d| d.mode = mode)
    });
    let mut rows: Vec<AnyElement> = vec![
        setting("Show", None, components::segmented(modes), false, bump).into_any_element(),
        match draft.mode {
            ProjectIconMode::AutoFavicon => favicon_row(draft, favicon_note, narrow, bump, cx),
            ProjectIconMode::Lucide => icon_row(draft, bump, cx),
            ProjectIconMode::Emoji => emoji_row(draft, narrow, bump, cx),
            ProjectIconMode::Monogram => letters_row(draft, bump, cx),
        }
        .into_any_element(),
    ];
    // A favicon keeps its own colors, so there is nothing to pick for it.
    if draft.mode != ProjectIconMode::AutoFavicon {
        rows.push(color_row(draft, narrow, bump, cx).into_any_element());
    }
    section("ICON", rows_card(rows))
}
