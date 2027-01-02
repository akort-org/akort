//! Settings search: live values that agree with their pages, the keyboard, deep links and the ways in.

#[path = "settings_search/counting_client.rs"]
mod counting_client;
#[path = "settings_search/support.rs"]
mod support;

use std::sync::Arc;

use akort_client::ConnectionState;
use akort_client::shadow::atlas::{ACCOUNT_CODEX_STUDIO, ENV_LOCAL, PROJECT_ATLAS};
use akort_gpui::session::{
    BackgroundHost, BackgroundMode, ManagementView, SettingsAnchor, SettingsPage, TrayIcon,
    WORKFLOW_STAGES,
};
use akort_gpui::v1;
use akort_gpui::views::routing::{UsageBy, cached_mcp_servers_for_session, models_rows};
use akort_gpui::views::settings::{
    SearchEntry, SearchGroup, SearchTarget, model_approval_rule, update_banner_summary,
};
use gpui::{TestAppContext, px};
use support::{Shell, leak};

fn anchor_of(entry: &SearchEntry) -> (SettingsPage, Option<SettingsAnchor>) {
    match &entry.target {
        SearchTarget::Setting { page, anchor, .. } => (page.clone(), anchor.clone()),
        other => panic!("{} leaves Settings: {other:?}", entry.id),
    }
}

#[gpui::test]
fn quota_shows_the_account_in_trouble_first_with_live_values(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.search("quota");
    let lines: Vec<String> = shell
        .found("quota")
        .into_iter()
        .flat_map(|(group, entries)| {
            entries.into_iter().map(move |entry| {
                let value = entry.value.unwrap_or_else(|| entry.keys.join(" ").into());
                format!(
                    "{} | {} | {} | {value}",
                    group.label(),
                    entry.title,
                    entry.location
                )
            })
        })
        .collect();
    let expected = [
        "ACCOUNTS | Codex Studio is out of quota | Accounts / Codex | Resets in 2h 25m",
        "ACCOUNTS | Quota left on each account | Accounts | 6 of 7 ready",
        "MODELS | Switch models when quota runs out | Models / Implementer | On",
        "MODELS | Switch models when quota runs out | Models / Lead | On",
        "MODELS | Switch models when quota runs out | Models / Reviewer | On",
        "MODELS | Keep quota free for Claude Opus | Models / Implementer | 20%",
        "ELSEWHERE | Usage by account | Usage | Opens Usage",
        "ELSEWHERE | Switch model or account in this thread | Live courier tracking | Ctrl+M",
    ];
    assert_eq!(lines, expected);
    assert!(shell.has("8 results for “quota”"));
    assert_eq!(shell.marked(), format!("account-{ACCOUNT_CODEX_STUDIO}"));
}

#[gpui::test]
fn values_agree_with_the_pages(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.search("quota");
    let session = shell.h.session.entity_id();

    let rows = shell.act(|s, cx| models_rows(s, 880.0, cx));
    for row in rows {
        let chain = shell.value(&format!("role-{}-chain", row.role_key));
        assert_eq!(chain, Some(row.chain), "{}", row.role_key);
    }
    let index = shell.index();
    let rules = index
        .iter()
        .filter(|e| e.title.starts_with("Ask first before"));
    let mut checked = 0;
    for entry in rules {
        let (_, anchor) = anchor_of(entry);
        let Some(SettingsAnchor::RoleModel { role, model }) = anchor else {
            panic!("{} names its rule", entry.id);
        };
        let shown = shell.act(|s, cx| model_approval_rule(s, &role, &model, cx));
        let ask = shown.values().expect("a loaded rule").ask_first;
        assert_eq!(entry.value.as_deref(), Some(if ask { "On" } else { "Off" }));
        checked += 1;
    }
    assert!(checked >= 10, "{checked} rules");

    let tracked = shell.value("github-tracked").expect("a count");
    let pairing = shell.value("browser-pairing").expect("a state");
    let servers = cached_mcp_servers_for_session(session).expect("loaded servers");
    assert!(!servers.is_empty());
    for server in &servers {
        let value = shell.value(&format!("mcp-{}", server.server_key));
        assert_eq!(
            value.as_deref(),
            Some(if server.enabled { "On" } else { "Off" })
        );
    }
    shell.show(SettingsPage::Tools);
    assert!(shell.has(format!("settings-forge-tracked:{tracked}")));
    assert!(shell.has(format!("settings-bridge-status:{pairing}")));

    let updates = shell.value("app-updates").expect("a state");
    assert_eq!(
        updates,
        shell.read(|s| update_banner_summary(s.update_status()).badge)
    );
    shell.show(SettingsPage::App);
    assert!(shell.has(format!("settings-update-status:{updates}")));

    shell.show(SettingsPage::Keyboard);
    let shortcuts = shell.index();
    let shortcuts = shortcuts.iter().filter(|e| e.id.starts_with("shortcut-"));
    for entry in shortcuts {
        assert!(!entry.keys.is_empty(), "{}", entry.id);
        assert!(shell.has(format!("shortcut:{}:{}", entry.title, entry.keys.join(" "))));
    }
}

