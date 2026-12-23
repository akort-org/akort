//! Embedded Lucide SVG icon assets implementing `gpui::AssetSource`.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

/// Compile-time embedded Lucide SVG icons, sorted by asset path for binary search.
pub const ICONS: &[(&str, &[u8])] = &[
    (
        "icons/activity.svg",
        include_bytes!("../../../assets/icons/activity.svg"),
    ),
    (
        "icons/archive.svg",
        include_bytes!("../../../assets/icons/archive.svg"),
    ),
    (
        "icons/arrow-down.svg",
        include_bytes!("../../../assets/icons/arrow-down.svg"),
    ),
    (
        "icons/arrow-left-right.svg",
        include_bytes!("../../../assets/icons/arrow-left-right.svg"),
    ),
    (
        "icons/arrow-left.svg",
        include_bytes!("../../../assets/icons/arrow-left.svg"),
    ),
    (
        "icons/arrow-right.svg",
        include_bytes!("../../../assets/icons/arrow-right.svg"),
    ),
    (
        "icons/arrow-up-right.svg",
        include_bytes!("../../../assets/icons/arrow-up-right.svg"),
    ),
    (
        "icons/arrow-up.svg",
        include_bytes!("../../../assets/icons/arrow-up.svg"),
    ),
    (
        "icons/ban.svg",
        include_bytes!("../../../assets/icons/ban.svg"),
    ),
    (
        "icons/battery-full.svg",
        include_bytes!("../../../assets/icons/battery-full.svg"),
    ),
    (
        "icons/bell.svg",
        include_bytes!("../../../assets/icons/bell.svg"),
    ),
    (
        "icons/blocks.svg",
        include_bytes!("../../../assets/icons/blocks.svg"),
    ),
    (
        "icons/box.svg",
        include_bytes!("../../../assets/icons/box.svg"),
    ),
    (
        "icons/brain-circuit.svg",
        include_bytes!("../../../assets/icons/brain-circuit.svg"),
    ),
    (
        "icons/check.svg",
        include_bytes!("../../../assets/icons/check.svg"),
    ),
    (
        "icons/chevron-down.svg",
        include_bytes!("../../../assets/icons/chevron-down.svg"),
    ),
    (
        "icons/chevron-left.svg",
        include_bytes!("../../../assets/icons/chevron-left.svg"),
    ),
    (
        "icons/chevron-right.svg",
        include_bytes!("../../../assets/icons/chevron-right.svg"),
    ),
    (
        "icons/chevron-up.svg",
        include_bytes!("../../../assets/icons/chevron-up.svg"),
    ),
    (
        "icons/circle-check.svg",
        include_bytes!("../../../assets/icons/circle-check.svg"),
    ),
    (
        "icons/circle-dot.svg",
        include_bytes!("../../../assets/icons/circle-dot.svg"),
    ),
    (
        "icons/circle-x.svg",
        include_bytes!("../../../assets/icons/circle-x.svg"),
    ),
    (
        "icons/circle.svg",
        include_bytes!("../../../assets/icons/circle.svg"),
    ),
    (
        "icons/clipboard-check.svg",
        include_bytes!("../../../assets/icons/clipboard-check.svg"),
    ),
    (
        "icons/clock.svg",
        include_bytes!("../../../assets/icons/clock.svg"),
    ),
    (
        "icons/code-xml.svg",
        include_bytes!("../../../assets/icons/code-xml.svg"),
    ),
    (
        "icons/corner-down-left.svg",
        include_bytes!("../../../assets/icons/corner-down-left.svg"),
    ),
    (
        "icons/cpu.svg",
        include_bytes!("../../../assets/icons/cpu.svg"),
    ),
    (
        "icons/diamond-plus.svg",
        include_bytes!("../../../assets/icons/diamond-plus.svg"),
    ),
    (
        "icons/drafting-compass.svg",
        include_bytes!("../../../assets/icons/drafting-compass.svg"),
    ),
    (
        "icons/ellipsis.svg",
        include_bytes!("../../../assets/icons/ellipsis.svg"),
    ),
    (
        "icons/external-link.svg",
        include_bytes!("../../../assets/icons/external-link.svg"),
    ),
    (
        "icons/file-code.svg",
        include_bytes!("../../../assets/icons/file-code.svg"),
    ),
    (
        "icons/file-diff.svg",
        include_bytes!("../../../assets/icons/file-diff.svg"),
    ),
    (
        "icons/file-json.svg",
        include_bytes!("../../../assets/icons/file-json.svg"),
    ),
    (
        "icons/file-plus.svg",
        include_bytes!("../../../assets/icons/file-plus.svg"),
    ),
    (
        "icons/file-text.svg",
        include_bytes!("../../../assets/icons/file-text.svg"),
    ),
    (
        "icons/film.svg",
        include_bytes!("../../../assets/icons/film.svg"),
    ),
    (
        "icons/flag.svg",
        include_bytes!("../../../assets/icons/flag.svg"),
    ),
    (
        "icons/flask-conical.svg",
        include_bytes!("../../../assets/icons/flask-conical.svg"),
    ),
    (
        "icons/focus.svg",
        include_bytes!("../../../assets/icons/focus.svg"),
    ),
    (
        "icons/folder-git-2.svg",
        include_bytes!("../../../assets/icons/folder-git-2.svg"),
    ),
    (
        "icons/folder.svg",
        include_bytes!("../../../assets/icons/folder.svg"),
    ),
    (
        "icons/git-branch.svg",
        include_bytes!("../../../assets/icons/git-branch.svg"),
    ),
    (
        "icons/git-compare.svg",
        include_bytes!("../../../assets/icons/git-compare.svg"),
    ),
    (
        "icons/git-fork.svg",
        include_bytes!("../../../assets/icons/git-fork.svg"),
    ),
    (
        "icons/git-merge.svg",
        include_bytes!("../../../assets/icons/git-merge.svg"),
    ),
    (
        "icons/git-pull-request.svg",
        include_bytes!("../../../assets/icons/git-pull-request.svg"),
    ),
    (
        "icons/grid-2x2.svg",
        include_bytes!("../../../assets/icons/grid-2x2.svg"),
    ),
    (
        "icons/grip-vertical.svg",
        include_bytes!("../../../assets/icons/grip-vertical.svg"),
    ),
    (
        "icons/house.svg",
        include_bytes!("../../../assets/icons/house.svg"),
    ),
    (
        "icons/inbox.svg",
        include_bytes!("../../../assets/icons/inbox.svg"),
    ),
    (
        "icons/info.svg",
        include_bytes!("../../../assets/icons/info.svg"),
    ),
    (
        "icons/keyboard.svg",
        include_bytes!("../../../assets/icons/keyboard.svg"),
    ),
    (
        "icons/layers.svg",
        include_bytes!("../../../assets/icons/layers.svg"),
    ),
    (
        "icons/link.svg",
        include_bytes!("../../../assets/icons/link.svg"),
    ),
    (
        "icons/list-checks.svg",
        include_bytes!("../../../assets/icons/list-checks.svg"),
    ),
    (
        "icons/list-filter.svg",
        include_bytes!("../../../assets/icons/list-filter.svg"),
    ),
    (
        "icons/list-ordered.svg",
        include_bytes!("../../../assets/icons/list-ordered.svg"),
    ),
    (
        "icons/list-plus.svg",
        include_bytes!("../../../assets/icons/list-plus.svg"),
    ),
    (
        "icons/loader.svg",
        include_bytes!("../../../assets/icons/loader.svg"),
    ),
    (
        "icons/lock-open.svg",
        include_bytes!("../../../assets/icons/lock-open.svg"),
    ),
    (
        "icons/logs.svg",
        include_bytes!("../../../assets/icons/logs.svg"),
    ),
    (
        "icons/maximize-2.svg",
        include_bytes!("../../../assets/icons/maximize-2.svg"),
    ),
    (
        "icons/message-square.svg",
        include_bytes!("../../../assets/icons/message-square.svg"),
    ),
    (
        "icons/messages-square.svg",
        include_bytes!("../../../assets/icons/messages-square.svg"),
    ),
    (
        "icons/minus.svg",
        include_bytes!("../../../assets/icons/minus.svg"),
    ),
    (
        "icons/monitor-dot.svg",
        include_bytes!("../../../assets/icons/monitor-dot.svg"),
    ),
    (
        "icons/monitor.svg",
        include_bytes!("../../../assets/icons/monitor.svg"),
    ),
    (
        "icons/moon.svg",
        include_bytes!("../../../assets/icons/moon.svg"),
    ),
    (
        "icons/network.svg",
        include_bytes!("../../../assets/icons/network.svg"),
    ),
    (
        "icons/orbit.svg",
        include_bytes!("../../../assets/icons/orbit.svg"),
    ),
    (
        "icons/panel-left.svg",
        include_bytes!("../../../assets/icons/panel-left.svg"),
    ),
    (
        "icons/panel-right-open.svg",
        include_bytes!("../../../assets/icons/panel-right-open.svg"),
    ),
    (
        "icons/panel-right.svg",
        include_bytes!("../../../assets/icons/panel-right.svg"),
    ),
    (
        "icons/paperclip.svg",
        include_bytes!("../../../assets/icons/paperclip.svg"),
    ),
    (
        "icons/pause.svg",
        include_bytes!("../../../assets/icons/pause.svg"),
    ),
    (
        "icons/pencil.svg",
        include_bytes!("../../../assets/icons/pencil.svg"),
    ),
    (
        "icons/pin.svg",
        include_bytes!("../../../assets/icons/pin.svg"),
    ),
    (
        "icons/play.svg",
        include_bytes!("../../../assets/icons/play.svg"),
    ),
    (
        "icons/plus.svg",
        include_bytes!("../../../assets/icons/plus.svg"),
    ),
    (
        "icons/power.svg",
        include_bytes!("../../../assets/icons/power.svg"),
    ),
    (
        "icons/qr-code.svg",
        include_bytes!("../../../assets/icons/qr-code.svg"),
    ),
    (
        "icons/quote.svg",
        include_bytes!("../../../assets/icons/quote.svg"),
    ),
    (
        "icons/radar.svg",
        include_bytes!("../../../assets/icons/radar.svg"),
    ),
    (
        "icons/rotate-ccw.svg",
        include_bytes!("../../../assets/icons/rotate-ccw.svg"),
    ),
    (
        "icons/rotate-cw.svg",
        include_bytes!("../../../assets/icons/rotate-cw.svg"),
    ),
    (
        "icons/scan-eye.svg",
        include_bytes!("../../../assets/icons/scan-eye.svg"),
    ),
    (
        "icons/scan.svg",
        include_bytes!("../../../assets/icons/scan.svg"),
    ),
    (
        "icons/search.svg",
        include_bytes!("../../../assets/icons/search.svg"),
    ),
    (
        "icons/settings.svg",
        include_bytes!("../../../assets/icons/settings.svg"),
    ),
    (
        "icons/shapes.svg",
        include_bytes!("../../../assets/icons/shapes.svg"),
    ),
    (
        "icons/shield-check.svg",
        include_bytes!("../../../assets/icons/shield-check.svg"),
    ),
    (
        "icons/shuffle.svg",
        include_bytes!("../../../assets/icons/shuffle.svg"),
    ),
    (
        "icons/signal.svg",
        include_bytes!("../../../assets/icons/signal.svg"),
    ),
    (
        "icons/sliders-horizontal.svg",
        include_bytes!("../../../assets/icons/sliders-horizontal.svg"),
    ),
    (
        "icons/square-check.svg",
        include_bytes!("../../../assets/icons/square-check.svg"),
    ),
    (
        "icons/square.svg",
        include_bytes!("../../../assets/icons/square.svg"),
    ),
    (
        "icons/table-properties.svg",
        include_bytes!("../../../assets/icons/table-properties.svg"),
    ),
    (
        "icons/telescope.svg",
        include_bytes!("../../../assets/icons/telescope.svg"),
    ),
    (
        "icons/trash.svg",
        include_bytes!("../../../assets/icons/trash.svg"),
    ),
    (
        "icons/triangle-alert.svg",
        include_bytes!("../../../assets/icons/triangle-alert.svg"),
    ),
    (
        "icons/triangle.svg",
        include_bytes!("../../../assets/icons/triangle.svg"),
    ),
    (
        "icons/unplug.svg",
        include_bytes!("../../../assets/icons/unplug.svg"),
    ),
    (
        "icons/user-round.svg",
        include_bytes!("../../../assets/icons/user-round.svg"),
    ),
    (
        "icons/wifi.svg",
        include_bytes!("../../../assets/icons/wifi.svg"),
    ),
    (
        "icons/workflow.svg",
        include_bytes!("../../../assets/icons/workflow.svg"),
    ),
    (
        "icons/wrench.svg",
        include_bytes!("../../../assets/icons/wrench.svg"),
    ),
    ("icons/x.svg", include_bytes!("../../../assets/icons/x.svg")),
    (
        "icons/zap.svg",
        include_bytes!("../../../assets/icons/zap.svg"),
    ),
];

