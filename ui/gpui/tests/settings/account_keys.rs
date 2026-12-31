//! The two keys of a CLIProxy account: where they go, what repairs an account, and what an account without a login needs.

use std::fmt::{self, Write as _};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_client::shadow::atlas::ACCOUNT_CLAUDE_MAX;
use akort_client::v1::{self, AccountSecretKind as Kind, IssueCode};
use akort_gpui::session::SettingsPage;
use akort_gpui::views::routing::reset_add_account_for_test;
use gpui::{ClipboardItem, TestAppContext};
use parking_lot::Mutex;
use tracing::field::{Field, Visit};
use tracing::span;

use crate::add_account_host::Page;
use host::{KeyClient, KeyHost, set_generation};

mod host;

const ID: &str = "claude-office-proxy";
const ADDRESS: &str = "https://gateway.example/v1";
const SAME_KEYS: &str = "the client key must differ from the management key";
const REJECTED: &str = "The provider rejected this login. Sign in again.";

fn proxy(client_key_ref: Option<&str>, enabled: bool) -> v1::AccountSource {
    let mut source = v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".to_owned(),
            id: ID.to_owned(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Cliproxy as i32),
        harness_key: "claude".to_owned(),
        label: "Office proxy".to_owned(),
        priority: 7,
        enabled,
        base_url: Some(ADDRESS.to_owned()),
        secret_ref: Some(format!("vault:akort/account/claude/{ID}/api-key")),
        upstream_identity: format!("proxy:{ID}"),
        refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
        client_key_ref: client_key_ref.map(str::to_owned),
        ..Default::default()
    };
    set_generation(&mut source, 3);
    source
}

fn open_over(cx: &mut TestAppContext, host: KeyHost) -> (Page, Arc<KeyHost>) {
    let host = Arc::new(host);
    let keys = host.clone();
    let page = Page::over(cx, |inner| Arc::new(KeyClient { inner, host: keys }));
    reset_add_account_for_test(page.session.entity_id());
    (page, host)
}

/// The provider page of Claude, with `source` among its accounts.
fn with_proxy(cx: &mut TestAppContext, source: v1::AccountSource) -> (Page, Arc<KeyHost>) {
    let host = KeyHost::default();
    host.sources.lock().insert(ID.to_owned(), source);
    let (mut page, host) = open_over(cx, host);
    page.go(SettingsPage::Provider("claude".to_owned()));
    (page, host)
}

fn copy(page: &mut Page, key: &str) {
    let item = ClipboardItem::new_string(format!("{key}\n"));
    page.vcx.write_to_clipboard(item);
}

fn store_client_key(page: &mut Page, key: &str) {
    copy(page, key);
    page.click(&format!("account-client-key-{ID}-paste"));
    assert!(page.has(format!("account-client-key-{ID}-ready")));
    page.click(&format!("account-key-save-{ID}"));
    page.settle();
}

fn note(text: &str) -> String {
    format!("account-key-note-{ID}:{text}")
}

/// Opens the form for a new Claude proxy account with its name and address filled in.
fn new_proxy(page: &mut Page) {
    page.show(Some("claude"));
    page.write("add-account-name", "Office proxy");
    page.click("add-way-proxy");
    page.write("add-proxy-address", ADDRESS);
}

fn paste_new(page: &mut Page, kind: &str, key: &str) {
    copy(page, key);
    page.click(&format!("add-proxy-{kind}-key-paste"));
}

fn save_new(page: &mut Page) {
    page.click("add-source-submit-proxy");
    page.settle();
    page.settle();
}

