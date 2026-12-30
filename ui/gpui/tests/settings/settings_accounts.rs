//! Accounts: the table, its links and the pages behind MORE, on the demo day of the shadow host.

use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{
    ACCOUNT_ANTIGRAVITY_MAIN, ACCOUNT_CLAUDE_MAX, ACCOUNT_CLAUDE_TEAM, ACCOUNT_CODEX_STUDIO,
    ACCOUNT_CODEX_TEAM, ACCOUNT_NORTH, ACCOUNT_STUDIO_GPU, ENV_LOCAL,
};
use akort_client::{
    AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, StoreSnapshot, connect,
};
use akort_gpui::RootView;
use akort_gpui::session::{
    DesktopSession, ManagementView, SettingsAnchor, SettingsPage, bootstrap_store,
};
use akort_gpui::v1;
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{
    AppContext as _, Bounds, Entity, Modifiers, Pixels, ScrollDelta, ScrollEvent, TestAppContext,
    VisualTestContext, point, px, size,
};

const ACCOUNTS: [&str; 7] = [
    ACCOUNT_CLAUDE_MAX,
    ACCOUNT_CLAUDE_TEAM,
    ACCOUNT_NORTH,
    ACCOUNT_CODEX_TEAM,
    ACCOUNT_CODEX_STUDIO,
    ACCOUNT_ANTIGRAVITY_MAIN,
    ACCOUNT_STUDIO_GPU,
];

struct Shell {
    session: Entity<DesktopSession>,
    vcx: VisualTestContext,
}

impl Shell {
    fn open(cx: &mut TestAppContext, page: SettingsPage) -> Self {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::with_storage(
                connected.client.clone(),
                scope,
                Arc::new(MemoryDeviceStorage::new()),
            );
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (store, connected.shadow, mission_id)
        });
        cx.update(register_keybindings);
        let session = cx.new(|cx| {
            let mut s =
                DesktopSession::new(rt.clone(), store, shadow, "Shadow", mission_id, false, cx);
            s.projects_loaded = true;
            s
        });
        let (_root, vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let mut shell = Self {
            session,
            vcx: vcx.clone(),
        };
        shell.resize(1512.0, 960.0);
        shell.show(page);
        shell
    }

    fn resize(&mut self, w: f32, h: f32) {
        self.vcx.simulate_resize(size(px(w), px(h)));
        self.vcx.run_until_parked();
    }

    fn show(&mut self, page: SettingsPage) {
        self.session
            .update(&mut self.vcx, |s, cx| s.open_settings(page, cx));
        self.vcx.run_until_parked();
    }

    fn edit(&mut self, edit: impl FnOnce(&mut StoreSnapshot)) {
        self.session.update(&mut self.vcx, |s, cx| {
            let mut snapshot = (*s.snapshot).clone();
            edit(&mut snapshot);
            s.snapshot = Arc::new(snapshot);
            cx.notify();
        });
        self.vcx.run_until_parked();
    }

    fn has(&mut self, id: impl Into<String>) -> bool {
        self.vcx.debug_bounds(leak(id.into())).is_some()
    }

    fn bounds(&mut self, id: impl Into<String>) -> Bounds<Pixels> {
        let id = leak(id.into());
        self.vcx.debug_bounds(id).unwrap_or_else(|| panic!("{id}"))
    }

    fn click(&mut self, id: impl Into<String>) {
        let center = self.bounds(id).center();
        self.vcx.simulate_click(center, Modifiers::none());
        self.vcx.run_until_parked();
    }

    fn scroll_to_end(&mut self) {
        let position = self.bounds("settings-scroll").center();
        self.vcx.simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Pixels(point(px(0.0), px(-5000.0))),
            ..Default::default()
        });
        self.vcx.run_until_parked();
    }

    fn page(&self) -> Option<SettingsPage> {
        self.session.read_with(&self.vcx, |s, _| {
            s.settings_open.then(|| s.settings_page.clone())
        })
    }

    fn anchor(&self) -> Option<SettingsAnchor> {
        self.session
            .read_with(&self.vcx, |s, _| s.settings_anchor.clone())
    }

    fn assert_inside_the_page(&mut self, id: String) {
        let page = self.bounds("settings-scroll");
        let bounds = self.bounds(id.clone());
        assert!(
            bounds.left() >= page.left() && bounds.right() <= page.right(),
            "{id}: {bounds:?} in {page:?}"
        );
    }
}

/// Takes away the accounts of the one provider that then has none.
fn without_antigravity_accounts(shell: &mut Shell) {
    shell.edit(|snapshot| {
        Arc::make_mut(&mut snapshot.accounts).remove(ACCOUNT_ANTIGRAVITY_MAIN);
        Arc::make_mut(&mut snapshot.account_sources).remove(ACCOUNT_ANTIGRAVITY_MAIN);
    });
}

fn leak(id: String) -> &'static str {
    Box::leak(id.into_boxed_str())
}