#[gpui::test]
fn the_background_setting_is_found_only_where_it_exists(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    let found = |shell: &mut Shell, text: &str| {
        let groups = shell.found(text);
        let mut entries = groups.into_iter().flat_map(|(_, entries)| entries);
        entries.any(|entry| entry.id == "app-background")
    };
    assert!(!found(&mut shell, "tray"));
    shell.act(|s, cx| {
        s.background = Some(BackgroundMode::new(true));
        cx.notify();
    });
    for text in ["tray", "taskbar", "quit", "close", "daemon", "keep running"] {
        assert!(found(&mut shell, text), "{text}");
    }
    assert_eq!(shell.value("app-background").as_deref(), Some("On"));
    let tray = TrayIcon::Visible;
    shell.act(|s, cx| {
        s.set_background_host(BackgroundHost::Managed { tray }, cx);
        s.set_keep_running(false, cx);
    });
    assert_eq!(shell.value("app-background").as_deref(), Some("Off"));
    let section = SettingsAnchor::Section("background");
    let entry = shell.entry("app-background");
    assert_eq!(anchor_of(&entry), (SettingsPage::App, Some(section)));
}

#[gpui::test]
fn values_follow_what_changes(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.search("quota");
    assert_eq!(shell.value("app-sidebar").as_deref(), Some("On"));
    shell.act(|s, cx| s.toggle_sidebar(cx));
    assert_eq!(shell.value("app-sidebar").as_deref(), Some("Off"));

    let id = format!("project-{PROJECT_ATLAS}");
    assert_eq!(
        shell.value(&format!("{id}-archive")).as_deref(),
        Some("Not archived")
    );
    let account = format!("account-{ACCOUNT_CODEX_STUDIO}");
    shell.edit(|snapshot| {
        let atlas = Arc::make_mut(&mut snapshot.projects).get_mut(PROJECT_ATLAS);
        let settings = atlas.expect("Atlas").settings.get_or_insert_default();
        settings.archived = true;
        settings.tracked_folders = vec![v1::TrackedFolder::default(); 3];
        settings.icon = Some(v1::ProjectIcon {
            kind: Some(v1::project_icon::Kind::Emoji(
                v1::ProjectIconEmoji::default(),
            )),
        });
        let accounts = Arc::make_mut(&mut snapshot.accounts);
        let studio = accounts
            .get_mut(ACCOUNT_CODEX_STUDIO)
            .expect("Codex Studio");
        studio.status = Some(v1::AccountLifecycleStatus::AccountStatusDisabled as i32);
        studio.pending_status = None;
        // This computer is offline by the connection alone, the others by their mark alone.
        for (id, env) in Arc::make_mut(&mut snapshot.environments) {
            env.stale_since = (id != ENV_LOCAL).then(Default::default);
        }
        snapshot.connection = ConnectionState::Reconnecting { attempt: 1 };
    });
    assert_eq!(
        shell.value(&format!("{id}-archive")).as_deref(),
        Some("Archived")
    );
    assert_eq!(
        shell.value(&format!("{id}-folders")).as_deref(),
        Some("3 of 128")
    );
    assert_eq!(shell.value(&format!("{id}-icon")).as_deref(), Some("Emoji"));
    let studio = shell.entry(&account);
    assert_eq!(studio.title, "Codex Studio");
    assert_eq!(studio.value.as_deref(), Some("Turned off"));
    let machines = shell.index();
    let machines: Vec<_> = machines
        .iter()
        .filter(|e| e.id.starts_with("machine-"))
        .collect();
    assert!(!machines.is_empty());
    assert!(
        machines
            .iter()
            .all(|e| e.value.as_deref() == Some("Offline"))
    );
    // A page that is open does the same: Codex says it, and the summary counts it.
    shell.show(SettingsPage::Accounts);
    let ready = shell.value("accounts-quota").expect("a count");
    assert_eq!(ready, "6 of 7 ready");
    assert!(shell.has("accounts-summary:6 of 7 accounts ready. Codex Studio is turned off."));
}