#[gpui::test]
fn an_account_without_a_client_key_is_repaired_and_turned_on(cx: &mut TestAppContext) {
    let (mut page, host) = with_proxy(cx, proxy(None, false));
    assert!(
        page.has(format!("account-client-key-{ID}")),
        "it is missing"
    );
    copy(&mut page, "client-1");
    page.click(&format!("account-client-key-{ID}-paste"));
    assert!(
        host.asked.lock().is_empty(),
        "nothing is stored before Save"
    );

    store_client_key(&mut page, "client-1");
    assert_eq!(*host.asked.lock(), [(Kind::Client, "client-1".to_owned())]);
    assert!(page.has(note("The client API key is stored.")));
    assert!(!page.has(format!("account-client-key-{ID}")));
    assert!(host.updated.lock().is_empty(), "storing it also links it");

    page.click("provider-sign-in-order");
    page.click(&format!("source-toggle-{ID}"));
    page.settle();
    let updated = host.updated.lock().clone();
    assert_eq!(updated.len(), 1);
    assert!(updated[0].enabled);
    assert_eq!(updated[0].generation, 4, "the row that was read again");
    assert_eq!(updated[0].client_key_ref, None);
    assert!(host.sources.lock()[ID].enabled);
}

#[gpui::test]
fn an_account_that_was_not_read_again_stays_locked(cx: &mut TestAppContext) {
    let (mut page, host) = with_proxy(cx, proxy(None, false));
    page.click("provider-sign-in-order");
    host.reads_fail.store(true, Ordering::Relaxed);
    store_client_key(&mut page, "client-1");
    let unread = note("The key is stored. Reload to see it.");
    assert!(page.has(unread.clone()));
    page.click(&format!("source-toggle-{ID}"));
    page.settle();
    assert!(host.updated.lock().is_empty());

    page.go(SettingsPage::Accounts);
    page.go(SettingsPage::Provider("claude".to_owned()));
    assert!(
        page.has(unread.clone()),
        "leaving the page does not unlock it"
    );
    host.reads_fail.store(false, Ordering::Relaxed);
    page.click(&format!("account-key-reload-{ID}"));
    page.settle();
    assert!(!page.has(unread) && page.has(note("The client API key is stored.")));

    set_generation(host.sources.lock().get_mut(ID).expect("the account"), 9);
    page.click(&format!("source-toggle-{ID}"));
    page.settle();
    page.settle();
    let error = page
        .session
        .read_with(&page.vcx, |s, _| s.last_error.clone());
    let changed = "This account changed meanwhile. Check it and try again.";
    assert_eq!(error.as_deref(), Some(changed));
    assert_eq!(host.updated.lock().len(), 1, "it is not repeated");
    assert_eq!(page.stored().account_sources[ID].generation, 9);
}

#[gpui::test]
fn equal_keys_are_refused_by_the_host_for_an_existing_account(cx: &mut TestAppContext) {
    let (mut page, host) = with_proxy(cx, proxy(None, true));
    host.hold(ID, Kind::Management, "one-key");
    store_client_key(&mut page, "one-key");
    assert!(page.has(note(SAME_KEYS)));
    assert_eq!(host.sources.lock()[ID].generation, 3);
    store_client_key(&mut page, "another-key");
    assert!(page.has(note("The client API key is stored.")));
}

#[gpui::test]
fn a_new_account_gets_both_references_and_a_repeat_sends_only_what_is_missing(
    cx: &mut TestAppContext,
) {
    let (mut page, host) = open_over(cx, KeyHost::default());
    new_proxy(&mut page);
    paste_new(&mut page, "management", "manage-1");
    save_new(&mut page);
    assert!(page.has("add-way-failed:Paste the client API key first."));
    paste_new(&mut page, "client", "manage-1");
    save_new(&mut page);
    assert!(page.has("add-way-failed:The client API key must differ from the management key."));
    assert!(host.asked.lock().is_empty() && host.added.lock().is_empty());

    paste_new(&mut page, "client", "client-1");
    *host.refuse_add.lock() = Some(IssueCode::GateBlocked);
    save_new(&mut page);
    assert!(page.has("add-way-failed:The host could not add this account."));
    paste_new(&mut page, "client", "manage-1");
    save_new(&mut page);
    assert!(page.has(format!("add-way-failed:{SAME_KEYS}")));
    assert_eq!(host.added.lock().len(), 1);

    paste_new(&mut page, "client", "client-2");
    save_new(&mut page);
    assert!(page.has("add-way-added:Office proxy is added."));
    let asked = [
        (Kind::Management, "manage-1"),
        (Kind::Client, "client-1"),
        (Kind::Client, "manage-1"),
        (Kind::Client, "client-2"),
    ];
    assert_eq!(
        *host.asked.lock(),
        asked.map(|(kind, key)| (kind, key.to_owned()))
    );
    let added = host.added.lock().clone();
    assert_eq!(added.len(), 2);
    let source = added[1].source.clone().expect("a source");
    let name = |entry: &str| Some(format!("vault:akort/account/claude/{ID}/{entry}"));
    assert_eq!(source.secret_ref, name("api-key"));
    assert_eq!(source.client_key_ref, name("client-key/a"));
    assert!(!added[1].keyless);
}

