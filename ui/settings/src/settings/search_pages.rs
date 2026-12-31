//! Settings search: App, Keyboard, Tools, Machines, Projects, and what is outside Settings.

use gpui::{Action, Context, SharedString};

use super::search_index::{SearchEntry, SearchGroup, SearchTarget};
use super::search_routing::on_off;
use super::updates::PolicyView;
use super::{
    app, app_advanced, backend_info_row, bridge, forge, keyboard, search_field,
    update_banner_summary, worker_safety,
};
use crate::environments;
use crate::project_settings::project_facts;
use crate::routing::{
    McpServerRow, UsageBy, cached_mcp_servers_for_session, mcp_pending_toggles_for_session,
    search_facts,
};
use crate::v1;
use akort_ui_kit::shortcuts::{NewThread, OpenRoutePicker, root_keybindings, shift_chord};
use akort_ui_session::project_index::project_index;
use akort_ui_session::request_text::active_browser_tab_bindings;
use akort_ui_session::session::{DesktopSession, SettingsPage};

const NOT_LOADED: &str = "Not loaded";

fn page_entry(
    group: SearchGroup,
    id: &'static str,
    title: &'static str,
    page: SettingsPage,
) -> SearchEntry {
    SearchEntry::new(group, id, title, "Settings", SearchTarget::page(page))
}

pub(super) fn app(
    session: &DesktopSession,
    entries: &mut Vec<SearchEntry>,
    cx: &mut Context<DesktopSession>,
) {
    let row = |id: &'static str, title: &'static str, location: &'static str, target| {
        SearchEntry::new(SearchGroup::App, id, title, location, target)
    };
    let section = |id| SearchTarget::section(SettingsPage::App, id);
    let advanced = |key| SearchTarget::inside(SettingsPage::App, "advanced", key);
    let policy = PolicyView::of(session, cx).current;
    let policy = policy.as_ref();
    let switch = |on: Option<bool>| on.map_or(NOT_LOADED, on_off);
    let channel = policy.map_or(NOT_LOADED, |policy| {
        let channel = policy.channel.and_then(|raw| raw.try_into().ok());
        match channel {
            Some(v1::UpdateChannel::Stable) => "Stable",
            Some(v1::UpdateChannel::Beta) => "Beta",
            _ => "Unknown",
        }
    });
    let folded = session.sidebar_collapsed || search_field::is_unfolded(session.entity_id, cx);
    let revision = app_advanced::source_revision(session);
    let revision = revision.map_or_else(str::to_owned, |full| app_advanced::short_revision(&full));
    entries.extend([
        page_entry(SearchGroup::App, "page-app", "App", SettingsPage::App)
            .synonyms("general preferences"),
        row(
            "app-theme",
            "Theme",
            "App / Appearance",
            section("appearance"),
        )
        .value(akort_ui_kit::theme::active().label())
        .synonyms("appearance color dark oled graphite midnight ember"),
        row(
            "app-sidebar",
            "Show sidebar labels",
            "App / Layout",
            section("layout"),
        )
        .value(on_off(!folded))
        .synonyms("rail collapse fold icons"),
        row(
            "app-split",
            "Portrait split",
            "App / Layout",
            section("layout"),
        )
        .value(app::split_text(session))
        .synonyms("reset layout panel chat divider"),
        row(
            "app-updates",
            "Updates",
            "App / Updates",
            section("updates"),
        )
        .value(update_banner_summary(session.update_status()).badge)
        .synonyms("version check now download install restart upgrade release"),
        row(
            "app-auto-check",
            "Check for updates automatically",
            "App / Updates",
            section("updates"),
        )
        .value(switch(policy.map(|p| p.auto_check))),
        row(
            "app-auto-download",
            "Download updates automatically",
            "App / Updates",
            section("updates"),
        )
        .value(switch(policy.map(|p| p.auto_stage))),
        row(
            "app-channel",
            "Release channel",
            "App / Updates",
            section("updates"),
        )
        .value(channel)
        .synonyms("stable beta early versions"),
        row(
            "app-wait",
            "Wait for running agents",
            "App / Advanced",
            advanced("settings-update-wait"),
        )
        .value(app_advanced::wait_text(policy))
        .synonyms("host update grace longest drain"),
        row(
            "app-revision",
            "Source revision",
            "App / Advanced",
            advanced("settings-update-revision"),
        )
        .value(revision)
        .synonyms("commit sha build version"),
    ]);
    if let Some(background) = session.background {
        entries.push(
            row(
                "app-background",
                app::KEEP_RUNNING,
                "App / Background",
                section("background"),
            )
            .value(on_off(background.outlives_window()))
            .synonyms("tray taskbar quit close background daemon"),
        );
    }
    if let Some(containment) = session.worker_containment {
        entries.push(
            row(
                "app-agent-safety",
                worker_safety::RUN_WITHOUT_SANDBOX,
                "App / Agent safety",
                section("agent-safety"),
            )
            .value(on_off(containment.is_on(session.background_host())))
            .synonyms("containment isolation security trust macos"),
        );
    }
    if let Some((_, backend)) = backend_info_row(session.dev_mode, &session.backend_label) {
        entries.push(
            row(
                "app-developer",
                "Developer",
                "App / Advanced",
                advanced("settings-developer"),
            )
            .value(backend)
            .synonyms("backend environment id thread id fault simulator"),
        );
    }
}