#[gpui::test]
fn the_workflow_stages_are_found_by_every_name_they_have(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    let words = ["workflow", "orchestration", "opt out", "direct"];
    let names = WORKFLOW_STAGES.map(|stage| stage.name);
    for text in words.into_iter().chain(names) {
        let found = shell.ids(text);
        assert!(found.contains(&"workflow-stages".to_owned()), "{text}");
    }
    let value = |shell: &mut Shell| shell.value("workflow-stages");
    assert_eq!(value(&mut shell).as_deref(), Some("All 6 on"));
    shell.act(|s, cx| {
        s.set_workflow_stage_enabled("Spec", false, cx);
        s.set_workflow_stage_enabled("Ship", false, cx);
    });
    assert_eq!(value(&mut shell).as_deref(), Some("4 of 6 on"));
}

#[gpui::test]
fn unknown_values_are_not_guessed(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.act(|s, cx| {
        let snapshot = Arc::make_mut(&mut s.snapshot);
        snapshot.update_status = None;
        Arc::make_mut(&mut snapshot.model_approval_policies).clear();
        cx.notify();
    });
    for id in [
        "app-auto-check",
        "app-auto-download",
        "app-channel",
        "app-wait",
        "app-revision",
    ] {
        assert_eq!(shell.value(id).as_deref(), Some("Not loaded"), "{id}");
    }
    assert_eq!(shell.value("tools-mcp"), None);
    assert_eq!(shell.value("machines-devices"), None);
    let rules = |shell: &mut Shell| {
        let index = shell.index();
        index
            .iter()
            .filter(|e| e.title.starts_with("Keep quota free"))
            .count()
    };
    assert_eq!(
        rules(&mut shell),
        0,
        "a rule is listed once its value is known"
    );
    shell.search("quota");
    assert!(rules(&mut shell) >= 10, "and then without another key");
    assert!(shell.has("settings-result-role-implementer-keep-claude-opus:20%"));
    assert!(shell.value("tools-mcp").is_some() && shell.value("machines-devices").is_some());
}

#[gpui::test]
fn the_best_match_is_first(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.search("quota");
    for (query, first) in [
        ("models", "page-models"),
        ("App", "page-app"),
        ("add account", "accounts-add"),
        ("beta", "app-channel"),
        ("ATLAS", &format!("project-{PROJECT_ATLAS}")),
        ("atlas folders", &format!("project-{PROJECT_ATLAS}-folders")),
        (
            "keep free opus implementer",
            "role-implementer-keep-claude-opus",
        ),
        ("ctrl+k", "shortcut-Command palette"),
        ("usage", "usage-thread"),
        ("sidebar labels", "app-sidebar"),
        ("académie", ""),
    ] {
        let found = shell.ids(query);
        assert_eq!(
            found.first().map_or("", String::as_str),
            first,
            "{query}: {found:?}"
        );
    }
    let named = shell.ids("quota tester");
    assert!(named.contains(&"role-tester-quota".to_owned()), "{named:?}");
}