/// Writes every event and span with its fields to one text.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<String>>);

impl Visit for Log {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        writeln!(self.0.lock(), "{field}={value:?}").expect("a string");
    }
}

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, span: &span::Attributes<'_>) -> span::Id {
        span.record(&mut self.clone());
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, values: &span::Record<'_>) {
        values.record(&mut self.clone());
    }

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

#[gpui::test]
fn leaving_the_page_after_paste_sends_and_keeps_nothing(cx: &mut TestAppContext) {
    let (mut page, host) = open_over(cx, KeyHost::default());
    let ready = "add-proxy-client-key-ready";
    let leave: [fn(&mut Page); 3] = [
        |page| page.click("add-account-cancel"),
        |page| {
            page.session
                .update(&mut page.vcx, |s, cx| s.close_settings(cx));
            page.vcx.run_until_parked();
        },
        |page| page.click("add-source-clear-proxy"),
    ];
    page.show(Some("claude"));
    page.click("add-way-proxy");
    for leave in leave {
        paste_new(&mut page, "client", "client-1");
        assert!(page.has(ready));
        leave(&mut page);
        page.settle();
        page.show(Some("claude"));
        assert!(!page.has(ready));
    }
    assert!(host.asked.lock().is_empty() && host.added.lock().is_empty());
}

#[gpui::test]
fn a_key_is_in_no_command_log_draft_or_snapshot(cx: &mut TestAppContext) {
    let log = Log::default();
    // With only one subscriber, a test on another thread can switch a log line off for all of them.
    let _second = tracing::Dispatch::new(Log::default());
    let _logged = tracing::subscriber::set_default(log.clone());
    let (mut page, host) = open_over(cx, KeyHost::default());
    let look = |page: &Page| {
        let shown = page.session.read_with(&page.vcx, |s, _| {
            format!(
                "{:?} {:?} {:?} {:?} {:?}",
                s.last_error, s.status_notice, s.toasts, s.composer_draft, s.snapshot
            )
        });
        let commands = format!("{:?} {:?}", host.added.lock(), host.updated.lock());
        let stored = format!("{:?} {:?}", page.stored(), page.storage);
        for text in [shown, commands, stored, log.0.lock().clone()] {
            assert!(!text.contains("sekret"), "a key is in {text}");
        }
    };
    new_proxy(&mut page);
    paste_new(&mut page, "management", "sekret-manage");
    paste_new(&mut page, "client", "sekret-client");
    look(&page);
    *host.refuse_add.lock() = Some(IssueCode::GateBlocked);
    save_new(&mut page);
    look(&page);
    save_new(&mut page);
    assert!(page.has("add-way-added:Office proxy is added."));
    look(&page);

    page.go(SettingsPage::Provider("claude".to_owned()));
    host.hold(ID, Kind::Management, "sekret-other");
    let account = page.stored().account_sources[ID].clone();
    assert!(account.client_key_ref.is_some());
    host.sources
        .lock()
        .get_mut(ID)
        .expect("the account")
        .client_key_ref = None;
    set_generation(host.sources.lock().get_mut(ID).expect("the account"), 2);
    page.session
        .update(&mut page.vcx, |s, cx| s.refresh_account_sources(cx));
    page.settle();
    store_client_key(&mut page, "sekret-other");
    assert!(page.has(note(SAME_KEYS)));
    look(&page);
    store_client_key(&mut page, "sekret-new");
    look(&page);
    assert_eq!(host.asked.lock().len(), 4);
}