/// GPUI asset source serving the bundled Lucide SVG icon set.
#[derive(Debug, Default, Clone, Copy)]
pub struct AkortAssets;

impl AssetSource for AkortAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let normalized = path.trim_start_matches('/');
        Ok(ICONS
            .binary_search_by_key(&normalized, |(key, _)| *key)
            .ok()
            .map(|idx| Cow::Borrowed(ICONS[idx].1)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let prefix = path.trim_start_matches('/');
        Ok(ICONS
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, _)| SharedString::from(*key))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn all_icons_embedded_sorted_unique_and_valid_svg() {
        assert_eq!(ICONS.len(), 110);
        assert!(
            ICONS.windows(2).all(|w| w[0].0 < w[1].0),
            "ICONS must be strictly sorted for binary search"
        );

        let mut seen = HashSet::with_capacity(ICONS.len());
        let assets = AkortAssets;
        for &(path, _) in ICONS {
            assert!(seen.insert(path), "duplicate icon path: {path}");
            let bytes = assets
                .load(path)
                .expect("load should succeed")
                .unwrap_or_else(|| panic!("missing icon: {path}"));
            assert!(!bytes.is_empty(), "empty icon: {path}");
            let text = std::str::from_utf8(&bytes)
                .unwrap_or_else(|e| panic!("non-UTF-8 icon {path}: {e}"));
            assert!(text.starts_with("<svg "), "invalid svg header: {path}");
            assert!(
                text.trim_end().ends_with("</svg>"),
                "missing closing tag: {path}"
            );
        }
    }

    #[test]
    fn load_handles_leading_slash_and_unknown_paths() {
        let assets = AkortAssets;
        assert!(assets.load("icons/orbit.svg").unwrap().is_some());
        assert!(assets.load("/icons/orbit.svg").unwrap().is_some());
        assert!(assets.load("icons/does-not-exist.svg").unwrap().is_none());
        assert!(assets.load("").unwrap().is_none());
    }

    #[test]
    fn list_filters_by_prefix() {
        let assets = AkortAssets;
        assert_eq!(assets.list("icons/").unwrap().len(), 110);
        assert_eq!(assets.list("/icons/").unwrap().len(), 110);
        assert_eq!(assets.list("icons/arrow-").unwrap().len(), 6);
        assert!(assets.list("fonts/").unwrap().is_empty());
    }
}