#[gpui::test]
fn what_does_not_work_yet_is_never_found(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.search("quota");
    for hidden in [
        "dark mode",
        "sync",
        "own server",
        "guidelines",
        "connect a machine",
        "tailscale",
        "remove device",
        "move thread",
        "resets soonest",
        "one account",
        "model returns errors",
        "offline local",
        "developer",
        "fault simulator",
    ] {
        assert_eq!(shell.ids(hidden), [""; 0], "{hidden}");
    }
    shell.search("sync");
    assert!(shell.has("settings-results-none") && shell.has("No results for “sync”"));
    assert!(!shell.has("settings-results-hints"));
    shell.press("enter");
    assert_eq!(shell.query(), "sync", "Enter has nothing to open");
    shell.act(|s, _| s.dev_mode = true);
    assert_eq!(shell.ids("developer"), ["app-developer"]);
}

#[gpui::test]
fn up_and_down_cross_groups_and_stay_in_view(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.resize(1512.0, 420.0);
    shell.search("quota");
    let ids = shell.ids("quota");
    assert_eq!(shell.marked(), ids[0]);
    let mut walk: Vec<(&str, usize)> = (1..ids.len()).map(|at| ("down", at)).collect();
    walk.push(("down", 0));
    walk.extend((0..ids.len()).rev().map(|at| ("up", at)));
    for (key, at) in walk {
        shell.press(key);
        assert_eq!(shell.marked(), ids[at], "{key} to {at}");
        let view = shell.bounds("settings-scroll");
        let row = shell.bounds(format!("settings-result-{}", ids[at]));
        assert!(
            row.top() >= view.top() && row.bottom() <= view.bottom(),
            "{key} to {at}: {row:?} in {view:?}"
        );
    }
    assert!(shell.typing(), "the field keeps the keyboard");
    shell.press("down down");
    shell.type_text(" lead");
    assert_eq!(
        shell.marked(),
        "role-lead-quota",
        "a new search starts at the top"
    );

    // A click beside the rows takes the focus, and the hinted keys still work.
    shell.search("quota");
    shell.click("settings-results-hints");
    shell.press("down enter");
    assert_eq!(shell.page(), Some(SettingsPage::Accounts));
    assert_eq!(shell.query(), "");
}

#[gpui::test]
fn enter_and_a_click_open_one_setting_of_every_group(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    let atlas = SettingsPage::Project(PROJECT_ATLAS.to_owned());
    let section = SettingsAnchor::Section;
    let implementer_opus = SettingsAnchor::RoleModel {
        role: "implementer".to_owned(),
        model: "claude-opus".to_owned(),
    };
    let codex = SettingsPage::Provider("codex".to_owned());
    let studio = SettingsAnchor::Account(ACCOUNT_CODEX_STUDIO.to_owned());
    let cases = [
        (
            "codex studio",
            format!("account-{ACCOUNT_CODEX_STUDIO}"),
            codex,
            studio,
            None,
        ),
        (
            "keep quota opus implementer",
            "role-implementer-keep-claude-opus".to_owned(),
            SettingsPage::Models,
            implementer_opus,
            Some("models-open-implementer"),
        ),
        (
            "verify",
            "workflow-stages".to_owned(),
            SettingsPage::Models,
            SettingsAnchor::WorkflowStages,
            Some("workflow-stages"),
        ),
        (
            "wait for running",
            "app-wait".to_owned(),
            SettingsPage::App,
            section("advanced"),
            Some("settings-update-grace"),
        ),
        (
            "command palette",
            "shortcut-Command palette".to_owned(),
            SettingsPage::Keyboard,
            section("Command palette"),
            None,
        ),
        (
            "github credential",
            "github-credential".to_owned(),
            SettingsPage::Tools,
            section("github"),
            Some("settings-forge-generate"),
        ),
        (
            "devices",
            "machines-devices".to_owned(),
            SettingsPage::Machines,
            section("devices"),
            None,
        ),
        (
            "atlas folders",
            format!("project-{PROJECT_ATLAS}-folders"),
            atlas,
            section("folders"),
            None,
        ),
    ];
    for by_click in [false, true] {
        for (query, id, page, anchor, open) in &cases {
            shell.search(query);
            if by_click {
                shell.click(format!("settings-result-{id}"));
            } else {
                assert_eq!(shell.marked(), *id);
                shell.press("enter");
            }
            shell.drive();
            assert_eq!(shell.page().as_ref(), Some(page), "{query}");
            assert_eq!(shell.anchor().as_ref(), Some(anchor), "{query}");
            assert_eq!(shell.query(), "", "{query}");
            assert!(!shell.typing() && !shell.has("settings-results"), "{query}");
            assert!(shell.has("settings-anchor"), "{query} is outlined");
            if let Some(open) = open {
                assert!(shell.has(*open), "{query} opens {open}");
            }
        }
    }
}

