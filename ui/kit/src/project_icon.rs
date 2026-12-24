//! Curated project icon list and OLED project icon/favicon/monogram tile renderer.

use std::sync::Arc;

use gpui::{
    Div, FontWeight, ImageSource, ObjectFit, ParentElement, RenderImage, SharedString, Styled,
    StyledImage as _, div, img, px, svg,
};

use crate::assets::ICONS;
use crate::components;
use crate::project_palette::ProjectColor;
use crate::theme;
use crate::v1;

pub const PROJECT_ICON_NAMES: &[&str] = &[
    "folder",
    "folder-git-2",
    "code-xml",
    "file-code",
    "file-json",
    "file-text",
    "git-branch",
    "git-fork",
    "git-merge",
    "git-pull-request",
    "cpu",
    "brain-circuit",
    "layers",
    "blocks",
    "box",
    "shapes",
    "workflow",
    "orbit",
    "network",
    "monitor",
    "wrench",
    "zap",
    "shield-check",
    "flask-conical",
    "telescope",
    "drafting-compass",
    "radar",
    "flag",
    "activity",
    "grid-2x2",
    "table-properties",
    "moon",
];

pub fn icon_exists(name: &str) -> bool {
    let path = format!("icons/{name}.svg");
    ICONS
        .binary_search_by_key(&path.as_str(), |(key, _)| *key)
        .is_ok()
}

pub fn icon_path_safe(name: &str) -> SharedString {
    if icon_exists(name) {
        components::icon_path(name)
    } else {
        components::icon_path("folder")
    }
}

pub fn project_monogram(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "P".to_owned())
}

pub fn project_wants_favicon(settings: Option<&v1::ProjectSettings>) -> bool {
    settings
        .and_then(|s| s.icon.as_ref())
        .and_then(|i| i.kind.as_ref())
        .is_none()
}

pub fn render_project_icon(
    name: &str,
    settings: Option<&v1::ProjectSettings>,
    cached_favicon: Option<Arc<RenderImage>>,
    size_px: f32,
) -> Div {
    let radius = (size_px * 0.25).clamp(4.0, 8.0);
    let base = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(size_px))
        .rounded(px(radius))
        .border_1()
        .text_color(theme::INK)
        .overflow_hidden();

    if let Some(kind) = settings
        .and_then(|s| s.icon.as_ref())
        .and_then(|i| i.kind.as_ref())
    {
        return match kind {
            v1::project_icon::Kind::Lucide(l) => {
                let color = ProjectColor::from_key(&l.color).unwrap_or_default();
                let glyph_px = (size_px * 0.6).clamp(11.0, 22.0);
                base.bg(color.tile_bg())
                    .border_color(color.tile_border())
                    .child(
                        svg()
                            .path(icon_path_safe(&l.name))
                            .size(px(glyph_px))
                            .text_color(color.swatch().hsla())
                            .flex_none(),
                    )
            }
            v1::project_icon::Kind::Emoji(e) => {
                let color = ProjectColor::from_key(&e.color).unwrap_or_default();
                let text_px = (size_px * 0.58).clamp(11.0, 22.0);
                base.bg(color.tile_bg())
                    .border_color(color.tile_border())
                    .text_size(px(text_px))
                    .child(e.emoji.clone())
            }
            v1::project_icon::Kind::Monogram(m) => {
                let color = ProjectColor::from_key(&m.color).unwrap_or_default();
                let trimmed = m.text.trim();
                let display = if trimmed.is_empty() {
                    project_monogram(name)
                } else {
                    trimmed.to_uppercase()
                };
                let char_count = display.chars().count();
                let scale = match char_count {
                    0 | 1 => 0.54,
                    2 => 0.44,
                    _ => 0.35,
                };
                let text_px = (size_px * scale).clamp(8.0, 18.0);
                base.bg(color.tile_bg())
                    .border_color(color.tile_border())
                    .font_family(theme::FONT_SANS)
                    .text_size(px(text_px))
                    .font_weight(FontWeight::BOLD)
                    .text_color(color.swatch())
                    .child(display)
            }
        };
    }

    if let Some(img_handle) = cached_favicon {
        let inner_px = (size_px - 4.0).max(8.0);
        return base.bg(theme::RAISED).border_color(theme::CARD_EDGE).child(
            img(ImageSource::from(img_handle))
                .size(px(inner_px))
                .object_fit(ObjectFit::Contain),
        );
    }

    let text_px = (size_px * 0.52).clamp(10.0, 16.0);
    base.bg(theme::RAISED)
        .border_color(theme::CARD_EDGE)
        .font_family(theme::FONT_SANS)
        .text_size(px(text_px))
        .font_weight(FontWeight::SEMIBOLD)
        .child(project_monogram(name))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use gpui::AssetSource;

    use super::*;
    use crate::assets::AkortAssets;

    #[test]
    fn curated_project_icons_exist_and_are_unique() {
        let assets = AkortAssets;
        let mut seen = HashSet::with_capacity(PROJECT_ICON_NAMES.len());
        assert!(PROJECT_ICON_NAMES.len() >= 24);
        for &name in PROJECT_ICON_NAMES {
            assert!(seen.insert(name), "duplicate project icon: {name}");
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing project icon asset: {path}"
            );
            assert!(icon_exists(name), "icon_exists returned false for {name}");
        }
    }

    #[test]
    fn an_emoji_tile_sets_its_own_text_color() {
        let settings = v1::ProjectSettings {
            icon: Some(v1::ProjectIcon {
                kind: Some(v1::project_icon::Kind::Emoji(v1::ProjectIconEmoji {
                    emoji: "⚡".to_owned(),
                    color: "blue".to_owned(),
                })),
            }),
            ..Default::default()
        };
        let mut tile = render_project_icon("Atlas", Some(&settings), None, 40.0);
        assert_eq!(tile.style().text.color, Some(theme::INK.hsla()));
    }

    #[test]
    fn safe_icon_path_falls_back_to_folder() {
        assert_eq!(icon_path_safe("orbit").as_ref(), "icons/orbit.svg");
        assert_eq!(icon_path_safe("nonexistent").as_ref(), "icons/folder.svg");
        assert_eq!(icon_path_safe("../secret").as_ref(), "icons/folder.svg");
    }

    #[test]
    fn monogram_and_favicon_preference() {
        assert_eq!(project_monogram("Acme Core"), "A");
        assert_eq!(project_monogram("  42-app"), "4");
        assert_eq!(project_monogram(""), "P");
        assert_eq!(project_monogram("---"), "P");

        assert!(project_wants_favicon(None));
        assert!(project_wants_favicon(Some(&v1::ProjectSettings::default())));
        let with_lucide = v1::ProjectSettings {
            icon: Some(v1::ProjectIcon {
                kind: Some(v1::project_icon::Kind::Lucide(v1::ProjectIconLucide {
                    name: "folder".to_owned(),
                    color: "blue".to_owned(),
                })),
            }),
            ..Default::default()
        };
        assert!(!project_wants_favicon(Some(&with_lucide)));
    }
}
