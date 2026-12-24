//! The header of Settings: where the page is, and what its changes apply to.

use gpui::{
    AnyElement, ClickEvent, Context, Div, ElementId, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::layout::{LayoutMode, LayoutRects};
use akort_ui_kit::theme;
use akort_ui_session::session::{DesktopSession, SettingsPage};
use akort_ui_settings::settings::page::page_name;

/// Below this header width the scope shows only what it names.
const FULL_SCOPE_MIN_W: f32 = 640.0;
const RETURN_MAX_W: f32 = 200.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Crumb {
    pub(crate) label: String,
    /// The page a click opens; `None` for the page on screen and for groups without a page.
    pub(crate) opens: Option<SettingsPage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingsHeader {
    pub(crate) crumbs: Vec<Crumb>,
    /// What changes on this page apply to, such as "This Mac".
    pub(crate) scope: String,
    scope_icon: &'static str,
    pub(crate) return_to: String,
}

impl SettingsHeader {
    pub(crate) fn of(session: &DesktopSession) -> Self {
        let page = &session.settings_page;
        let (scope, scope_icon) = match page {
            SettingsPage::App | SettingsPage::Keyboard => ("this app".to_owned(), "settings"),
            SettingsPage::Project(id) => (session.project_name(id), "folder"),
            _ => (host_name(session), "monitor"),
        };
        Self {
            crumbs: crumbs(session),
            scope,
            scope_icon,
            return_to: session.settings_return_name(),
        }
    }
}

fn host_name(session: &DesktopSession) -> String {
    let snapshot = &session.snapshot;
    let host = snapshot.environments.get(&snapshot.environment_id);
    host.map(|host| host.name.trim())
        .filter(|name| !name.is_empty())
        .unwrap_or("this machine")
        .to_owned()
}

fn crumbs(session: &DesktopSession) -> Vec<Crumb> {
    let crumb = |label: String, opens| Crumb { label, opens };
    let page = &session.settings_page;
    let mut crumbs = vec![crumb("Settings".to_owned(), Some(SettingsPage::Accounts))];
    if session.settings_searching() {
        crumbs.push(crumb("Search".to_owned(), None));
        return crumbs;
    }
    let section = page.section();
    if matches!(page, SettingsPage::Project(_)) {
        crumbs.push(crumb("Projects".to_owned(), None));
    } else if section != *page {
        crumbs.push(crumb(page_name(session, &section), Some(section)));
    }
    crumbs.push(crumb(page_name(session, page), None));
    crumbs
}

/// The breadcrumb, after the way back where no sidebar shows it.
pub(super) fn render_crumbs(
    header: &SettingsHeader,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let size = theme::size::NODE_TITLE + layout.type_bump;
    let mut trail = div()
        .debug_selector(|| "settings-breadcrumb".to_owned())
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap(px(8.0));
    if layout.mode == LayoutMode::Portrait {
        trail = trail.child(render_return(&header.return_to, cx));
    }
    let last = header.crumbs.len().saturating_sub(1);
    for (ix, crumb) in header.crumbs.iter().enumerate() {
        if ix > 0 {
            trail = trail.child(components::text(size, theme::DISABLED, "/").flex_none());
        }
        let current = ix == last;
        let color = if current { theme::INK } else { theme::MUTED };
        let label = components::text(size, color, crumb.label.clone());
        let id = SharedString::from(format!("settings-crumb-{ix}"));
        let selector = id.clone();
        let label = label
            .id(ElementId::from(id))
            .debug_selector(move || selector.to_string());
        trail = trail.child(match crumb.opens.clone() {
            Some(page) => label
                .flex_none()
                .cursor_pointer()
                .hover(|s| s.text_color(theme::INK))
                .on_click(
                    cx.listener(move |s, _: &ClickEvent, _, cx| s.open_settings(page.clone(), cx)),
                ),
            None if current => label.min_w_0().truncate().font_weight(FontWeight::MEDIUM),
            None => label.flex_none(),
        });
    }
    trail
}

fn render_return(name: &str, cx: &mut Context<DesktopSession>) -> AnyElement {
    components::ghost_button("chrome-settings-return", "")
        .debug_selector(|| "chrome-settings-return".to_owned())
        .max_w(px(RETURN_MAX_W))
        .min_w_0()
        .child(components::icon("arrow-left", 13.0, theme::MUTED))
        .child(div().min_w_0().truncate().child(name.to_owned()))
        .tooltip(components::tooltip_with_shortcut(
            format!("Back to {name}"),
            "Esc",
        ))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.close_settings(cx)))
        .into_any_element()
}

pub(super) fn render_scope(header: &SettingsHeader, width: f32, bump: f32) -> AnyElement {
    let label = if width < FULL_SCOPE_MIN_W {
        header.scope.clone()
    } else {
        format!("Applies to {}", header.scope)
    };
    div()
        .debug_selector(|| "settings-scope".to_owned())
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(6.0))
        .max_w(px(280.0))
        .child(components::icon(header.scope_icon, 13.0, theme::MUTED))
        .child(
            components::metadata(theme::size::CHROME_SMALL + bump, label)
                .min_w_0()
                .truncate(),
        )
        .into_any_element()
}