#[gpui::test]
fn results_elsewhere_do_what_they_say(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.search("usage by account");
    shell.press("enter");
    assert_eq!(shell.page(), None);
    let open = |s: &akort_gpui::session::DesktopSession| s.active_management;
    assert_eq!(shell.read(open), Some(ManagementView::Usage));
    let usage = shell.entry("usage-account").target;
    assert_eq!(usage, SearchTarget::Usage(UsageBy::Account));

    for (query, view) in [
        ("docs", ManagementView::Docs),
        ("schedules", ManagementView::Schedules),
    ] {
        shell.show(SettingsPage::App);
        shell.search(query);
        shell.press("enter");
        assert_eq!(shell.read(open), Some(view), "{query}");
    }

    shell.show(SettingsPage::App);
    shell.search("switch model or account in");
    shell.press("enter");
    assert!(shell.read(|s| s.route_picker_open && s.settings_query.is_empty()));
    shell.press("escape");
    assert_eq!(shell.page(), Some(SettingsPage::App));
    shell.search("new thread");
    shell.click("settings-result-new-thread");
    assert!(shell.read(|s| s.new_thread_popover_open));
    shell.press("escape");
    shell.search("import");
    shell.press("enter");
    assert!(shell.read(|s| s.import_modal_open));
}

#[gpui::test]
fn escape_closes_what_covers_the_search_before_the_search(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.search("quota");
    shell.press("ctrl-k");
    assert!(shell.read(|s| s.command_palette_open));
    shell.press("escape");
    assert!(!shell.read(|s| s.command_palette_open));
    assert_eq!(shell.query(), "quota", "the search was behind the palette");
    shell.press("ctrl-m");
    assert!(shell.read(|s| s.route_picker_open));
    shell.press("escape");
    assert!(!shell.read(|s| s.route_picker_open));
    assert_eq!(shell.query(), "quota");
    shell.act(|s, cx| s.toggle_account_popover(cx));
    shell.press("escape");
    assert!(!shell.read(|s| s.account_popover_open));
    assert_eq!(shell.query(), "quota");

    shell.press("escape");
    assert_eq!(shell.query(), "");
    assert_eq!(shell.page(), Some(SettingsPage::Accounts));
    shell.press("escape");
    assert_eq!(shell.page(), None);
}

#[gpui::test]
fn the_palette_finds_single_settings(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.press("escape");
    assert_eq!(shell.page(), None);
    shell.press("ctrl-k");
    shell.type_text("keep free opus implementer");
    shell.drive();
    shell.press("enter");
    shell.drive();
    assert_eq!(shell.page(), Some(SettingsPage::Models));
    assert!(!shell.read(|s| s.command_palette_open));
    assert!(shell.has("models-open-implementer") && shell.has("settings-anchor"));

    shell.press("escape ctrl-k");
    shell.type_text("release channel");
    shell.press("down up enter");
    assert_eq!(shell.page(), Some(SettingsPage::App));
    assert_eq!(shell.anchor(), Some(SettingsAnchor::Section("updates")));

    shell.press("escape ctrl-k");
    shell.type_text("new thread");
    shell.press("enter");
    assert!(shell.read(|s| s.new_thread_popover_open), "a command wins");
}