pub(super) fn keyboard(entries: &mut Vec<SearchEntry>) {
    let page = SettingsPage::Keyboard;
    entries.push(
        page_entry(
            SearchGroup::Keyboard,
            "page-keyboard",
            "Keyboard",
            page.clone(),
        )
        .synonyms("shortcuts keys hotkeys bindings"),
    );
    entries.extend(keyboard::listed_shortcuts().into_iter().map(|shortcut| {
        SearchEntry::new(
            SearchGroup::Keyboard,
            format!("shortcut-{}", shortcut.label),
            shortcut.label,
            "Keyboard",
            SearchTarget::section(page.clone(), shortcut.label),
        )
        .synonyms(format!("shortcut key {}", shortcut.keys.join(" ")))
        .keys(shortcut.keys)
    }));
}

fn server_value(server: &McpServerRow, updating: bool) -> &'static str {
    match server.state_label {
        _ if updating => "Updating",
        "Error" => "Error",
        "Unknown" => "Unknown",
        _ => on_off(server.enabled),
    }
}

pub(super) fn tools(
    session: &DesktopSession,
    entries: &mut Vec<SearchEntry>,
    cx: &mut Context<DesktopSession>,
) {
    let row = |id: SharedString, title: SharedString, location: &'static str, target| {
        SearchEntry::new(SearchGroup::Tools, id, title, location, target)
    };
    let section = |id| SearchTarget::section(SettingsPage::Tools, id);
    let inside = |id, key| SearchTarget::inside(SettingsPage::Tools, id, key);
    let servers = cached_mcp_servers_for_session(session.entity_id);
    let count = servers.as_ref().map(|servers| match servers.len() {
        0 => "None".to_owned(),
        1 => "1 server".to_owned(),
        n => format!("{n} servers"),
    });
    entries.push(
        page_entry(
            SearchGroup::Tools,
            "page-tools",
            "Tools",
            SettingsPage::Tools,
        )
        .synonyms("integrations connections"),
    );
    entries.push(
        row(
            "tools-mcp".into(),
            "MCP servers".into(),
            "Tools",
            section("mcp"),
        )
        .known_value(count)
        .synonyms("tools integrations"),
    );
    let pending = mcp_pending_toggles_for_session(session.entity_id);
    for server in servers.into_iter().flatten() {
        let updating = pending.contains(&server.server_key);
        entries.push(
            row(
                format!("mcp-{}", server.server_key).into(),
                server.label.clone().into(),
                "Tools / MCP servers",
                section("mcp"),
            )
            .value(server_value(&server, updating))
            .synonyms("tool server"),
        );
    }
    let facts = bridge::bridge_facts(session.entity_id, cx);
    let tabs = active_browser_tab_bindings(&session.snapshot).len();
    let browser = "Tools / Browser extension";
    entries.extend([
        row(
            "browser-pairing".into(),
            "Browser pairing".into(),
            browser,
            section("browser"),
        )
        .value(facts.pairing)
        .synonyms("chrome extension access token create replace remove"),
        row(
            "browser-tabs".into(),
            "Tabs shared now".into(),
            browser,
            section("browser"),
        )
        .value(tabs.to_string()),
        row(
            "browser-expiry".into(),
            "Access expires after".into(),
            browser,
            section("browser"),
        )
        .value(facts.expires_after)
        .synonyms("token expiry hours days"),
        row(
            "browser-profile".into(),
            "Browser profile".into(),
            browser,
            inside("browser", "settings-bridge-advanced"),
        )
        .value(facts.profile)
        .synonyms("token id file"),
        row(
            "github-tracked".into(),
            "Pull requests tracked".into(),
            "Tools / GitHub",
            section("github"),
        )
        .value(forge::tracked_count(session).to_string())
        .synonyms("prs git"),
        row(
            "github-credential".into(),
            "GitHub credential".into(),
            "Tools / GitHub",
            inside("github", "settings-forge-advanced"),
        )
        .value(forge::CREDENTIAL_NOTE)
        .synonyms("token location command sign in"),
    ]);
}

