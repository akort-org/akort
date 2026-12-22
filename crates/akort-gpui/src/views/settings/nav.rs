//! Section navigation and page frame shared by Settings, Routing and Environments.

use gpui::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};

use super::widgets::{col, row};
use crate::components;
use crate::layout::{LayoutMode, LayoutRects};
use crate::session::{DesktopSession, EnvTab, ManagementView, RoutingTab, SettingsTab};
use crate::theme::{self, radius};

pub(in crate::views) const NAV_W: f32 = 200.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::views) enum SettingsSection {
    General,
    Remote,
    Routing,
    Environments,
    Keyboard,
}

impl SettingsSection {
    pub(super) const ALL: [(Self, &'static str, &'static str); 5] = [
        (Self::General, "General", "settings"),
        (Self::Remote, "Account & remote", "user-round"),
        (Self::Routing, "Routing & accounts", "sliders-horizontal"),
        (Self::Environments, "Environments", "monitor"),
        (Self::Keyboard, "Keyboard", "keyboard"),
    ];

    pub(super) fn for_tab(tab: SettingsTab) -> Self {
        match tab {
            SettingsTab::General => Self::General,
            SettingsTab::Remote => Self::Remote,
            SettingsTab::Routing => Self::Routing,
            SettingsTab::Keyboard => Self::Keyboard,
        }
    }

    pub(super) fn open(self, session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
        match self {
            Self::General => open_settings_tab(session, SettingsTab::General, cx),
            Self::Remote => open_settings_tab(session, SettingsTab::Remote, cx),
            Self::Keyboard => open_settings_tab(session, SettingsTab::Keyboard, cx),
            Self::Routing => {
                session.open_management(Some(ManagementView::Routing(RoutingTab::Pools)), cx);
            }
            Self::Environments => {
                session.open_management(Some(ManagementView::Environments(EnvTab::Machines)), cx);
            }
        }
    }
}

/// Shows a Settings tab from anywhere; an open management page would otherwise stay on top of it.
pub(in crate::views) fn open_settings_tab(
    session: &mut DesktopSession,
    tab: SettingsTab,
    cx: &mut Context<DesktopSession>,
) {
    if session.active_management.is_some() {
        session.open_management(None, cx);
    }
    session.set_settings_tab(tab, cx);
    session.set_settings_open(true, cx);
}

/// Width left of the section nav for page content.
pub(in crate::views) fn content_width(layout: &LayoutRects) -> f32 {
    let area = layout.window.w - layout.rail.map_or(0.0, |r| r.w);
    if layout.mode == LayoutMode::Portrait {
        area
    } else {
        area - NAV_W
    }
}

/// The section nav (a tab row in portrait) with `body` beside or below it.
pub(in crate::views) fn settings_frame(
    active: SettingsSection,
    layout: &LayoutRects,
    body: impl IntoElement,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let portrait = layout.mode == LayoutMode::Portrait;
    let bump = layout.type_bump;
    let items = SettingsSection::ALL
        .into_iter()
        .map(|(section, label, icon_name)| {
            let is_active = section == active;
            let item = row()
                .id(SharedString::from(format!("settings-tab-{label}")))
                .flex_none()
                .gap(px(10.0))
                .h(px(36.0))
                .px(px(10.0))
                .rounded(px(radius::BTN))
                .cursor_pointer()
                .text_size(theme::type_px(theme::size::NODE_TITLE, bump))
                .font_weight(if is_active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if is_active { theme::INK } else { theme::MUTED })
                .child(components::icon(
                    icon_name,
                    14.0,
                    if is_active {
                        theme::INK
                    } else {
                        theme::TERTIARY
                    },
                ))
                .child(label)
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| section.open(s, cx)));
            if is_active {
                item.bg(theme::SURFACE_ACTIVE)
            } else {
                item.hover(|s| s.bg(theme::RAISED).text_color(theme::INK))
            }
        })
        .collect::<Vec<_>>();

    let content = col().flex_1().min_h_0().child(body);
    let frame = div()
        .flex()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS);
    if portrait {
        frame
            .flex_col()
            .child(
                row()
                    .flex_none()
                    .flex_wrap()
                    .gap(px(4.0))
                    .px(px(16.0))
                    .py(px(8.0))
                    .bg(theme::NAV)
                    .border_b_1()
                    .border_color(theme::HAIRLINE)
                    .children(items),
            )
            .child(content)
            .into_any_element()
    } else {
        frame
            .flex_row()
            .child(
                col()
                    .flex_none()
                    .w(px(NAV_W))
                    .h_full()
                    .gap(px(2.0))
                    .px(px(10.0))
                    .py(px(12.0))
                    .bg(theme::NAV)
                    .border_r_1()
                    .border_color(theme::HAIRLINE)
                    .children(items),
            )
            .child(content.h_full())
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect};
    use gpui::AppContext as _;

    use super::*;

    #[gpui::test]
    fn sections_open_from_any_page(cx: &mut gpui::TestAppContext) {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: "env-nav".to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-test".to_owned(),
            };
            let storage = Arc::new(MemoryDeviceStorage::new());
            let store = AkortStore::with_storage(connected.client.clone(), scope, storage);
            (store, connected.shadow)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(rt.clone(), store, shadow, "live", String::new(), false, cx)
        });
        for (from, _, _) in SettingsSection::ALL {
            for (to, label, _) in SettingsSection::ALL {
                session.update(cx, |s, cx| {
                    from.open(s, cx);
                    to.open(s, cx);
                    let shown = match s.visible_management() {
                        Some(ManagementView::Routing(_)) => SettingsSection::Routing,
                        Some(ManagementView::Environments(_)) => SettingsSection::Environments,
                        None if s.settings_open => SettingsSection::for_tab(s.settings_tab),
                        other => panic!("{label} left {other:?} on screen"),
                    };
                    assert_eq!(shown, to, "{label} must replace {from:?}");
                });
            }
        }
    }
}