#[gpui::test]
fn a_folded_sidebar_opens_for_the_search_only(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.press("ctrl-b");
    let folded = |shell: &mut Shell| {
        let width = shell.bounds("settings-rail").size.width;
        assert_eq!(width == px(60.0), shell.read(|s| s.sidebar_collapsed));
        width == px(60.0)
    };
    assert!(folded(&mut shell));

    shell.search("sidebar labels");
    assert!(!folded(&mut shell) && shell.typing());
    assert_eq!(
        shell.value("app-sidebar").as_deref(),
        Some("Off"),
        "it is only open for the search"
    );
    shell.press("enter");
    assert_eq!(shell.page(), Some(SettingsPage::App));
    assert!(folded(&mut shell), "after a result");

    shell.search("quota");
    shell.press("escape");
    assert_eq!(shell.query(), "");
    assert!(folded(&mut shell), "after Escape");
    assert_eq!(shell.page(), Some(SettingsPage::App));

    shell.press("/");
    assert!(!folded(&mut shell));
    shell.click("settings-nav-models");
    assert!(folded(&mut shell), "after another page");

    shell.click("settings-search");
    assert!(!folded(&mut shell) && shell.typing());
    shell.press("escape");
    assert_eq!(shell.page(), None);
    assert!(shell.read(|s| s.sidebar_collapsed), "after leaving");

    shell.press("ctrl-b ctrl-, /");
    shell.press("escape");
    assert!(!shell.read(|s| s.sidebar_collapsed), "it was open before");
}

#[gpui::test]
fn a_narrow_window_searches_from_the_drawer_and_reads_at_full_width(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.resize(620.0, 960.0);
    assert!(!shell.has("settings-search"));
    shell.press("/");
    assert!(shell.read(|s| s.drawer_open) && shell.typing());
    assert!(shell.has("settings-rail"));

    shell.type_text("quot");
    assert!(!shell.read(|s| s.drawer_open), "the results take its place");
    shell.type_text("a");
    assert_eq!(shell.query(), "quota", "typing goes on in the same field");
    shell.drive();
    let field = shell.bounds("settings-search");
    let results = shell.bounds("settings-results");
    assert_eq!(
        (field.left(), field.right()),
        (results.left(), results.right())
    );
    for id in shell.ids("quota") {
        let row = shell.bounds(format!("settings-result-{id}"));
        assert!(
            row.left() >= px(0.0) && row.right() <= px(620.0),
            "{id}: {row:?}"
        );
    }

    shell.press("backspace backspace backspace backspace backspace");
    assert!(shell.read(|s| s.drawer_open) && shell.typing());
    shell.type_text("beta");
    shell.click("settings-search-clear");
    assert!(shell.read(|s| s.drawer_open) && shell.typing());
    shell.type_text("beta");
    shell.press("enter");
    assert_eq!(shell.page(), Some(SettingsPage::App));
    assert!(!shell.read(|s| s.drawer_open) && shell.has("settings-anchor"));

    shell.press("/");
    shell.type_text("quota");
    shell.click(format!("settings-result-account-{ACCOUNT_CODEX_STUDIO}"));
    assert_eq!(
        shell.page(),
        Some(SettingsPage::Provider("codex".to_owned()))
    );
    shell.press("/");
    shell.type_text("quota");
    shell.press("escape");
    assert_eq!(shell.query(), "");
    assert!(!shell.read(|s| s.drawer_open));
    shell.press("escape");
    assert_eq!(shell.page(), None);
}

