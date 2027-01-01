//! The provider list, the login scan and every refusal that follows from a provider's hooks.

use super::*;

const PROVIDERS: [&str; 5] = ["claude", "codex", "antigravity", "opencode", "local_v1"];
const INVALID: Option<v1::IssueCode> = Some(v1::IssueCode::InvalidArgument);
const UNSUPPORTED: Option<v1::IssueCode> = Some(v1::IssueCode::Unsupported);

async fn page(b: &Backend, token: &str, scan_local_logins: bool) -> v1::ListAccountSourcesResponse {
    let request = v1::ListAccountSourcesRequest {
        window: window(1, token),
        scan_local_logins,
    };
    let listed = within(b.client.list_account_sources(request)).await;
    listed.expect("account sources")
}

fn token(listed: &v1::ListAccountSourcesResponse) -> &str {
    let page = listed.page.as_ref().expect("page");
    assert!(page.has_more);
    &page.next_page_token
}

#[derive(Debug, PartialEq)]
struct Listing {
    providers: Vec<v1::ProviderDescriptor>,
    scan_unasked: bool,
    scan_asked: bool,
    later_providers: usize,
    later_scan: bool,
}

/// The test port has no search path, so the daemon blocks every sign-in here, while the demo host has the CLIs.
fn take_blockers(kind: Kind, providers: &mut [v1::ProviderDescriptor]) {
    for provider in providers {
        let signs_in = provider.hooks.as_ref().expect("hooks").browser_login;
        let blocker = std::mem::take(&mut provider.login_blocker);
        let blocked = kind == Kind::Grpc && signs_in;
        assert_eq!(!blocker.is_empty(), blocked, "{provider:?}: {blocker:?}");
    }
}

#[tokio::test]
async fn provider_list_is_equal_and_only_on_the_first_page() {
    let seen = parity(|b| async move {
        for (id, identity) in [("src-a", "up-a"), ("src-b", "up-b")] {
            let added = add_source(&b, custom_source(id, "local_v1", identity, true)).await;
            assert_eq!(added.expect("added").issue, None);
        }
        let mut first = page(&b, "", false).await;
        let asked = page(&b, "", true).await;
        assert_eq!(first.providers, asked.providers);
        let later = page(&b, token(&first), true).await;
        take_blockers(b.kind, &mut first.providers);
        b.close();
        Listing {
            providers: first.providers,
            scan_unasked: first.local_logins.is_some(),
            scan_asked: asked.local_logins.is_some(),
            later_providers: later.providers.len(),
            later_scan: later.local_logins.is_some(),
        }
    })
    .await;
    let keys: Vec<_> = seen.providers.iter().map(|p| &p.provider_key).collect();
    assert_eq!(keys, PROVIDERS.iter().collect::<Vec<_>>());
    assert!(!seen.scan_unasked && seen.scan_asked);
    assert_eq!((seen.later_providers, seen.later_scan), (0, false));
}

#[tokio::test]
async fn provider_without_an_endpoint_refuses_a_custom_source() {
    let seen = parity(|b| async move {
        let mut added = Vec::new();
        for provider in PROVIDERS {
            let id = format!("custom-{provider}");
            let source = custom_source(&id, provider, &format!("up-{provider}"), true);
            added.push(add_source(&b, source).await);
        }
        let home = b.state_dir().join("accounts/codex/src-local");
        let local = add_source(&b, local_source("src-local", &home)).await;
        let to_custom = custom_source("src-local", "codex", "up-src-local", true);
        let updates = vec![
            update_source(&b, to_custom).await,
            update_source(&b, custom_source("src-nope", "codex", "up-nope", true)).await,
        ];
        b.close();
        (added, local, updates)
    })
    .await;
    let issue = |answer: &W4| answer.as_ref().expect("a receipt").issue;
    let added: Vec<_> = seen.0.iter().map(issue).collect();
    assert_eq!(added, [INVALID, INVALID, INVALID, INVALID, None]);
    assert_eq!(issue(&seen.1), None);
    let updated: Vec<_> = seen.2.iter().map(issue).collect();
    assert_eq!(updated, [INVALID, Some(v1::IssueCode::NotFound)]);
}

/// `endpoint_accepts_stored_key` only steers the UI: both hosts store a keyed row that names its own secret.
#[tokio::test]
async fn provider_endpoint_with_a_key_is_stored_when_the_key_is_its_own() {
    let seen = parity(|b| async move {
        let keyed = |id: &str, key_of: &str| v1::AccountSource {
            secret_ref: Some(format!("keychain:akort/account/local_v1/{key_of}/api-key")),
            ..custom_source(id, "local_v1", &format!("up-{id}"), true)
        };
        let answers = vec![
            add_source(&b, keyed("src-own", "src-own")).await,
            add_source(&b, keyed("src-foreign", "src-own")).await,
            update_source(&b, keyed("src-own", "src-foreign")).await,
        ];
        b.close();
        answers
    })
    .await;
    let issues: Vec<_> = seen.iter().map(|a| a.as_ref().unwrap().issue).collect();
    assert_eq!(issues, [None, INVALID, INVALID]);
}