pub(super) fn machines(
    session: &DesktopSession,
    entries: &mut Vec<SearchEntry>,
    cx: &mut Context<DesktopSession>,
) {
    let group = SearchGroup::Machines;
    entries.push(
        page_entry(group, "page-machines", "Machines", SettingsPage::Machines)
            .synonyms("computers hosts environments"),
    );
    for (id, env) in session.snapshot.environments.iter() {
        let online = env.stale_since.is_none();
        entries.push(
            SearchEntry::new(
                group,
                format!("machine-{id}"),
                environments::machine_name(session, id),
                "Machines",
                SearchTarget::page(SettingsPage::Machine(id.clone())),
            )
            .value(if online { "Online" } else { "Offline" })
            .synonyms("machine computer host environment"),
        );
    }
    let devices = environments::paired_devices_count(session, cx);
    entries.push(
        SearchEntry::new(
            group,
            "machines-devices",
            "Devices that can open this workspace",
            "Machines",
            SearchTarget::section(SettingsPage::Machines, "devices"),
        )
        .known_value(devices.map(|count| match count {
            0 => "None".to_owned(),
            1 => "1 device".to_owned(),
            n => format!("{n} devices"),
        }))
        .synonyms("paired phone access"),
    );
}

pub(super) fn projects(
    session: &DesktopSession,
    entries: &mut Vec<SearchEntry>,
    cx: &Context<DesktopSession>,
) {
    let index = project_index(session);
    let listed = index.active.iter().chain(&index.archived);
    for project in listed.filter(|group| group.recorded).map(|g| &g.project) {
        let facts = project_facts(session, project, cx);
        let page = SettingsPage::Project(project.id.clone());
        let location = SharedString::from(format!("Projects / {}", project.name));
        let row = |setting: &'static str, title: &'static str| {
            SearchEntry::new(
                SearchGroup::Projects,
                format!("project-{}-{setting}", project.id),
                title,
                location.clone(),
                SearchTarget::section(page.clone(), setting),
            )
        };
        entries.push(
            SearchEntry::new(
                SearchGroup::Projects,
                format!("project-{}", project.id),
                project.name.clone(),
                "Projects",
                SearchTarget::page(page.clone()),
            )
            .synonyms("project name rename"),
        );
        entries.push(
            row("icon", "Icon")
                .value(facts.icon)
                .synonyms("project favicon emoji letters color picture"),
        );
        entries.push(
            row("folders", "Folders")
                .value(facts.folders)
                .synonyms("project tracked directories paths repositories"),
        );
        entries.push(
            row("memory", "Memory limit")
                .value(facts.memory)
                .synonyms("project ram cgroup slow down at limit"),
        );
        entries.push(
            row("archive", "Archive project")
                .value(if facts.archived {
                    "Archived"
                } else {
                    "Not archived"
                })
                .synonyms("unarchive archived hide"),
        );
    }
}

pub(super) fn elsewhere(session: &DesktopSession, entries: &mut Vec<SearchEntry>) {
    const OUTSIDE: &str = "Outside Settings";
    let row = |id: &'static str, title: &'static str, location: SharedString, target| {
        SearchEntry::new(SearchGroup::Elsewhere, id, title, location, target)
    };
    let usage = |id, title, by| {
        row(id, title, "Usage".into(), SearchTarget::Usage(by)).value("Opens Usage")
    };
    let keys = |action: &dyn Action| -> Vec<SharedString> {
        keyboard::keys_of(&root_keybindings(), action)
            .into_iter()
            .collect()
    };
    entries.extend([
        usage("usage-thread", "Usage by thread", UsageBy::Thread)
            .synonyms("tokens spend cost savings report"),
        usage("usage-agent", "Usage by agent", UsageBy::Agent)
            .synonyms("tokens spend cost savings report"),
        usage("usage-account", "Usage by account", UsageBy::Account)
            .synonyms("quota tokens spend cost savings report"),
        usage("usage-provider", "Usage by provider", UsageBy::Provider)
            .synonyms("tokens spend cost savings report"),
    ]);
    if let Some((title, _)) = search_facts::thread(session) {
        entries.push(
            row(
                "switch-model",
                "Switch model or account in this thread",
                title.into(),
                SearchTarget::SwitchModel,
            )
            .keys(keys(&OpenRoutePicker))
            .synonyms("quota hand off change"),
        );
    }
    entries.extend([
        row(
            "new-thread",
            "New thread",
            OUTSIDE.into(),
            SearchTarget::NewThread,
        )
        .keys(keys(&NewThread))
        .synonyms("start create"),
        row("docs", "Docs", OUTSIDE.into(), SearchTarget::Docs)
            .keys(vec![shift_chord("D")])
            .synonyms("documents plans notes"),
        row(
            "schedules",
            "Schedules",
            OUTSIDE.into(),
            SearchTarget::Schedules,
        )
        .keys(vec![shift_chord("S")])
        .synonyms("scheduled automation recurring"),
        row(
            "import",
            "Import existing work",
            OUTSIDE.into(),
            SearchTarget::Import,
        )
        .keys(vec![shift_chord("I")])
        .synonyms("migrate history"),
    ]);
}