#[gpui::test]
fn a_rejected_account_offers_only_what_can_clear_it(cx: &mut TestAppContext) {
    let host = KeyHost::default();
    let client_ref = format!("vault:akort/account/claude/{ID}/client-key/a");
    let source = proxy(Some(&client_ref), true);
    host.sources.lock().insert(ID.to_owned(), source);
    host.hold(ID, Kind::Client, "client-1");
    for id in [ID, ACCOUNT_CLAUDE_MAX] {
        host.marks.lock().insert(id.to_owned(), REJECTED.to_owned());
    }
    let (mut page, host) = open_over(cx, host);
    page.go(SettingsPage::Provider("claude".to_owned()));
    let mark = format!("account-rejected-{ID}:{REJECTED}");
    let reconnect = format!("account-reconnect-{ID}");
    let replace = format!("account-replace-key-{ID}");
    assert!(page.has(mark.clone()) && page.has(format!("acct-state-{ID}:Rejected")));
    assert!(page.has(reconnect.clone()) && page.has(replace.clone()));
    assert!(!page.has(format!("account-sign-in-{ID}")));
    assert!(page.has(format!("account-sign-in-{ACCOUNT_CLAUDE_MAX}")));
    for gone in ["reconnect", "replace-key"] {
        assert!(!page.has(format!("account-{gone}-{ACCOUNT_CLAUDE_MAX}")));
    }

    for (code, text) in [
        (
            IssueCode::GateBlocked,
            "The proxy still rejects this key. Replace it, or allow it in CLIProxy and reconnect.",
        ),
        (
            IssueCode::Unsupported,
            "Akort could not ask the proxy about this key. Check that the proxy runs and try again.",
        ),
    ] {
        *host.refuse_status.lock() = Some(code);
        page.click(&reconnect);
        page.settle();
        assert!(page.has(note(text)) && page.has(mark.clone()), "{text}");
    }
    let status = host.statuses.lock()[0].status;
    let active = v1::AccountLifecycleStatus::AccountStatusActive;
    assert_eq!(status, Some(active as i32));

    page.click(&replace);
    store_client_key(&mut page, "client-1");
    assert!(page.has(note("This is the key Akort already uses.")));
    assert!(page.has(mark.clone()));
    page.click(&replace);
    store_client_key(&mut page, "client-2");
    assert!(page.has(note("The client API key is stored.")));
    page.edit(|snapshot| {
        let accounts = Arc::make_mut(&mut snapshot.accounts);
        accounts.get_mut(ID).expect("the account").sign_in_required = None;
    });
    assert!(!page.has(mark) && !page.has(reconnect));
}

#[gpui::test]
fn an_account_without_a_login_is_offered_by_the_hosts_name_for_it(cx: &mut TestAppContext) {
    const SUBMIT: &str = "add-source-submit-keyless";
    let (mut page, host) = open_over(cx, KeyHost::default());
    page.list_providers(|providers| {
        for provider in providers.iter_mut() {
            provider.keyless_label = match provider.provider_key.as_str() {
                "opencode" => "OpenCode free models".to_owned(),
                _ => String::new(),
            };
        }
    });
    page.show(Some("codex"));
    assert!(!page.has("add-way-keyless"));
    page.show(Some("opencode"));
    page.click("add-way-keyless");
    page.click(SUBMIT);
    page.settle();
    assert!(page.has("add-way-added:OpenCode free models is added."));
    let sent = host.added.lock()[0].clone();
    assert!(sent.keyless);
    let source = sent.source.expect("a source");
    assert_eq!(source.r#ref, None, "the host gives it its id");
    assert_eq!(source.harness_key, "opencode");
    assert_eq!(source.kind, Some(v1::AccountSourceKind::Local as i32));
    assert_eq!((source.home_path, source.secret_ref), (None, None));

    *host.refuse_add.lock() = Some(IssueCode::RevisionConflict);
    page.click(SUBMIT);
    page.settle();
    assert!(page.has("add-way-failed:OpenCode free models is already added."));
}