#[tokio::test]
async fn provider_keyless_account_gets_the_hosts_id_and_only_where_it_is_offered() {
    let seen = parity(|b| async move {
        let mut answers = Vec::new();
        for provider in ["opencode", "codex"] {
            let source = v1::AccountSource {
                r#ref: None,
                harness_key: provider.into(),
                home_path: None,
                ..local_source("unused", std::path::Path::new("/unused"))
            };
            let request = v1::AddAccountSourceRequest {
                meta: m(env(), 0),
                source: Some(source),
                keyless: true,
                ..Default::default()
            };
            answers.push(w4(within(b.client.add_account_source(request)).await));
        }
        b.close();
        answers
    })
    .await;
    let added = seen[0].as_ref().expect("a receipt");
    assert_eq!(added.phase, v1::ReceiptPhase::Completed);
    let id = added.result.as_ref().map(|(_, id, _)| id.as_str());
    assert_eq!(id, Some("opencode-free"));
    assert_eq!(seen[1].as_ref().expect("a receipt").issue, INVALID);
}

#[tokio::test]
async fn provider_without_import_answers_with_a_rejected_receipt() {
    let seen = parity(|b| async move {
        let mut answers = Vec::new();
        for provider in ["local_v1"] {
            let source = v1::AccountSource {
                harness_key: provider.into(),
                home_path: None,
                ..local_source(&format!("{provider}-in"), std::path::Path::new("/unused"))
            };
            let request = v1::AddAccountSourceRequest {
                meta: m(env(), 0),
                source: Some(source),
                import_source_path: Some("/nonexistent/akort-seam-login".into()),
                ..Default::default()
            };
            answers.push(w4(within(b.client.add_account_source(request)).await));
        }
        b.close();
        answers
    })
    .await;
    for answer in seen {
        let receipt = answer.expect("a receipt, not a call error");
        assert_eq!(receipt.phase, v1::ReceiptPhase::Rejected);
        assert_eq!(receipt.issue, INVALID);
    }
}

#[tokio::test]
async fn provider_without_a_browser_login_refuses_every_sign_in() {
    let seen = parity(|b| async move {
        let home = b.state_dir().join("accounts/local_v1/src-local");
        let source = v1::AccountSource {
            harness_key: "local_v1".into(),
            ..local_source("src-local", &home)
        };
        let added = add_source(&b, source).await;
        assert_eq!(added.expect("added").issue, None);
        let mut answers = Vec::new();
        for (source_id, provider, name) in [
            ("", "local_v1", None),
            ("", "local_v1", Some("Work")),
            ("src-local", "", None),
        ] {
            let request = v1::LaunchLocalAccountLoginRequest {
                meta: m(env(), 0),
                source_id: source_id.into(),
                provider_key: provider.into(),
                account_name: name.map(str::to_owned),
                ..Default::default()
            };
            answers.push(w4(
                within(b.client.launch_local_account_login(request)).await
            ));
        }
        b.close();
        answers
    })
    .await;
    for answer in seen {
        let receipt = answer.expect("a receipt");
        assert_eq!(receipt.phase, v1::ReceiptPhase::Rejected);
        assert_eq!(receipt.issue, UNSUPPORTED);
    }
}

/// Writes `text` below `home` as an owner-only file in owner-only folders.
#[cfg(unix)]
pub(super) fn write_private(home: &std::path::Path, file: &str, text: &str) {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let path = home.join(file);
    let mut folders = std::fs::DirBuilder::new();
    folders.recursive(true).mode(0o700);
    folders.create(path.parent().expect("parent")).unwrap();
    let mut options = std::fs::OpenOptions::new();
    let mut opened = options.write(true).create_new(true).mode(0o600).open(path);
    opened.as_mut().unwrap().write_all(text.as_bytes()).unwrap();
}

