use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFiles, LoginLayout, LoginStyle,
    SideFile, UncopyableTrace,
};
use akort_daemon_kernel::provider_catalog::ProviderCatalog;
use akort_daemon_routing::routing::provider_port::{KeylessEntry, NoAccountProviders};

use super::super::provider_wire::tests::entry;
use super::*;
use crate::daemon::test_support::account_port::LAYOUT;
use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
use crate::fixture::ids;
use crate::test_support::TempDir;

const SECRET: &str = "sekret-token";
static LONG_REASON: &str = {
    const BYTES: [u8; 600] = [b'r'; 600];
    match std::str::from_utf8(&BYTES) {
        Ok(text) => text,
        Err(_) => unreachable!(),
    }
};
static CANDIDATES: [CandidateFolder; 2] = [
    CandidateFolder::Fixed(&["best"]),
    CandidateFolder::EachChild {
        parent: &["profiles"],
        max_children: 200,
        then: &[],
    },
];
static TRACES: [UncopyableTrace; 1] = [UncopyableTrace {
    folder: CandidateFolder::Fixed(&["held"]),
    files: &["token.json"],
    reason: "it lives elsewhere",
}];

/// `claude` is copyable and `held` can only be mentioned; every `key=<k>` word in a file is a key.
struct Port {
    catalog: Arc<ProviderCatalog>,
    asked: AtomicUsize,
    panics: bool,
}

impl Port {
    fn new() -> Self {
        let mut held = entry("held");
        held.meta.uncopyable_traces = &TRACES;
        Self {
            catalog: Arc::new(ProviderCatalog::new(vec![entry("claude"), held]).unwrap()),
            asked: AtomicUsize::new(0),
            panics: false,
        }
    }
}

impl AccountProviders for Port {
    fn catalog(&self) -> &Arc<ProviderCatalog> {
        &self.catalog
    }
    fn login_layout(&self, provider: &str) -> Option<&'static LoginLayout> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        (provider == "claude").then_some(&LAYOUT)
    }
    fn login_candidates(&self, _: &str) -> &'static [CandidateFolder] {
        &CANDIDATES
    }
    fn check_login(&self, _: &str, files: &LoginFiles) -> Result<(), &'static str> {
        match files.iter().any(|(_, bytes)| bytes.starts_with(b"bad")) {
            true => Err(LONG_REASON),
            false => Ok(()),
        }
    }
    fn side_files(&self, _: &str) -> &'static [SideFile] {
        &[]
    }
    fn identify(
        &self,
        _: &str,
        files: &LoginFiles,
        _: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        let strengths = [
            IdentityStrength::Account,
            IdentityStrength::ApiKey,
            IdentityStrength::Token,
        ];
        let keys = files
            .iter()
            .filter_map(|(_, bytes)| std::str::from_utf8(bytes).ok())
            .flat_map(str::split_whitespace)
            .filter_map(|word| word.strip_prefix("key="));
        let named = keys
            .zip(strengths.into_iter().cycle())
            .map(|(key, strength)| UpstreamIdentity {
                key: key.to_owned(),
                strength,
            });
        Ok(named.collect())
    }
    fn login_style(&self, _: &str) -> Option<LoginStyle> {
        None
    }
    fn login_command(&self, _: &str, _: &Path) -> Option<Result<LocalLoginCommand, String>> {
        None
    }
    fn login_blocker(&self, _: &str) -> Option<String> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        assert!(!self.panics, "the port broke");
        Some("no CLI here".into())
    }
    fn keyless(&self, _: &str) -> Option<KeylessEntry> {
        None
    }
}

struct Fixture {
    root: PathBuf,
    _dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new("local-logins");
        let root = std::fs::canonicalize(&dir.0).unwrap();
        for name in ["state", "user"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        Self { root, _dir: dir }
    }

    fn user(&self) -> PathBuf {
        self.root.join("user")
    }