fn provider(key: &str) -> SettingsPage {
    SettingsPage::Provider(key.to_owned())
}

#[gpui::test]
fn the_table_groups_accounts_and_says_what_each_one_has_left(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx, SettingsPage::Accounts);
    let mut last = px(0.0);
    for id in ACCOUNTS {
        let row = shell.bounds(format!("accounts-row-{id}"));
        assert!(row.top() >= last, "{id} stands with its provider");
        last = row.bottom();
    }
    let last = shell.bounds(format!("accounts-row-{ACCOUNT_STUDIO_GPU}"));
    let empty_opencode = shell.bounds("accounts-provider-opencode");
    assert!(
        empty_opencode.top() >= last.bottom(),
        "providers without accounts follow"
    );
    for cell in [
        "accounts-quota-codex-north:38% used",
        "accounts-quota-codex-studio:100% used",
        "accounts-quota-local-v1-studio:3 of 4 slots",
        "accounts-resets-codex-north:in 3h 13m",
        "accounts-resets-codex-studio:in 2h 25m",
        "accounts-resets-local-v1-studio:—",
        "accounts-state-codex-north:Active",
        "accounts-state-codex-studio:Out of quota",
        "accounts-summary:6 of 7 accounts ready. Codex Studio is out of quota for another 2h 25m.",
    ] {
        assert!(shell.has(cell), "{cell}");
    }

    without_antigravity_accounts(&mut shell);
    let last = shell.bounds(format!("accounts-row-{ACCOUNT_STUDIO_GPU}"));
    let empty = shell.bounds("accounts-provider-antigravity");
    assert!(empty.top() >= last.bottom(), "providers without one follow");
}

#[gpui::test]
fn the_reset_counts_down_while_the_page_is_open(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx, SettingsPage::Accounts);
    assert!(shell.has("accounts-resets-codex-studio:in 2h 25m"));
    for _ in 0..61 {
        shell.vcx.executor().advance_clock(Duration::from_secs(1));
        shell.vcx.run_until_parked();
    }
    assert!(shell.has("accounts-resets-codex-studio:in 2h 24m"));
    assert!(shell.has(
        "accounts-summary:6 of 7 accounts ready. Codex Studio is out of quota for another 2h 24m."
    ));
}

#[gpui::test]
fn an_unmeasured_quota_has_no_bar_and_no_number(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx, SettingsPage::Accounts);
    let id = ACCOUNT_ANTIGRAVITY_MAIN;
    assert!(shell.has(format!("accounts-quota-{id}:Not reported")));
    assert!(!shell.has(format!("accounts-quota-bar-{id}")));
    assert!(shell.has(format!("accounts-quota-bar-{ACCOUNT_NORTH}")));
}

#[gpui::test]
fn a_row_opens_its_provider_at_that_account(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx, SettingsPage::Accounts);
    shell.click(format!("accounts-row-{ACCOUNT_CODEX_STUDIO}"));
    assert_eq!(shell.page(), Some(provider("codex")));
    assert_eq!(
        shell.anchor(),
        Some(SettingsAnchor::Account(ACCOUNT_CODEX_STUDIO.to_owned()))
    );
    assert!(shell.has("settings-anchor"));
}

#[gpui::test]
fn adding_starts_open_or_with_the_provider_that_has_no_accounts(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx, SettingsPage::Accounts);
    shell.click("accounts-add");
    assert_eq!(shell.page(), Some(SettingsPage::AddAccount(None)));
    shell.show(SettingsPage::Accounts);
    without_antigravity_accounts(&mut shell);
    shell.click("accounts-add-antigravity");
    assert_eq!(
        shell.page(),
        Some(SettingsPage::AddAccount(Some("antigravity".to_owned())))
    );
    shell.show(SettingsPage::Accounts);
    let row = shell.bounds("accounts-provider-antigravity");
    let beside_the_button = point(row.left() + px(40.0), row.center().y);
    shell
        .vcx
        .simulate_click(beside_the_button, Modifiers::none());
    shell.vcx.run_until_parked();
    assert_eq!(shell.page(), Some(provider("antigravity")));
}

#[gpui::test]
fn every_link_under_more_opens_its_page(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx, SettingsPage::Accounts);
    for (link, page) in [
        ("accounts-compare", SettingsPage::CompareProviders),
        ("accounts-other", SettingsPage::OtherProviders),
    ] {
        shell.click(link);
        assert_eq!(shell.page(), Some(page), "{link}");
        shell.show(SettingsPage::Accounts);
    }
    shell.click("accounts-usage");
    assert_eq!(shell.page(), None);
    let management = shell
        .session
        .read_with(&shell.vcx, |s, _| s.active_management);
    assert_eq!(management, Some(ManagementView::Usage));
}