#[gpui::test]
fn typing_asks_the_host_once(cx: &mut TestAppContext) {
    const METHODS: [&str; 4] = [
        "list_fallback_entries",
        "get_model_approval_policy",
        "list_mcp_servers",
        "list_devices",
    ];
    let mut shell = Shell::open(cx);
    shell.drive();
    let host = shell.count_requests();
    shell.press("/");
    for key in ["q", "u", "o", "t", "a"] {
        shell.type_text(key);
        shell.drive();
    }
    let sent = || METHODS.map(|method| host.calls(method));
    let once = sent();
    // Five roles have an order, with ten models between them.
    assert_eq!(once, [5, 10, 1, 1]);
    for _ in 0..3 {
        shell.search("models");
        shell.press("down down up");
        shell.search("quota implementer");
    }
    assert_eq!(sent(), once);
}

#[gpui::test]
fn a_large_workspace_is_counted_but_not_drawn_whole(cx: &mut TestAppContext) {
    const PROJECTS: usize = 200;
    const ACCOUNTS: usize = 50;
    let mut shell = Shell::open(cx);
    shell.search("quota");
    shell.press("escape");
    shell.edit(|snapshot| {
        let projects = Arc::make_mut(&mut snapshot.projects);
        let (_, project) = projects.first_key_value().expect("a project");
        let project = project.clone();
        for n in projects.len()..PROJECTS {
            let mut copy = project.clone();
            let id = format!("proj-{n:03}");
            copy.name = format!("Project {n:03}");
            copy.r#ref.get_or_insert_default().id.clone_from(&id);
            projects.insert(id, copy);
        }
        let accounts = Arc::make_mut(&mut snapshot.accounts);
        let account = accounts[ACCOUNT_CODEX_STUDIO].clone();
        for n in accounts.len()..ACCOUNTS {
            let mut copy = account.clone();
            copy.label = format!("Team {n:03}");
            accounts.insert(format!("acct-{n:03}"), copy);
        }
    });
    shell.type_text("folders");
    let index = shell.index().len();
    assert!(index > 4 * PROJECTS + ACCOUNTS, "{index} entries");
    let folders = shell.found("folders");
    assert_eq!(folders[0].0, SearchGroup::Projects);
    assert_eq!(folders[0].1.len(), PROJECTS);
    assert!(shell.has(format!("{PROJECTS} results for “folders”")));
    assert!(shell.has("settings-results-more-projects"));
    let last = &folders[0].1[PROJECTS - 1].id;
    assert!(!shell.has(format!("settings-result-{last}")));
    shell.type_text(" 199");
    assert!(shell.has(leak("settings-result-project-proj-199-folders")));

    let started = std::time::Instant::now();
    const TIMES: u32 = 20;
    for _ in 0..TIMES {
        assert!(!shell.found("quota").is_empty());
    }
    let each = started.elapsed() / TIMES;
    println!("{index} entries, {each:?} for one search of them");
    assert!(each.as_millis() < 100, "{each:?} for one search");
}

#[gpui::test]
fn project_memory_limit_is_indexed_and_follows_changes(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    let id = format!("project-{PROJECT_ATLAS}-memory");
    assert_eq!(shell.value(&id).as_deref(), Some("No limit"));

    let found = shell.ids("atlas memory");
    assert_eq!(found.first().map(String::as_str), Some(id.as_str()));
    let entry = shell.entry(&id);
    assert_eq!(
        anchor_of(&entry),
        (
            SettingsPage::Project(PROJECT_ATLAS.to_owned()),
            Some(SettingsAnchor::Section("memory"))
        )
    );

    shell.edit(|snapshot| {
        let atlas = Arc::make_mut(&mut snapshot.projects).get_mut(PROJECT_ATLAS);
        let settings = atlas.expect("Atlas").settings.get_or_insert_default();
        settings.memory_max_mib = 26 * 1024;
    });
    assert_eq!(shell.value(&id).as_deref(), Some("26 GB"));

    shell.search("atlas memory");
    shell.press("enter");
    shell.drive();
    assert_eq!(
        shell.page(),
        Some(SettingsPage::Project(PROJECT_ATLAS.to_owned()))
    );
    assert_eq!(shell.anchor(), Some(SettingsAnchor::Section("memory")));
    assert!(shell.has("settings-anchor"));
}