/// What the daemon lists after it searched a made-up home that holds what the demo host claims to hold, and that home.
#[cfg(unix)]
async fn real_listing(
    providers: Arc<dyn akort_daemon_routing::routing::provider_port::AccountProviders>,
) -> (v1::ListAccountSourcesResponse, String) {
    let root = std::env::temp_dir().join(format!("akort-seam-scan-{}", uuid::Uuid::now_v7()));
    let home = root.join("home");
    for (file, text) in [
        (
            ".claude/.credentials.json",
            r#"{"claudeAiOauth":{"accessToken":"a","refreshToken":"r","accountUuid":"5b0c7e1a-3f42-4d86-9a17-c2d4e6f80b13","emailAddress":"me@example.com"}}"#,
        ),
        (
            ".codex/auth.json",
            // The payload is {"email":"me@example.com"}.
            r#"{"tokens":{"id_token":"e30.eyJlbWFpbCI6Im1lQGV4YW1wbGUuY29tIn0.x","access_token":"a","refresh_token":"r"}}"#,
        ),
        (
            ".gemini/antigravity-acp/antigravity-oauth-token",
            r#"{"token":{"access_token":"a","refresh_token":"r"},"auth_method":"consumer","id_token_email":"me@example.com"}"#,
        ),
        (
            ".local/share/opencode/auth.json",
            r#"{"openai":{"type":"api","key":"k"}}"#,
        ),
    ] {
        write_private(&home, file, text);
    }
    let config = DaemonConfig::new(root.join("state"))
        .with_account_providers(providers)
        .with_user_home(Some(home.clone()));
    let daemon = AkortDaemon::open(config).expect("open daemon");
    let owner = akort_daemon_kernel::identity::Actor::owner();
    let real = within(daemon.read_account_sources(&owner, searching())).await;
    daemon.shutdown();
    std::fs::remove_dir_all(&root).expect("clean up");
    (
        real.expect("listed"),
        home.to_str().expect("utf8").to_owned(),
    )
}

fn searching() -> v1::ListAccountSourcesRequest {
    v1::ListAccountSourcesRequest {
        scan_local_logins: true,
        ..Default::default()
    }
}

/// A search with its paths below `home`. The demo leaves out the token keys, which every real login has as its weakest ones.
#[cfg(unix)]
fn seen_scan(
    listed: v1::ListAccountSourcesResponse,
    home: &str,
) -> (Vec<v1::DetectedLogin>, Vec<v1::LocalLoginIssue>) {
    let scan = listed.local_logins.expect("scan");
    let token = Some(v1::LoginKeyStrength::Token as i32);
    let below = |path: String| path.strip_prefix(home).expect("below home").to_owned();
    let logins = scan.logins.into_iter().map(|mut login| {
        login.keys.retain(|key| key.strength != token);
        login.source_path = below(login.source_path);
        login
    });
    let logins = logins.collect();
    let issues = scan.issues.into_iter().map(|mut issue| {
        issue.source_path = below(issue.source_path);
        issue
    });
    (logins, issues.collect())
}

#[cfg(unix)]
#[tokio::test]
async fn provider_scan_of_the_demo_equals_a_real_scan_of_the_same_logins() {
    let (real, home) = real_listing(akort_daemon_harness::test_support::account_port()).await;
    let (shadow, _controls) = common::shadow();
    let demo = within(shadow.list_account_sources(searching())).await;
    let real = seen_scan(real, &home);
    assert_eq!((real.0.len(), real.1.len()), (4, 0));
    assert_eq!(seen_scan(demo.expect("listed"), "/Users/me"), real);
}

/// The daemon runs without bubblewrap, so it cannot use Antigravity; the demo is told to act like that.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn provider_this_machine_cannot_use_looks_the_same_on_both_hosts() {
    use akort_daemon_harness::provider_wiring::{AccountPort, production};
    use akort_providers::provider::ProviderSettings;
    let missing = std::path::Path::new("/nonexistent/akort-seam-bwrap");
    let settings = ProviderSettings {
        containment: akort_daemon_containment::containment::ContainmentPolicy::new()
            .with_bwrap_binary(missing),
        ..ProviderSettings::default()
    };
    let registry = production(&settings).expect("the other providers still work");
    let (real, home) = real_listing(Arc::new(AccountPort(registry))).await;

    let (shadow, controls) = common::shadow();
    assert!(!controls.hold_provider("codex"), "it has no reason to give");
    assert!(controls.hold_provider("antigravity"));
    let demo = within(shadow.list_account_sources(searching())).await;
    let demo = demo.expect("listed");
    let held = |listed: &v1::ListAccountSourcesResponse| {
        let mut providers = listed.providers.iter();
        let held = providers.find(|provider| provider.provider_key == "antigravity");
        held.expect("listed").clone()
    };
    assert_eq!(held(&demo), held(&real));
    let hooks = held(&demo).hooks.expect("hooks");
    assert!(!hooks.browser_login && !hooks.auth_import && !held(&demo).login_blocker.is_empty());
    let demo = seen_scan(demo, "/Users/me");
    assert_eq!((demo.0.len(), demo.1.len()), (3, 1), "only mentioned");
    assert_eq!(demo, seen_scan(real, &home));

    let request = v1::LaunchLocalAccountLoginRequest {
        meta: m(env(), 0),
        provider_key: "antigravity".into(),
        account_name: Some("Work".into()),
        ..Default::default()
    };
    let refused = w4(within(shadow.launch_local_account_login(request)).await);
    assert_eq!(refused.expect("a receipt").issue, UNSUPPORTED);
}