    fn put(&self, path: &str, text: &str) {
        let file = self.user().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn scan(&self) -> v1::LocalLoginScan {
        scan_local_logins(&Port::new(), Some(&self.user()), &self.root.join("state")).unwrap()
    }

    fn config(&self, port: Arc<Port>, user_home: Option<PathBuf>) -> DaemonConfig {
        DaemonConfig::new(self.root.join("state"))
            .with_environment(ids::ENV_LOCAL, "Local")
            .with_account_providers(port)
            .with_user_home(user_home)
    }

    fn open(&self, port: Arc<Port>, user_home: Option<PathBuf>) -> Arc<AkortDaemon> {
        AkortDaemon::open(self.config(port, user_home)).expect("open daemon")
    }
}

fn key(n: usize) -> String {
    format!("claude-token:{n:032x}")
}

fn request(scan: bool, size: u32, token: &str) -> v1::ListAccountSourcesRequest {
    v1::ListAccountSourcesRequest {
        window: Some(v1::Window {
            page: Some(v1::PageRequest {
                page_size: size,
                page_token: token.into(),
            }),
            ..Default::default()
        }),
        scan_local_logins: scan,
    }
}

#[test]
fn a_login_carries_its_folder_and_only_derived_keys() {
    let fix = Fixture::new();
    let words = format!("key={} key={} key={}", key(1), key(2), key(3));
    fix.put("best/first", &format!("{words} key={SECRET} {SECRET}"));
    let scan = fix.scan();
    let [login] = scan.logins.as_slice() else {
        panic!("one login: {scan:?}");
    };
    assert_eq!(login.provider_key, "claude");
    assert_eq!(login.source_path, fix.user().join("best").to_str().unwrap());
    let keys: Vec<_> = login
        .keys
        .iter()
        .map(|k| (k.key.clone(), k.strength()))
        .collect();
    let expected = [
        (key(1), v1::LoginKeyStrength::Account),
        (key(2), v1::LoginKeyStrength::ApiKey),
        (key(3), v1::LoginKeyStrength::Token),
    ];
    assert_eq!(keys, expected);
    assert_eq!(scan.issues.len(), 1, "the unknown key is counted");
    assert!(!format!("{scan:?}").contains(SECRET));
}

#[test]
fn logins_keys_and_issues_stop_at_their_bounds() {
    let fix = Fixture::new();
    let many: Vec<_> = (0..17).map(|n| format!("key={}", key(n))).collect();
    fix.put("best/first", &many.join(" "));
    for n in 0..64 {
        fix.put(&format!("profiles/a{n:02}/first"), "nameless");
        fix.put(&format!("profiles/b{n:02}/first"), "bad");
    }
    let scan = fix.scan();
    assert_eq!(scan.logins.len(), 64);
    assert_eq!(scan.logins[0].keys.len(), 16);
    assert_eq!(scan.issues.len(), 64);
    // 64 refused folders, one login too many and one key too many: 63 rows and the summary.
    let last = &scan.issues[63];
    assert_eq!(last.reason, "3 more problems are not listed");
    assert_eq!(
        (last.provider_key.as_str(), last.source_path.as_str()),
        ("", "")
    );
}

#[test]
fn a_long_reason_is_cut() {
    let fix = Fixture::new();
    fix.put("best/first", "bad");
    let scan = fix.scan();
    assert_eq!(scan.issues[0].reason, LONG_REASON[..512]);
}

#[cfg(target_os = "linux")]
#[test]
fn a_folder_path_over_4096_bytes_is_an_issue_and_its_row_is_cut() {
    use std::os::fd::AsRawFd;
    let fix = Fixture::new();
    let mut home = fix.user();
    while home.as_os_str().len() < 3700 {
        home.push("h".repeat(100));
    }
    home.push("h".repeat(3900 - home.as_os_str().len() - 1));
    std::fs::create_dir_all(&home).unwrap();
    let opened = std::fs::File::open(&home).unwrap();
    // The full path is too long for one system call, so it is made from the open folder.
    let below = PathBuf::from(format!("/proc/self/fd/{}", opened.as_raw_fd()));
    let room = 4096 - home.as_os_str().len() - "/profiles/".len();
    for name in ["a".repeat(room), "b".repeat(room + 1)] {
        let folder = below.join("profiles").join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("first"), "nameless").unwrap();
    }
    let state = fix.root.join("state");
    let scan = scan_local_logins(&Port::new(), Some(&home), &state).unwrap();
    assert_eq!(scan.logins.len(), 1);
    assert_eq!(scan.logins[0].source_path.len(), 4096);
    assert_eq!(scan.issues.len(), 1);
    assert_eq!(scan.issues[0].source_path.len(), 4096);
    assert_eq!(scan.issues[0].reason, "the folder's path is too long");
}

#[test]
fn issue_rows_hold_no_link_target_and_no_file_bytes() {
    let fix = Fixture::new();
    let target = fix.root.join("target-of-the-link");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("first"), SECRET).unwrap();
    symlink(&target, fix.user().join("best")).unwrap();
    std::fs::create_dir_all(fix.user().join("profiles/a")).unwrap();
    symlink(target.join("first"), fix.user().join("profiles/a/first")).unwrap();
    fix.put("profiles/b/first", &format!("bad {SECRET}"));
    fix.put("held/token.json", &format!("[\"{SECRET}\"]"));
    let scan = fix.scan();
    assert_eq!(scan.logins, []);
    assert_eq!(scan.issues.len(), 4, "{scan:?}");
    let shown = format!("{scan:?}");
    assert!(!shown.contains(SECRET), "{shown}");
    assert!(!shown.contains("target-of-the-link"), "{shown}");
}