#[gpui::test]
fn with_no_accounts_the_page_offers_the_first_one(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx, SettingsPage::Accounts);
    shell.edit(|snapshot| {
        snapshot.accounts = Arc::default();
        snapshot.account_sources = Arc::default();
        snapshot.quotas = Arc::default();
    });
    assert!(shell.has("accounts-empty") && !shell.has("accounts-table"));
    assert!(shell.has("accounts-summary:"));
    assert!(shell.has("accounts-compare"));
    shell.click("first-account-codex");
    assert_eq!(
        shell.page(),
        Some(SettingsPage::AddAccount(Some("codex".to_owned())))
    );
}

/// One test, because the filter, the selection and Show all are shared by the whole process.
#[gpui::test]
fn compare_filters_expands_and_explains(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx, SettingsPage::CompareProviders);
    let row = |key: &str| format!("matrix-row-{key}");
    assert!(shell.has(row("claude")) && shell.has(row("cursor")));
    assert!(!shell.has(row("pi")), "the list starts short");
    shell.scroll_to_end();
    shell.click("matrix-show-all");
    assert!(shell.has(row("pi")));

    shell.show(SettingsPage::Accounts);
    shell.show(SettingsPage::CompareProviders);
    for (filter, shown, hidden) in [
        ("Connected", "docs-bot", "cursor"),
        ("Custom", "lab-runner", "claude"),
        ("Available", "cursor", "claude"),
        ("Turned off", "pi", "cursor"),
    ] {
        shell.click(format!("matrix-filter-{filter}"));
        assert!(shell.has(row(shown)), "{filter} shows {shown}");
        assert!(!shell.has(row(hidden)), "{filter} hides {hidden}");
    }
    shell.click("matrix-filter-All");

    shell.click("cell-codex-2");
    let explanation = shell.bounds("matrix-explanation");
    assert!(explanation.top() >= shell.bounds(row("codex")).bottom());

    shell.click("matrix-harness-search");
    shell.vcx.simulate_input("kiro");
    shell.vcx.run_until_parked();
    assert!(shell.has(row("kiro")) && !shell.has(row("claude")));
    shell.vcx.simulate_input("zzz");
    shell.vcx.run_until_parked();
    shell.click("matrix-clear-empty-search");
    assert!(shell.has(row("claude")));

    shell.resize(620.0, 900.0);
    for col in 0..9 {
        shell.assert_inside_the_page(format!("cell-claude-{col}"));
    }
    let (first, fourth) = (shell.bounds("cell-claude-0"), shell.bounds("cell-claude-3"));
    assert!(fourth.top() >= first.bottom(), "columns became lines");
    assert!(first.size.width > px(150.0), "names fit: {first:?}");
}

#[gpui::test]
fn other_providers_lists_what_the_table_leaves_out(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx, SettingsPage::OtherProviders);
    for key in ["lab-runner", "docs-bot", "local-v1", "cursor", "pi"] {
        assert!(shell.has(format!("other-provider-{key}")), "{key}");
    }
    for key in ["claude", "codex", "opencode"] {
        assert!(!shell.has(format!("other-provider-{key}")), "{key}");
    }
    assert!(!shell.has("acp-connect"));
    shell.edit(|snapshot| {
        Arc::make_mut(&mut snapshot.harnesses)
            .retain(|_, h| h.connection == Some(v1::HarnessConnection::Connected as i32));
        Arc::make_mut(&mut snapshot.harnesses).retain(|key, _| key == "claude");
    });
    assert!(shell.has("other-providers-empty"));
}

#[gpui::test]
fn narrow_windows_drop_resets_then_stack_quota(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx, SettingsPage::Accounts);
    without_antigravity_accounts(&mut shell);
    assert!(shell.has("accounts-head-resets"));
    let quota = format!("accounts-quota-{ACCOUNT_CODEX_STUDIO}:100% used");
    let pill = format!("accounts-state-{ACCOUNT_CODEX_STUDIO}:Out of quota");
    let row = format!("accounts-row-{ACCOUNT_CODEX_STUDIO}");

    shell.resize(1050.0, 900.0);
    assert!(!shell.has("accounts-head-resets"));
    assert_eq!(shell.bounds(row.clone()).size.height, px(44.0));

    for (width, height) in [(920.0, 900.0), (620.0, 1000.0), (400.0, 1000.0)] {
        shell.resize(width, height);
        assert!(!shell.has("accounts-head-resets"), "{width}");
        assert!(
            shell.bounds(row.clone()).size.height > px(50.0),
            "{width}: quota stands under the name"
        );
        for id in [
            quota.clone(),
            pill.clone(),
            row.clone(),
            "accounts-add".to_owned(),
            "accounts-add-antigravity".to_owned(),
        ] {
            shell.assert_inside_the_page(id);
        }
        let (quota, pill) = (shell.bounds(quota.clone()), shell.bounds(pill.clone()));
        assert!(quota.right() <= pill.left(), "{width}: {quota:?} {pill:?}");
    }
}