#[test]
fn a_login_that_cannot_be_copied_says_so() {
    let fix = Fixture::new();
    fix.put("held/token.json", &format!("{{\"token\":\"{SECRET}\"}}"));
    let scan = fix.scan();
    assert_eq!(scan.logins, []);
    assert_eq!(scan.issues.len(), 1);
    assert_eq!(scan.issues[0].provider_key, "held");
    assert!(scan.issues[0].uncopyable);
    assert!(!format!("{scan:?}").contains(SECRET));
}

#[test]
fn a_scan_without_a_home_or_a_registry_or_a_state_folder_is_never_an_empty_success() {
    let fix = Fixture::new();
    let state = fix.root.join("state");
    let homeless = scan_local_logins(&Port::new(), None, &state).unwrap();
    assert_eq!(homeless.issues.len(), 1);
    let unwired = scan_local_logins(&NoAccountProviders, Some(&fix.user()), &state).unwrap();
    assert_eq!(unwired.issues.len(), 1);
    let missing = fix.root.join("missing");
    assert!(scan_local_logins(&Port::new(), Some(&fix.user()), &missing).is_err());
}

#[tokio::test]
async fn only_the_first_page_lists_providers_and_only_a_request_scans() {
    let fix = Fixture::new();
    fix.put("best/first", "nameless");
    let daemon = fix.open(Arc::new(Port::new()), Some(fix.user()));
    let owner = Actor::owner();
    let seeded = daemon.host(|tx| {
        let rows = "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
             VALUES ('one', 'claude', 'acct-1', 'local', 0, 'local_harness', '/a/one', 0, 0),
                    ('two', 'claude', 'acct-2', 'local', 1, 'local_harness', '/a/two', 0, 0)";
        tx.sql.execute(rows, []).expect("seed accounts");
        Ok(())
    });
    seeded.await.unwrap().unwrap();

    let plain = daemon
        .read_account_sources(&owner, request(false, 1, ""))
        .await
        .unwrap();
    let listed: Vec<_> = plain
        .providers
        .iter()
        .map(|p| (p.provider_key.as_str(), p.login_blocker.as_str()))
        .collect();
    assert_eq!(listed, [("claude", "no CLI here"), ("held", "no CLI here")]);
    assert_eq!(plain.local_logins, None);
    assert_eq!(plain.rows.len(), 1);
    assert!(plain.accounts_root.is_some());

    let scanned = daemon
        .read_account_sources(&owner, request(true, 1, ""))
        .await
        .unwrap();
    assert_eq!(scanned.local_logins.unwrap().logins.len(), 1);

    let token = plain.page.unwrap().next_page_token;
    let next = daemon
        .read_account_sources(&owner, request(true, 1, &token))
        .await
        .unwrap();
    assert_eq!(next.rows.len(), 1);
    assert_eq!(next.providers, []);
    assert_eq!(next.local_logins, None);
    daemon.shutdown();
}

#[tokio::test]
async fn a_daemon_without_a_user_home_answers_a_scan_with_an_issue() {
    let fix = Fixture::new();
    let daemon = fix.open(Arc::new(Port::new()), None);
    let listed = daemon
        .read_account_sources(&Actor::owner(), request(true, 0, ""))
        .await
        .unwrap();
    let scan = listed.local_logins.expect("the scan ran");
    assert_eq!(scan.logins, []);
    assert_eq!(scan.issues.len(), 1);
    daemon.shutdown();
}

#[tokio::test]
async fn a_device_or_an_agent_is_refused_before_anything_is_read() {
    let fix = Fixture::new();
    let port = Arc::new(Port::new());
    let config = fix.config(Arc::clone(&port), Some(fix.user()));
    let daemon = AkortDaemon::open(config.with_atlas_seed()).expect("open daemon");
    let device = Actor::device("principal-owner", ids::DEVICE_PHONE);
    let agent = Actor::agent("tok", ids::AGENT_COORDINATOR, "coordinator", "m", 1, 1);
    for actor in [device, agent] {
        let refused = daemon
            .read_account_sources(&actor, request(true, 0, ""))
            .await;
        let code = refused.unwrap_err().code();
        assert_eq!(code, tonic::Code::PermissionDenied, "{actor:?}");
        assert_eq!(port.asked.load(Ordering::SeqCst), 0, "{actor:?}");
    }
    daemon
        .read_account_sources(&Actor::owner(), request(true, 0, ""))
        .await
        .unwrap();
    assert!(port.asked.load(Ordering::SeqCst) > 0);
    daemon.shutdown();
}

#[tokio::test]
async fn a_panicked_read_is_an_error_not_an_empty_answer() {
    let fix = Fixture::new();
    let port = Port {
        panics: true,
        ..Port::new()
    };
    let daemon = fix.open(Arc::new(port), Some(fix.user()));
    let failed = daemon
        .read_account_sources(&Actor::owner(), request(false, 0, ""))
        .await
        .unwrap_err();
    assert_eq!(failed.code(), tonic::Code::Internal);
    assert!(!failed.message().contains("the port broke"));
    daemon.shutdown();
}
