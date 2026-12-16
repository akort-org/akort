// SPDX-License-Identifier: AGPL-3.0-only
//! H4 PR forge sync: merge settlement, check propagation, rate-limit backoff, credential hygiene, idempotency.

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

use akort_daemon::clock::Clock;
use akort_daemon::fixture::ids::{
    HEAD_248, NODE_LOCATION_STREAM, NODE_MAP_VIEW, PR_92, PR_193, PR_248, PROJECT_ATLAS,
};
use akort_daemon::mesh::SecretVault;
use akort_daemon::mesh::vault::MemoryVault;
use akort_daemon::pr_sync::{
    self, ForgeCheck, ForgeClient, ForgeError, ForgePr, ForgePrState, ForgeToken, PrSync,
};
use akort_daemon::storage::Tx;
use akort_daemon::v1::{self, CheckStatus};
use akort_daemon::{AkortDaemon, Io};
use chrono::{DateTime, Duration, Utc};

use crate::common::{TestDir, clock, count, open_seeded};

const TOKEN: &str = "ghp_H4SYNCSECRETtoken0123456789";
const REPO: &str = "atlas-app";
const SLUG: &str = "acme/atlas-app";
const HTTPS_REMOTE: &str = "https://github.com/acme/atlas-app.git";
const LANDING: &str = "land:atlas-app:248:b21a4dc";

type Script = HashMap<(String, u64), Result<ForgePr, ForgeError>>;

#[derive(Default)]
struct FakeForge {
    script: Mutex<Script>,
    calls: Mutex<Vec<(String, u64, String)>>,
    during_call: Mutex<Option<Io<'static, ()>>>,
}

impl FakeForge {
    fn answer(&self, number: u64, answer: Result<ForgePr, ForgeError>) {
        self.answer_for(SLUG, number, answer);
    }

    fn answer_for(&self, slug: &str, number: u64, answer: Result<ForgePr, ForgeError>) {
        self.script
            .lock()
            .unwrap()
            .insert((slug.to_owned(), number), answer);
    }

    fn repos(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.0.clone())
            .collect()
    }

    fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    /// Runs `work` while the next request is outstanding.
    fn during_call(&self, work: impl std::future::Future<Output = ()> + Send + 'static) {
        *self.during_call.lock().unwrap() = Some(Box::pin(work));
    }
}

async fn edit(daemon: &AkortDaemon, change: impl FnOnce(&mut Tx) + Send + 'static) {
    daemon
        .host(move |tx| {
            change(tx);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

impl ForgeClient for FakeForge {
    fn pull_request<'a>(
        &'a self,
        token: &'a ForgeToken,
        repo_id: &'a str,
        number: u64,
    ) -> Io<'a, Result<ForgePr, ForgeError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push((
                repo_id.to_owned(),
                number,
                token.expose().to_owned(),
            ));
            let work = self.during_call.lock().unwrap().take();
            if let Some(work) = work {
                work.await;
            }
            self.script
                .lock()
                .unwrap()
                .get(&(repo_id.to_owned(), number))
                .cloned()
                .unwrap_or(Err(ForgeError::NotFound))
        })
    }
}

type Opened = (
    TestDir,
    Arc<akort_daemon::clock::ManualClock>,
    Arc<AkortDaemon>,
);

async fn open(name: &str) -> Opened {
    open_with(name, Binding::Remote(HTTPS_REMOTE)).await
}

enum Binding {
    None,
    NoRemote,
    Remote(&'static str),
    Config(&'static str),
}

/// Binds the Atlas project to a repo whose `.git/config` carries `binding`'s origin remote.
async fn open_with(name: &str, binding: Binding) -> Opened {
    let dir = TestDir::new(name);
    let clock = clock();
    let daemon = open_seeded(&dir, clock.clone());
    let remote = match binding {
        Binding::None => return (dir, clock, daemon),
        Binding::NoRemote => String::new(),
        Binding::Remote(url) => format!(
            "[remote \"origin\"]\n\turl = {url}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"
        ),
        Binding::Config(remotes) => remotes.to_owned(),
    };
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(
        repo.join(".git/config"),
        format!("[core]\n\tbare = false\n{remote}[branch \"main\"]\n\tremote = origin\n"),
    )
    .unwrap();
    let root = repo.to_str().unwrap().to_owned();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![PROJECT_ATLAS, root, tx.now.to_rfc3339()],
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    (dir, clock, daemon)
}

async fn watch(daemon: &AkortDaemon, pr_id: &'static str) {
    daemon
        .host(move |tx| {
            let mut pr = tx
                .get::<v1::PullRequest>(pr_id)
                .cloned()
                .expect("seeded pr");
            pr.watched = true;
            tx.put(pr);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

async fn stage_landing(daemon: &AkortDaemon) {
    daemon
        .host(|tx| {
            for (ordinal, kind) in [
                v1::LandingStageKind::Verify,
                v1::LandingStageKind::Merge,
                v1::LandingStageKind::Cleanup,
            ]
            .into_iter()
            .enumerate()
            {
                let id = format!("{LANDING}:{ordinal}");
                tx.put(v1::LandingStage {
                    r#ref: Some(tx.make_ref("landing_stages", &id, 1)),
                    lane_id: NODE_MAP_VIEW.to_owned(),
                    repo_id: REPO.to_owned(),
                    kind: Some(kind as i32),
                    state: Some(v1::LandingStageState::Pending as i32),
                    head_sha: HEAD_248.to_owned(),
                    receipt_ref: None,
                });
            }
            tx.enqueue(
                LANDING,
                "land_lane",
                ("plan_nodes", NODE_MAP_VIEW),
                HEAD_248.as_bytes().to_vec(),
            );
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

async fn vault_with_token() -> Arc<MemoryVault> {
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(&pr_sync::token_key("github"), TOKEN.as_bytes())
        .await
        .unwrap();
    vault
}

fn merged() -> ForgePr {
    ForgePr {
        state: ForgePrState::Merged,
        head_sha: HEAD_248.to_owned(),
        checks: Ok(vec![ForgeCheck {
            name: "build".to_owned(),
            status: CheckStatus::Success,
        }]),
    }
}

fn pr(daemon: &AkortDaemon, id: &str) -> Option<v1::PullRequest> {
    daemon.read(|s| s.get::<v1::PullRequest>(id).cloned())
}

fn pr_revision(daemon: &AkortDaemon, id: &str) -> u64 {
    pr(daemon, id)
        .and_then(|p| p.r#ref)
        .map_or(0, |r| r.revision)
}

fn stage_states(daemon: &AkortDaemon) -> Vec<(Option<i32>, u64)> {
    daemon.read(|s| {
        (0..3)
            .map(|i| {
                let stage = s
                    .get::<v1::LandingStage>(&format!("{LANDING}:{i}"))
                    .expect("stage");
                (stage.state, stage.r#ref.as_ref().map_or(0, |r| r.revision))
            })
            .collect()
    })
}

#[tokio::test]
async fn pr_sync_merge_marks_pr_merged_and_settles_the_landing() {
    let (_dir, _clock, daemon) = open("pr-sync-merge").await;
    watch(&daemon, PR_248).await;
    stage_landing(&daemon).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(248, Ok(merged()));
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    daemon
        .host(|tx| {
            tx.enqueue(
                format!("{LANDING}:1#retry2"),
                "retry_landing",
                ("plan_nodes", NODE_MAP_VIEW),
                Vec::new(),
            );
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();

    sync.run_once(&daemon).await.expect("run once");

    assert_eq!(forge.calls(), 1);
    assert_eq!(
        pr(&daemon, PR_248).unwrap().queue_state,
        Some(v1::MergeQueueState::Merged as i32)
    );
    let states: Vec<_> = stage_states(&daemon).into_iter().map(|(s, _)| s).collect();
    let pending = Some(v1::LandingStageState::Pending as i32);
    assert_eq!(
        states,
        vec![
            pending,
            Some(v1::LandingStageState::Succeeded as i32),
            pending
        ],
        "a forge merge certifies only the merge stage; verify and cleanup stay recoverable"
    );
    let done = |key: &str| {
        count(
            &daemon,
            &format!("SELECT COUNT(*) FROM outbox WHERE intent_key = '{key}' AND state = 'done'"),
        )
    };
    assert_eq!(
        done(&format!("{LANDING}:1#retry2")),
        1,
        "the merge retry is settled"
    );
    assert_eq!(
        done(LANDING),
        0,
        "the landing intent still owns verify and cleanup"
    );
}

#[tokio::test]
async fn pr_sync_propagates_check_status_without_redundant_writes() {
    let (_dir, _clock, daemon) = open("pr-sync-checks").await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Ok(ForgePr {
            state: ForgePrState::Open,
            head_sha: HEAD_248.to_owned(),
            checks: Ok(vec![ForgeCheck {
                name: "forge-e2e".to_owned(),
                status: CheckStatus::Failure,
            }]),
        }),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    sync.run_once(&daemon).await.unwrap();
    let check_id = format!("check-{PR_248}-forge-e2e");
    let check = daemon
        .read(|s| s.get::<v1::PrCheck>(&check_id).cloned())
        .expect("check propagated");
    assert_eq!(check.status, Some(CheckStatus::Failure as i32));
    assert_eq!(check.head_sha, HEAD_248);
    assert_ne!(
        pr(&daemon, PR_248).unwrap().queue_state,
        Some(v1::MergeQueueState::Merged as i32)
    );

    let revision = check.r#ref.unwrap().revision;
    sync.run_once(&daemon).await.unwrap();
    let again = daemon
        .read(|s| s.get::<v1::PrCheck>(&check_id).cloned())
        .unwrap();
    assert_eq!(again.r#ref.unwrap().revision, revision);
}

#[tokio::test]
async fn pr_sync_rate_limit_waits_for_retry_after_per_repo() {
    let (_dir, clock, daemon) = open("pr-sync-429").await;
    watch(&daemon, PR_248).await;
    watch(&daemon, PR_193).await;
    let forge = Arc::new(FakeForge::default());
    let until = clock.now() + Duration::seconds(120);
    forge.answer(
        248,
        Err(ForgeError::RateLimited {
            after: None,
            until: Some(until),
        }),
    );
    forge.answer(
        193,
        Err(ForgeError::RateLimited {
            after: None,
            until: Some(until),
        }),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    sync.run_once(&daemon).await.unwrap();
    assert_eq!(forge.calls(), 1, "the second PR of a limited repo waits");
    assert_eq!(sync.not_before("github", SLUG), Some(until));

    clock.advance(Duration::seconds(119));
    sync.run_once(&daemon).await.unwrap();
    assert_eq!(forge.calls(), 1, "no request before Retry-After");

    clock.advance(Duration::seconds(1));
    forge.answer(248, Ok(merged()));
    forge.answer(193, Ok(merged()));
    sync.run_once(&daemon).await.unwrap();
    assert_eq!(forge.calls(), 3);
    assert_eq!(sync.not_before("github", SLUG), None);
}

#[tokio::test]
async fn pr_sync_secondary_limit_and_failures_back_off_exponentially_with_a_cap() {
    let (_dir, clock, daemon) = open("pr-sync-backoff").await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Err(ForgeError::RateLimited {
            after: None,
            until: None,
        }),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    let start = clock.now();
    sync.run_once(&daemon).await.unwrap();
    let first = sync.not_before("github", SLUG).unwrap() - start;
    assert!(first >= pr_sync::SECONDARY_LIMIT_FLOOR, "{first}");
    clock.advance(Duration::seconds(30));
    sync.run_once(&daemon).await.unwrap();
    assert_eq!(forge.calls(), 1, "secondary limit is never hot-looped");

    forge.answer(248, Err(ForgeError::Transient("upstream 502".into())));
    let mut last = Duration::zero();
    for _ in 0..12 {
        let at = sync.not_before("github", SLUG).unwrap();
        clock.set(at);
        let before = forge.calls();
        sync.run_once(&daemon).await.unwrap();
        assert_eq!(forge.calls(), before + 1);
        let delay = sync.not_before("github", SLUG).unwrap() - at;
        assert!(delay >= pr_sync::BASE_BACKOFF, "{delay}");
        assert!(
            delay <= pr_sync::MAX_BACKOFF + pr_sync::MAX_BACKOFF / 2,
            "{delay}"
        );
        if last < pr_sync::MAX_BACKOFF / 2 {
            assert!(delay > last, "{delay} after {last}");
        }
        last = delay;
    }
    assert!(last >= pr_sync::MAX_BACKOFF);
}

#[test]
fn pr_sync_parses_retry_after_and_rate_limit_reset_headers() {
    let now = DateTime::parse_from_rfc3339("2026-12-16T10:00:00Z")
        .unwrap()
        .to_utc();
    let headers = |pairs: &[(&'static str, &str)]| {
        let mut map = http::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().unwrap());
        }
        map
    };
    let limited = |after: Option<Duration>, until: Option<DateTime<Utc>>| {
        Some(ForgeError::RateLimited { after, until })
    };
    assert_eq!(
        pr_sync::rate_limited(429, &headers(&[("retry-after", "30")])),
        limited(Some(Duration::seconds(30)), None)
    );
    assert_eq!(
        pr_sync::rate_limited(
            429,
            &headers(&[("retry-after", "Wed, 16 Dec 2026 10:05:00 GMT")])
        ),
        limited(None, Some(now + Duration::minutes(5)))
    );
    let reset = now + Duration::seconds(900);
    let exhausted = [
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset", &*reset.timestamp().to_string()),
    ];
    assert_eq!(
        pr_sync::rate_limited(403, &headers(&exhausted)),
        limited(None, Some(reset))
    );
    let both = [exhausted[0], exhausted[1], ("retry-after", "30")];
    assert_eq!(
        pr_sync::rate_limited(403, &headers(&both)),
        limited(Some(Duration::seconds(30)), Some(reset)),
        "both hints are kept"
    );
    assert_eq!(
        pr_sync::rate_limited(429, &headers(&[])),
        limited(None, None)
    );
    assert_eq!(
        pr_sync::rate_limited(200, &headers(&[("x-ratelimit-remaining", "4999")])),
        None
    );
    assert_eq!(pr_sync::rate_limited(403, &headers(&[])), None);
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pr_sync_token_never_reaches_logs_errors_debug_or_sqlite() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let (dir, clock, daemon) = open("pr-sync-secret").await;
    watch(&daemon, PR_248).await;
    stage_landing(&daemon).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(248, Err(ForgeError::Unauthorized));
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    // Parallel tests may have cached `never` interest for these callsites before this scoped subscriber existed.
    tracing::callsite::rebuild_interest_cache();
    let failed = sync.run_once(&daemon).await.unwrap();
    clock.advance(pr_sync::MAX_BACKOFF * 2);
    forge.answer(248, Ok(merged()));
    let merged_report = sync.run_once(&daemon).await.unwrap();
    let request =
        pr_sync::github::pull_request_request(&ForgeToken::new(TOKEN), "o/r", 1).expect("request");

    let calls = forge.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "{failed:?} {merged_report:?}");
    assert!(
        calls.iter().all(|(_, _, t)| t == TOKEN),
        "the token reached the client, so the scans below can match it"
    );
    let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("forge poll failed"),
        "the failed poll is logged: {logs}"
    );
    let mut surfaces = vec![
        ("logs", logs),
        ("failed report", format!("{failed:?}")),
        ("merged report", format!("{merged_report:?}")),
        ("sync", format!("{sync:?}")),
        ("token", format!("{:?}", ForgeToken::new(TOKEN))),
        (
            "error",
            format!(
                "{:?} {}",
                ForgeError::Unauthorized,
                ForgeError::Unauthorized
            ),
        ),
        ("request", format!("{request:?}")),
        ("events", format!("{:?}", pr(&daemon, PR_248))),
    ];
    daemon.shutdown();
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = std::fs::read(&path).unwrap();
            surfaces.push(("sqlite", String::from_utf8_lossy(&bytes).into_owned()));
        }
    }
    for (surface, text) in surfaces {
        assert!(!text.contains(TOKEN), "token leaked into {surface}");
    }
}

#[tokio::test]
async fn pr_sync_without_a_token_skips_the_forge_and_backs_off() {
    let (_dir, _clock, daemon) = open("pr-sync-no-token").await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(248, Ok(merged()));
    let sync = PrSync::new(forge.clone(), Arc::new(MemoryVault::new()));

    sync.run_once(&daemon).await.unwrap();
    assert_eq!(forge.calls(), 0);
    assert!(sync.not_before("github", SLUG).is_some());
}

#[tokio::test]
async fn pr_sync_reobserving_merged_is_a_no_op() {
    let (_dir, _clock, daemon) = open("pr-sync-idempotent").await;
    watch(&daemon, PR_248).await;
    stage_landing(&daemon).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(248, Ok(merged()));
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    sync.run_once(&daemon).await.unwrap();
    let revision = pr_revision(&daemon, PR_248);
    let stages = stage_states(&daemon);
    let head = daemon.read(|s| s.tables.prs.len());

    sync.run_once(&daemon).await.unwrap();
    assert_eq!(
        forge.calls(),
        1,
        "a merged PR is terminal and no longer polled"
    );
    let replay = pr_sync::observe(&daemon, PR_248, &merged())
        .await
        .expect("re-observe");
    assert_eq!(replay, pr_sync::Observed::Merged { newly: false });
    assert_eq!(pr_revision(&daemon, PR_248), revision);
    assert_eq!(stage_states(&daemon), stages);
    assert_eq!(daemon.read(|s| s.tables.prs.len()), head);
}

#[tokio::test]
async fn pr_sync_tolerates_a_pr_unlinked_mid_poll() {
    let (_dir, _clock, daemon) = open("pr-sync-unlinked").await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(248, Ok(merged()));
    let mid = daemon.clone();
    forge.during_call(async move {
        edit(&mid, |tx| {
            tx.remove::<v1::PullRequest>(PR_248);
        })
        .await;
    });
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    sync.run_once(&daemon)
        .await
        .expect("unlink mid-poll is not an error");
    assert_eq!(forge.calls(), 1);
    assert!(
        pr(&daemon, PR_248).is_none(),
        "an unlinked PR is never resurrected"
    );
}

async fn first_round(binding: Binding, name: &str) -> (Arc<FakeForge>, PrSync, pr_sync::RunReport) {
    let (_dir, _clock, daemon) = open_with(name, binding).await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(248, Ok(merged()));
    let sync = PrSync::new(forge.clone(), vault_with_token().await);
    let report = sync.run_once(&daemon).await.expect("run once");
    (forge, sync, report)
}

#[tokio::test]
async fn pr_sync_resolves_owner_and_name_from_an_https_remote() {
    let (forge, _sync, report) = first_round(
        Binding::Remote("https://github.com/acme/atlas-app"),
        "pr-sync-https",
    )
    .await;
    assert_eq!(forge.repos(), vec![SLUG.to_owned()]);
    assert_eq!(report.merged, vec![PR_248.to_owned()]);
}

#[tokio::test]
async fn pr_sync_resolves_owner_and_name_from_ssh_remotes() {
    for (index, url) in [
        "git@github.com:acme/atlas-app.git",
        "ssh://git@github.com/acme/atlas-app.git",
        "ssh://git@github.com:22/acme/atlas-app",
    ]
    .into_iter()
    .enumerate()
    {
        let (forge, _sync, _) =
            first_round(Binding::Remote(url), &format!("pr-sync-ssh-{index}")).await;
        assert_eq!(forge.repos(), vec![SLUG.to_owned()], "{url}");
    }
}

#[tokio::test]
async fn pr_sync_skips_repos_without_a_github_remote_cleanly() {
    let cases = [
        (
            "gitlab",
            Binding::Remote("https://gitlab.com/acme/atlas-app.git"),
        ),
        (
            "lookalike",
            Binding::Remote("https://github.com.evil.test/acme/atlas-app.git"),
        ),
        ("no-remote", Binding::NoRemote),
        ("unbound", Binding::None),
    ];
    for (name, binding) in cases {
        let (forge, sync, report) = first_round(binding, &format!("pr-sync-skip-{name}")).await;
        assert_eq!(forge.calls(), 0, "{name}: no request");
        assert_eq!(report.failed, 0, "{name}");
        assert_eq!(report.unresolved, 1, "{name}: {report:?}");
        assert_eq!(sync.not_before("github", SLUG), None, "{name}: no backoff");
        assert_eq!(sync.not_before("github", REPO), None, "{name}: no backoff");
    }
}

#[tokio::test]
async fn pr_sync_passes_an_owner_and_name_repo_id_through() {
    let (_dir, _clock, daemon) = open_with("pr-sync-passthrough", Binding::None).await;
    daemon
        .host(|tx| {
            let mut pr = tx
                .get::<v1::PullRequest>(PR_92)
                .cloned()
                .expect("seeded pr");
            pr.repo_id = "acme/beacon".to_owned();
            pr.watched = true;
            tx.put(pr);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let forge = Arc::new(FakeForge::default());
    forge.answer_for("acme/beacon", 92, Ok(merged()));
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    let report = sync.run_once(&daemon).await.unwrap();
    assert_eq!(forge.repos(), vec!["acme/beacon".to_owned()]);
    assert_eq!(report.merged, vec![PR_92.to_owned()]);
}

#[tokio::test]
async fn pr_sync_spawned_loop_stops_on_daemon_shutdown() {
    let (_dir, _clock, daemon) = open("pr-sync-spawn").await;
    let forge = Arc::new(FakeForge::default());
    let sync = Arc::new(PrSync::new(forge, vault_with_token().await));
    let handle = pr_sync::spawn(daemon.clone(), sync, std::time::Duration::from_secs(3600));
    daemon.shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(10), handle)
        .await
        .expect("loop exits on shutdown")
        .expect("loop did not panic");
}

fn open_at(head: &str, checks: Vec<ForgeCheck>) -> ForgePr {
    ForgePr {
        state: ForgePrState::Open,
        head_sha: head.to_owned(),
        checks: Ok(checks),
    }
}

fn check(name: &str, status: CheckStatus) -> ForgeCheck {
    ForgeCheck {
        name: name.to_owned(),
        status,
    }
}

#[tokio::test]
async fn pr_sync_persists_the_forge_head_and_invalidates_old_head_state() {
    const NEW_HEAD: &str = "c0ffee9";
    let (_dir, _clock, daemon) = open("pr-sync-head").await;
    watch(&daemon, PR_248).await;
    daemon
        .host(|tx| {
            let mut pr = tx.get::<v1::PullRequest>(PR_248).cloned().unwrap();
            pr.approved_head_sha = Some(HEAD_248.to_owned());
            tx.put(pr);
            tx.put(v1::GuideEntry {
                r#ref: Some(tx.make_ref("guides", "guide-pr-248-1", 1)),
                pr_id: PR_248.to_owned(),
                ordinal: 1,
                title: "old head".to_owned(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let old_checks = daemon.read(|s| {
        s.tables
            .pr_checks
            .values()
            .filter(|c| c.pr_id == PR_248 && c.head_sha == HEAD_248)
            .count()
    });
    assert!(old_checks > 0, "the fixture seeds old-head checks");
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Ok(open_at(
            NEW_HEAD,
            vec![check("ci/build", CheckStatus::Success)],
        )),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    sync.run_once(&daemon).await.unwrap();

    let pr = pr(&daemon, PR_248).unwrap();
    assert_eq!(pr.head_sha, NEW_HEAD);
    assert_eq!(
        pr.approved_head_sha, None,
        "an approval of the old head is void"
    );
    daemon.read(|s| {
        assert!(
            s.tables.guides.values().all(|g| g.pr_id != PR_248),
            "old-head guide dropped"
        );
        let checks: Vec<_> = s
            .tables
            .pr_checks
            .values()
            .filter(|c| c.pr_id == PR_248)
            .collect();
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].head_sha, NEW_HEAD);
    });

    let revision = pr_revision(&daemon, PR_248);
    sync.run_once(&daemon).await.unwrap();
    assert_eq!(
        pr_revision(&daemon, PR_248),
        revision,
        "an unchanged head writes nothing"
    );
}

#[tokio::test]
async fn pr_sync_a_missing_pr_does_not_starve_its_repo() {
    let (_dir, _clock, daemon) = open("pr-sync-404").await;
    watch(&daemon, PR_193).await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(193, Err(ForgeError::NotFound));
    forge.answer(248, Ok(merged()));
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    let report = sync.run_once(&daemon).await.unwrap();
    assert_eq!(forge.calls(), 2, "the PR after the 404 is still polled");
    assert_eq!(report.merged, vec![PR_248.to_owned()]);
    assert_eq!(
        sync.not_before("github", SLUG),
        None,
        "a 404 never backs off the repo"
    );

    sync.run_once(&daemon).await.unwrap();
    assert_eq!(forge.calls(), 2, "the missing PR backs off on its own");
}

#[tokio::test]
async fn pr_sync_one_runs_success_never_erases_another_runs_failure() {
    let (_dir, _clock, daemon) = open("pr-sync-dup-checks").await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Ok(open_at(
            HEAD_248,
            vec![
                check("ci/test", CheckStatus::Failure),
                check("ci/test", CheckStatus::Success),
            ],
        )),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);
    sync.run_once(&daemon).await.unwrap();
    let status = daemon.read(|s| {
        s.get::<v1::PrCheck>(&format!("check-{PR_248}-ci/test"))
            .and_then(|c| c.status)
    });
    assert_eq!(status, Some(CheckStatus::Failure as i32));
}

const PULL_JSON: &[u8] = br#"{"state":"open","merged":false,"head":{"sha":"b21a4dc"}}"#;

/// Observes PR 248 with the check-run pages `page` serves (1-based), returning the checks and how many pages were read.
async fn checks_over(
    page: impl Fn(u32) -> String + Send + Sync,
) -> (Vec<(String, CheckStatus)>, usize) {
    let pages = std::sync::atomic::AtomicUsize::new(0);
    let observed = pr_sync::github::pull_request_with(SLUG, 248, |path: String| {
        let body = if path.contains("/check-runs") {
            assert!(
                path.split(['?', '&']).any(|param| param == "filter=all"),
                "GitHub defaults to filter=latest, which hides older runs: {path}"
            );
            pages.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let n = path
                .split("&page=")
                .nth(1)
                .and_then(|n| n.split('&').next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(1);
            bytes::Bytes::from(page(n))
        } else {
            bytes::Bytes::from_static(PULL_JSON)
        };
        async move { Ok(body) }
    })
    .await
    .unwrap();
    let mut checks: Vec<(String, CheckStatus)> = observed
        .checks
        .unwrap()
        .into_iter()
        .map(|c| (c.name, c.status))
        .collect();
    checks.sort_by(|a, b| a.0.cmp(&b.0));
    (checks, pages.into_inner())
}

fn runs_page(total: usize, runs: &[String]) -> String {
    format!(
        r#"{{"total_count":{total},"check_runs":[{}]}}"#,
        runs.join(",")
    )
}

fn run(id: u64, name: &str, conclusion: &str, suite: Option<u64>) -> String {
    let suite = suite.map_or(String::new(), |id| {
        format!(r#","check_suite":{{"id":{id}}}"#)
    });
    format!(
        r#"{{"id":{id},"name":"{name}","status":"completed","conclusion":"{conclusion}","app":{{"slug":"github-actions"}}{suite}}}"#
    )
}

#[tokio::test]
async fn pr_sync_github_checks_key_by_app_and_suiteless_runs_take_the_worst() {
    let (checks, _) = checks_over(|_| {
        r#"{"total_count":4,"check_runs":[
            {"id":10,"name":"test","status":"completed","conclusion":"failure","app":{"slug":"github-actions"}},
            {"id":11,"name":"test","status":"completed","conclusion":"success","app":{"slug":"circleci"}},
            {"id":20,"name":"lint","status":"completed","conclusion":"failure","app":{"slug":"github-actions"}},
            {"id":21,"name":"lint","status":"completed","conclusion":"success","app":{"slug":"github-actions"}}
        ]}"#
        .to_owned()
    })
    .await;
    assert_eq!(
        checks,
        vec![
            ("circleci/test".to_owned(), CheckStatus::Success),
            ("github-actions/lint".to_owned(), CheckStatus::Failure),
            ("github-actions/test".to_owned(), CheckStatus::Failure),
        ]
    );
}

#[tokio::test]
async fn pr_sync_github_a_later_suiteless_success_never_hides_a_failure() {
    let (checks, _) = checks_over(|_| {
        runs_page(
            2,
            &[
                run(50, "e2e", "failure", None),
                run(51, "e2e", "success", None),
            ],
        )
    })
    .await;
    assert_eq!(
        checks,
        vec![("github-actions/e2e".to_owned(), CheckStatus::Failure)]
    );
}

#[tokio::test]
async fn pr_sync_github_same_named_checks_in_distinct_suites_stay_distinct() {
    let (checks, _) = checks_over(|_| {
        runs_page(
            3,
            &[
                run(30, "test", "failure", Some(1)),
                run(31, "test", "success", Some(2)),
                run(32, "test", "success", Some(1)),
            ],
        )
    })
    .await;
    assert_eq!(
        checks,
        vec![
            ("github-actions/test#1".to_owned(), CheckStatus::Success),
            ("github-actions/test#2".to_owned(), CheckStatus::Success),
        ],
        "a rerun replaces its own suite's run; another suite's run stays its own check"
    );
    let (checks, _) = checks_over(|_| {
        runs_page(
            2,
            &[
                run(40, "test", "failure", Some(1)),
                run(39, "test", "success", Some(2)),
            ],
        )
    })
    .await;
    assert!(
        checks.contains(&("github-actions/test#1".to_owned(), CheckStatus::Failure)),
        "{checks:?}"
    );
}

#[tokio::test]
async fn pr_sync_github_reads_every_check_run_page() {
    let (checks, pages) = checks_over(|n| {
        let runs: Vec<String> = match n {
            1 => (0..100)
                .map(|i| run(i, &format!("ok-{i}"), "success", None))
                .collect(),
            _ => vec![run(500, "late", "failure", None)],
        };
        runs_page(101, &runs)
    })
    .await;
    assert_eq!(pages, 2);
    assert_eq!(checks.len(), 101);
    assert!(checks.contains(&("github-actions/late".to_owned(), CheckStatus::Failure)));
}

#[tokio::test]
async fn pr_sync_github_marks_capped_checks_incomplete() {
    let (checks, pages) = checks_over(|n| {
        let base = u64::from(n) * 1000;
        let runs: Vec<String> = (0..100)
            .map(|i| run(base + i, &format!("ok-{n}-{i}"), "success", None))
            .collect();
        runs_page(100_000, &runs)
    })
    .await;
    assert!(pages <= pr_sync::github::MAX_CHECK_PAGES, "{pages}");
    assert!(
        checks.contains(&(
            pr_sync::github::INCOMPLETE_CHECK.to_owned(),
            CheckStatus::Pending
        )),
        "a capped read can never gate green"
    );
}

async fn watch_beacon_passthrough(daemon: &AkortDaemon) {
    edit(daemon, |tx| {
        let mut pr = tx.get::<v1::PullRequest>(PR_92).cloned().unwrap();
        pr.repo_id = "acme/beacon".to_owned();
        pr.watched = true;
        tx.put(pr);
    })
    .await;
}

#[tokio::test]
async fn pr_sync_a_credential_failure_pauses_every_repo_on_that_token() {
    let cases = [
        (
            "limited",
            ForgeError::RateLimited {
                after: Some(Duration::seconds(120)),
                until: None,
            },
        ),
        ("unauthorized", ForgeError::Unauthorized),
    ];
    for (name, error) in cases {
        let (_dir, clock, daemon) = open(&format!("pr-sync-credential-{name}")).await;
        watch(&daemon, PR_248).await;
        watch_beacon_passthrough(&daemon).await;
        let forge = Arc::new(FakeForge::default());
        forge.answer(248, Err(error));
        forge.answer_for("acme/beacon", 92, Ok(merged()));
        let sync = PrSync::new(forge.clone(), vault_with_token().await);

        let report = sync.run_once(&daemon).await.unwrap();
        assert_eq!(forge.repos(), vec![SLUG.to_owned()], "{name}: {report:?}");
        let paused = sync.not_before("github", "acme/beacon");
        assert!(
            paused.is_some_and(|at| at > clock.now()),
            "{name}: {paused:?}"
        );

        clock.advance(Duration::seconds(10));
        sync.run_once(&daemon).await.unwrap();
        assert_eq!(forge.calls(), 1, "{name}: the token stays paused");
    }
}

async fn queue_landing(daemon: &AkortDaemon) {
    stage_landing(daemon).await;
    edit(daemon, |tx| {
        let mut pr = tx.get::<v1::PullRequest>(PR_248).cloned().unwrap();
        pr.approved_head_sha = Some(HEAD_248.to_owned());
        pr.queue_state = Some(v1::MergeQueueState::Queued as i32);
        tx.put(pr);
    })
    .await;
}

fn live_landing(daemon: &AkortDaemon) -> i64 {
    count(
        daemon,
        &format!("SELECT COUNT(*) FROM outbox WHERE intent_key = '{LANDING}' AND state != 'done'"),
    )
}

fn succeeded_stages(daemon: &AkortDaemon) -> usize {
    daemon.read(|s| {
        s.tables
            .landing_stages
            .values()
            .filter(|stage| stage.state == Some(v1::LandingStageState::Succeeded as i32))
            .count()
    })
}

#[tokio::test]
async fn pr_sync_a_pr_closed_without_merge_cancels_its_landing() {
    let (_dir, _clock, daemon) = open("pr-sync-closed").await;
    watch(&daemon, PR_248).await;
    queue_landing(&daemon).await;
    assert_eq!(live_landing(&daemon), 1);
    let forge = Arc::new(FakeForge::default());
    let closed = ForgePr {
        state: ForgePrState::Closed,
        ..open_at(HEAD_248, vec![])
    };
    forge.answer(248, Ok(closed));
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    let report = sync.run_once(&daemon).await.unwrap();
    assert!(report.merged.is_empty());
    assert_eq!(live_landing(&daemon), 0, "the queued landing is cancelled");
    assert_eq!(succeeded_stages(&daemon), 0, "nothing reports success");
    let pr = pr(&daemon, PR_248).unwrap();
    assert_eq!(pr.queue_state, Some(v1::MergeQueueState::Withdrawn as i32));
    assert_eq!(pr.approved_head_sha, None);

    let revision = pr_revision(&daemon, PR_248);
    sync.run_once(&daemon).await.unwrap();
    assert_eq!(
        pr_revision(&daemon, PR_248),
        revision,
        "re-observing closed writes nothing"
    );
}

#[tokio::test]
async fn pr_sync_a_merge_at_another_head_cancels_the_obsolete_landing() {
    const NEW_HEAD: &str = "c0ffee9";
    let (_dir, _clock, daemon) = open("pr-sync-obsolete").await;
    watch(&daemon, PR_248).await;
    queue_landing(&daemon).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Ok(ForgePr {
            state: ForgePrState::Merged,
            ..open_at(NEW_HEAD, vec![])
        }),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    sync.run_once(&daemon).await.unwrap();
    assert_eq!(
        live_landing(&daemon),
        0,
        "the old head's landing is cancelled"
    );
    assert_eq!(
        succeeded_stages(&daemon),
        0,
        "the old head's stages never succeed"
    );
    let pr = pr(&daemon, PR_248).unwrap();
    assert_eq!(pr.head_sha, NEW_HEAD);
    assert_eq!(pr.queue_state, Some(v1::MergeQueueState::Merged as i32));
}

#[tokio::test]
async fn pr_sync_requires_an_unambiguous_github_remote() {
    let fork_and_upstream = "[remote \"origin\"]\n\turl = git@github.com:me/atlas-app.git\n[remote \"upstream\"]\n\turl = https://github.com/acme/atlas-app\n";
    let two_unrelated = "[remote \"origin\"]\n\turl = https://github.com/me/other\n[remote \"mirror\"]\n\turl = https://github.com/acme/beacon\n";
    for (name, config) in [("fork", fork_and_upstream), ("unrelated", two_unrelated)] {
        let (forge, _sync, report) = first_round(
            Binding::Config(config),
            &format!("pr-sync-ambiguous-{name}"),
        )
        .await;
        assert_eq!(
            forge.calls(),
            0,
            "{name}: an ambiguous binding is never polled"
        );
        assert_eq!(report.failed, 0, "{name}");
        assert_eq!(report.unresolved, 1, "{name}: {report:?}");
    }
}

#[tokio::test]
async fn pr_sync_parses_legal_git_config_variations() {
    let config = "[remote \"fork\"]\n\turl = https://github.com/me/fork-x\n[Remote \"upstream\"] ; canonical\n\tURL = https://github.com/acme/atlas-app # primary\n";
    let (forge, _sync, _) = first_round(Binding::Config(config), "pr-sync-config-syntax").await;
    assert_eq!(forge.repos(), vec![SLUG.to_owned()]);
}

#[tokio::test]
async fn pr_sync_drops_a_result_for_a_pr_relinked_mid_poll() {
    let (_dir, _clock, daemon) = open("pr-sync-relink").await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(248, Ok(merged()));
    let mid = daemon.clone();
    forge.during_call(async move {
        edit(&mid, |tx| {
            let mut pr = tx.remove::<v1::PullRequest>(PR_248).unwrap();
            pr.lane_id = NODE_LOCATION_STREAM.to_owned();
            tx.put(pr);
        })
        .await;
    });
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    let report = sync.run_once(&daemon).await.unwrap();
    assert_eq!(forge.calls(), 1);
    assert!(report.merged.is_empty(), "{report:?}");
    let pr = pr(&daemon, PR_248).unwrap();
    assert_ne!(pr.queue_state, Some(v1::MergeQueueState::Merged as i32));
    assert_eq!(pr.lane_id, NODE_LOCATION_STREAM);
}

#[tokio::test]
async fn pr_sync_drops_a_result_after_a_repo_rebind_mid_poll() {
    let (dir, _clock, daemon) = open("pr-sync-rebind").await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(248, Ok(merged()));
    let mid = daemon.clone();
    let other = dir.path().join("other-repo").to_str().unwrap().to_owned();
    forge.during_call(async move {
        edit(&mid, move |tx| {
            tx.sql
                .execute(
                    "UPDATE project_repo_bindings SET repo_root = ?1 WHERE project_id = ?2",
                    rusqlite::params![other, PROJECT_ATLAS],
                )
                .unwrap();
        })
        .await;
    });
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    let report = sync.run_once(&daemon).await.unwrap();
    assert_eq!(forge.calls(), 1);
    assert!(report.merged.is_empty(), "{report:?}");
    assert_ne!(
        pr(&daemon, PR_248).unwrap().queue_state,
        Some(v1::MergeQueueState::Merged as i32)
    );
}

#[tokio::test]
async fn pr_sync_github_body_read_has_its_own_deadline() {
    let stalled = axum::body::Body::from_stream(tokio_stream::pending::<
        Result<bytes::Bytes, std::io::Error>,
    >());
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        pr_sync::github::read_body(stalled, std::time::Duration::ZERO),
    )
    .await
    .expect("the body deadline fires, not the test's safety net");
    assert!(matches!(read, Err(ForgeError::Transient(_))), "{read:?}");
}

#[tokio::test]
async fn pr_sync_github_a_check_failure_still_reports_the_pr_state() {
    let observed = pr_sync::github::pull_request_with(SLUG, 248, |path: String| async move {
        if path.contains("/check-runs") {
            Err(ForgeError::Transient("HTTP 502".into()))
        } else {
            Ok(bytes::Bytes::from_static(
                br#"{"state":"closed","merged":true,"head":{"sha":"b21a4dc"}}"#,
            ))
        }
    })
    .await
    .expect("the PR request succeeded");
    assert_eq!(observed.state, ForgePrState::Merged);
    assert_eq!(observed.head_sha, HEAD_248);
    assert_eq!(
        observed.checks,
        Err(ForgeError::Transient("HTTP 502".into()))
    );
}

#[tokio::test]
async fn pr_sync_a_check_failure_still_applies_the_merge_and_keeps_checks_stale() {
    let (_dir, clock, daemon) = open("pr-sync-check-failure").await;
    watch(&daemon, PR_248).await;
    let before: Vec<v1::PrCheck> = daemon.read(|s| {
        s.tables
            .pr_checks
            .values()
            .filter(|c| c.pr_id == PR_248)
            .cloned()
            .collect()
    });
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Ok(ForgePr {
            checks: Err(ForgeError::RateLimited {
                after: Some(Duration::seconds(60)),
                until: None,
            }),
            ..merged()
        }),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    let report = sync.run_once(&daemon).await.unwrap();
    assert_eq!(report.merged, vec![PR_248.to_owned()]);
    let after: Vec<v1::PrCheck> = daemon.read(|s| {
        s.tables
            .pr_checks
            .values()
            .filter(|c| c.pr_id == PR_248)
            .cloned()
            .collect()
    });
    assert_eq!(after, before, "unread checks stay as they were");
    assert_eq!(
        sync.not_before("github", SLUG),
        Some(clock.now() + Duration::seconds(60)),
        "the check request's rate limit still pauses the credential"
    );
}

#[tokio::test]
async fn pr_sync_rate_limit_hints_count_from_the_response_and_honor_both() {
    let (_dir, clock, daemon) = open("pr-sync-response-time").await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    let start = clock.now();
    forge.answer(
        248,
        Err(ForgeError::RateLimited {
            after: Some(Duration::seconds(120)),
            until: Some(start + Duration::seconds(60)),
        }),
    );
    let slow = clock.clone();
    forge.during_call(async move { slow.advance(Duration::seconds(10)) });
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    sync.run_once(&daemon).await.unwrap();
    assert_eq!(
        sync.not_before("github", SLUG),
        Some(start + Duration::seconds(130)),
        "Retry-After counts from the response, and the later hint wins"
    );

    forge.answer(
        248,
        Err(ForgeError::RateLimited {
            after: Some(Duration::seconds(30)),
            until: Some(start + Duration::seconds(900)),
        }),
    );
    clock.set(start + Duration::seconds(130));
    sync.run_once(&daemon).await.unwrap();
    assert_eq!(
        sync.not_before("github", SLUG),
        Some(start + Duration::seconds(900))
    );
}

#[tokio::test]
async fn pr_sync_a_claimed_landing_on_a_closed_pr_needs_attention() {
    let (_dir, _clock, daemon) = open("pr-sync-claimed").await;
    watch(&daemon, PR_248).await;
    queue_landing(&daemon).await;
    edit(&daemon, |tx| {
        tx.sql
            .execute(
                "UPDATE outbox SET state = 'claimed' WHERE intent_key = ?1",
                rusqlite::params![LANDING],
            )
            .unwrap();
        let id = format!("{LANDING}:0");
        let mut verify = tx.get::<v1::LandingStage>(&id).cloned().unwrap();
        verify.state = Some(v1::LandingStageState::Running as i32);
        tx.put(verify);
    })
    .await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Ok(ForgePr {
            state: ForgePrState::Closed,
            ..open_at(HEAD_248, vec![])
        }),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    sync.run_once(&daemon).await.unwrap();
    let ambiguous = Some(v1::LandingStageState::Ambiguous as i32);
    assert_eq!(
        stage_states(&daemon)
            .into_iter()
            .map(|(s, _)| s)
            .collect::<Vec<_>>(),
        vec![ambiguous; 3],
        "an in-flight landing on a closed PR is surfaced for attention, never left live or succeeded"
    );
    let revision = pr_revision(&daemon, PR_248);
    let stages = stage_states(&daemon);
    sync.run_once(&daemon).await.unwrap();
    assert_eq!(stage_states(&daemon), stages);
    assert_eq!(pr_revision(&daemon, PR_248), revision);
}

#[tokio::test]
async fn pr_sync_a_named_remote_on_another_forge_is_never_replaced() {
    let config = "[remote \"atlas-app\"]\n\turl = https://gitlab.com/acme/atlas-app.git\n[remote \"origin\"]\n\turl = https://github.com/acme/unrelated\n";
    let (forge, _sync, report) = first_round(Binding::Config(config), "pr-sync-named-gitlab").await;
    assert_eq!(forge.calls(), 0, "{report:?}");
    assert_eq!(report.unresolved, 1);
}

#[tokio::test]
async fn pr_sync_drops_a_result_after_an_identical_relink_mid_poll() {
    let (_dir, _clock, daemon) = open("pr-sync-identical-relink").await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(248, Ok(merged()));
    let mid = daemon.clone();
    forge.during_call(async move {
        let linked = pr(&mid, PR_248).unwrap();
        edit(&mid, |tx| {
            tx.remove::<v1::PullRequest>(PR_248);
        })
        .await;
        edit(&mid, move |tx| tx.put(linked)).await;
    });
    let sync = PrSync::new(forge.clone(), vault_with_token().await);

    let report = sync.run_once(&daemon).await.unwrap();
    assert_eq!(forge.calls(), 1);
    assert!(report.merged.is_empty(), "{report:?}");
    assert_ne!(
        pr(&daemon, PR_248).unwrap().queue_state,
        Some(v1::MergeQueueState::Merged as i32)
    );
}

#[tokio::test]
async fn pr_sync_a_complete_poll_clears_the_incomplete_marker() {
    let (_dir, _clock, daemon) = open("pr-sync-incomplete-marker").await;
    watch(&daemon, PR_248).await;
    let forge = Arc::new(FakeForge::default());
    let marker = pr_sync::github::INCOMPLETE_CHECK;
    forge.answer(
        248,
        Ok(open_at(
            HEAD_248,
            vec![
                check("ci/build", CheckStatus::Success),
                check(marker, CheckStatus::Pending),
            ],
        )),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);
    sync.run_once(&daemon).await.unwrap();
    let id = format!("check-{PR_248}-{marker}");
    assert!(daemon.read(|s| s.get::<v1::PrCheck>(&id).is_some()));

    forge.answer(
        248,
        Ok(open_at(
            HEAD_248,
            vec![check("ci/test", CheckStatus::Success)],
        )),
    );
    sync.run_once(&daemon).await.unwrap();
    assert!(
        daemon.read(|s| s.get::<v1::PrCheck>(&id).is_none()),
        "a complete read settles the truncation marker"
    );
    let build = format!("check-{PR_248}-ci/build");
    assert!(
        daemon.read(|s| s.get::<v1::PrCheck>(&build).is_none()),
        "a pass the complete read omits is not kept"
    );
}

fn seed_check(tx: &mut Tx, key: &str, pr_id: &str, name: &str, head: &str, status: CheckStatus) {
    tx.put(v1::PrCheck {
        r#ref: Some(tx.make_ref("pr_checks", key, 1)),
        pr_id: pr_id.to_owned(),
        name: name.to_owned(),
        status: Some(status as i32),
        head_sha: head.to_owned(),
        ..Default::default()
    });
}

#[tokio::test]
async fn pr_sync_never_touches_another_prs_check_at_a_colliding_key() {
    let (_dir, _clock, daemon) = open("pr-sync-check-key-collision").await;
    watch(&daemon, PR_248).await;
    let marker = pr_sync::github::INCOMPLETE_CHECK;
    let marker_key = format!("check-{PR_248}-{marker}");
    let build_key = format!("check-{PR_248}-ci/build");
    let (mk, bk) = (marker_key.clone(), build_key.clone());
    edit(&daemon, move |tx| {
        seed_check(tx, &mk, PR_193, "ci-9-x", "4e7a913", CheckStatus::Failure);
        seed_check(tx, &bk, PR_193, "ci-9-y", "4e7a913", CheckStatus::Failure);
    })
    .await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Ok(open_at(
            HEAD_248,
            vec![check("ci/build", CheckStatus::Success)],
        )),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);
    sync.run_once(&daemon).await.unwrap();

    for key in [marker_key, build_key] {
        let row = daemon.read(|s| s.get::<v1::PrCheck>(&key).cloned());
        let row = row.unwrap_or_else(|| panic!("{key}: another PR's check was deleted"));
        assert_eq!(row.pr_id, PR_193, "{key}");
        assert_eq!(row.status, Some(CheckStatus::Failure as i32), "{key}");
    }
}

#[tokio::test]
async fn pr_sync_a_failed_check_read_drops_an_old_heads_marker() {
    let (_dir, _clock, daemon) = open("pr-sync-stale-marker").await;
    watch(&daemon, PR_248).await;
    let marker = pr_sync::github::INCOMPLETE_CHECK;
    let key = format!("check-{PR_248}-{marker}");
    let seeded = key.clone();
    edit(&daemon, move |tx| {
        seed_check(tx, &seeded, PR_248, marker, "01d0ead", CheckStatus::Pending);
    })
    .await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Ok(ForgePr {
            checks: Err(ForgeError::Transient("HTTP 502".into())),
            ..open_at(HEAD_248, vec![])
        }),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);
    sync.run_once(&daemon).await.unwrap();
    assert!(
        daemon.read(|s| s.get::<v1::PrCheck>(&key).is_none()),
        "an old head's marker never stands for the current head"
    );
}

/// The PR-check half of the landing gate: no owned check at head, or any owned head check not passing, blocks green.
fn checks_block_green(daemon: &AkortDaemon, pr_id: &str, head: &str) -> bool {
    daemon.read(|s| {
        let at_head: Vec<_> = s
            .tables
            .pr_checks
            .values()
            .filter(|c| c.pr_id == pr_id && c.head_sha == head)
            .collect();
        at_head.is_empty()
            || at_head.iter().any(|c| {
                !matches!(
                    c.status.and_then(|raw| CheckStatus::try_from(raw).ok()),
                    Some(CheckStatus::Success | CheckStatus::Skipped)
                )
            })
    })
}

#[tokio::test]
async fn pr_sync_a_colliding_failed_check_fails_closed() {
    let marker = pr_sync::github::INCOMPLETE_CHECK;
    for marker_collides in [false, true] {
        let name = format!("pr-sync-collision-closed-{marker_collides}");
        let (_dir, _clock, daemon) = open(&name).await;
        watch(&daemon, PR_248).await;
        edit(&daemon, move |tx| {
            let test_key = format!("check-{PR_248}-ci/test");
            seed_check(
                tx,
                &test_key,
                PR_193,
                "other",
                "4e7a913",
                CheckStatus::Success,
            );
            if marker_collides {
                let key = format!("check-{PR_248}-{marker}");
                seed_check(tx, &key, PR_193, "other-2", "4e7a913", CheckStatus::Success);
            }
            let stale: Vec<String> = tx
                .rows::<v1::PrCheck>()
                .iter()
                .filter(|(_, c)| c.pr_id == PR_248)
                .map(|(k, _)| k.clone())
                .collect();
            for key in stale {
                tx.remove::<v1::PrCheck>(&key);
            }
        })
        .await;
        let forge = Arc::new(FakeForge::default());
        forge.answer(
            248,
            Ok(open_at(
                HEAD_248,
                vec![
                    check("ci/build", CheckStatus::Success),
                    check("ci/test", CheckStatus::Failure),
                ],
            )),
        );
        let sync = PrSync::new(forge.clone(), vault_with_token().await);
        sync.run_once(&daemon).await.unwrap();
        assert!(
            checks_block_green(&daemon, PR_248, HEAD_248),
            "marker collides: {marker_collides}"
        );
        let revision = |d: &AkortDaemon| {
            d.read(|s| {
                s.tables
                    .pr_checks
                    .values()
                    .filter(|c| c.pr_id == PR_248)
                    .map(|c| c.r#ref.as_ref().map_or(0, |r| r.revision))
                    .sum::<u64>()
            })
        };
        let before = revision(&daemon);
        sync.run_once(&daemon).await.unwrap();
        assert_eq!(revision(&daemon), before, "fail-closed state is stable");
    }
}

#[tokio::test]
async fn pr_sync_a_double_collision_holds_every_stored_check_of_the_pr() {
    let marker = pr_sync::github::INCOMPLETE_CHECK;
    let (_dir, _clock, daemon) = open("pr-sync-double-collision").await;
    watch(&daemon, PR_248).await;
    edit(&daemon, move |tx| {
        let owned: Vec<String> = tx
            .rows::<v1::PrCheck>()
            .iter()
            .filter(|(_, c)| c.pr_id == PR_248)
            .map(|(k, _)| k.clone())
            .collect();
        for key in owned {
            tx.remove::<v1::PrCheck>(&key);
        }
        let stored = format!("check-{PR_248}-ci/lint");
        seed_check(
            tx,
            &stored,
            PR_248,
            "ci/lint",
            HEAD_248,
            CheckStatus::Success,
        );
        let test_key = format!("check-{PR_248}-ci/test");
        seed_check(
            tx,
            &test_key,
            PR_193,
            "other",
            "4e7a913",
            CheckStatus::Success,
        );
        let marker_key = format!("check-{PR_248}-{marker}");
        seed_check(
            tx,
            &marker_key,
            PR_193,
            "other-2",
            "4e7a913",
            CheckStatus::Success,
        );
    })
    .await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Ok(open_at(
            HEAD_248,
            vec![check("ci/test", CheckStatus::Failure)],
        )),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);
    sync.run_once(&daemon).await.unwrap();
    assert!(
        checks_block_green(&daemon, PR_248, HEAD_248),
        "a stored passing check absent from the response must not leave CI green"
    );
}

#[tokio::test]
async fn pr_sync_a_complete_empty_poll_replaces_an_incomplete_polls_pass() {
    let (_dir, _clock, daemon) = open("pr-sync-authoritative-checks").await;
    watch(&daemon, PR_248).await;
    edit(&daemon, |tx| {
        let owned: Vec<String> = tx
            .rows::<v1::PrCheck>()
            .iter()
            .filter(|(_, c)| c.pr_id == PR_248)
            .map(|(k, _)| k.clone())
            .collect();
        for key in owned {
            tx.remove::<v1::PrCheck>(&key);
        }
    })
    .await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Ok(open_at(
            HEAD_248,
            vec![
                check("ci/build", CheckStatus::Success),
                check(pr_sync::github::INCOMPLETE_CHECK, CheckStatus::Pending),
            ],
        )),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);
    sync.run_once(&daemon).await.unwrap();

    forge.answer(248, Ok(open_at(HEAD_248, vec![])));
    sync.run_once(&daemon).await.unwrap();
    let passes = daemon.read(|s| {
        s.tables
            .pr_checks
            .values()
            .filter(|c| c.pr_id == PR_248 && c.status == Some(CheckStatus::Success as i32))
            .count()
    });
    assert_eq!(passes, 0, "the complete read is the whole check set");
    assert!(checks_block_green(&daemon, PR_248, HEAD_248));
}

/// Serves PR 248 open at `HEAD_248` through the production GitHub reader, with `pages` as its check-run pages.
struct PagedForge(fn(u32) -> String);

impl ForgeClient for PagedForge {
    fn pull_request<'a>(
        &'a self,
        _token: &'a ForgeToken,
        repo_id: &'a str,
        number: u64,
    ) -> Io<'a, Result<ForgePr, ForgeError>> {
        let pages = self.0;
        Box::pin(pr_sync::github::pull_request_with(
            repo_id,
            number,
            move |path: String| {
                let body = if path.contains("/check-runs") {
                    let n = path
                        .split("&page=")
                        .nth(1)
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(1);
                    bytes::Bytes::from(pages(n))
                } else {
                    bytes::Bytes::from_static(PULL_JSON)
                };
                async move { Ok(body) }
            },
        ))
    }
}

#[tokio::test]
async fn pr_sync_a_short_check_read_never_prunes_a_stored_failure() {
    let (_dir, _clock, daemon) = open("pr-sync-short-read").await;
    watch(&daemon, PR_248).await;
    let key = format!("check-{PR_248}-github-actions/e2e");
    let seeded = key.clone();
    edit(&daemon, move |tx| {
        seed_check(
            tx,
            &seeded,
            PR_248,
            "github-actions/e2e",
            HEAD_248,
            CheckStatus::Failure,
        );
    })
    .await;
    let forge = Arc::new(PagedForge(|_| {
        runs_page(
            3,
            &[
                run(1, "build", "success", None),
                run(2, "lint", "success", None),
            ],
        )
    }));
    let sync = PrSync::new(forge, vault_with_token().await);
    sync.run_once(&daemon).await.unwrap();
    let row = daemon.read(|s| s.get::<v1::PrCheck>(&key).cloned());
    assert_eq!(
        row.and_then(|r| r.status),
        Some(CheckStatus::Failure as i32),
        "a read short of total_count is incomplete and prunes nothing"
    );
    assert!(checks_block_green(&daemon, PR_248, HEAD_248));
}

#[tokio::test]
async fn pr_sync_a_clean_poll_after_a_collision_restores_real_statuses() {
    let (_dir, _clock, daemon) = open("pr-sync-collision-recovery").await;
    watch(&daemon, PR_248).await;
    let colliding = format!("check-{PR_248}-ci/test");
    let seeded = colliding.clone();
    edit(&daemon, move |tx| {
        seed_check(
            tx,
            &seeded,
            PR_193,
            "other",
            "4e7a913",
            CheckStatus::Success,
        );
    })
    .await;
    let forge = Arc::new(FakeForge::default());
    forge.answer(
        248,
        Ok(open_at(
            HEAD_248,
            vec![
                check("ci/build", CheckStatus::Success),
                check("ci/test", CheckStatus::Failure),
            ],
        )),
    );
    let sync = PrSync::new(forge.clone(), vault_with_token().await);
    sync.run_once(&daemon).await.unwrap();
    let build = format!("check-{PR_248}-ci/build");
    let status =
        |d: &AkortDaemon, key: &str| d.read(|s| s.get::<v1::PrCheck>(key).and_then(|c| c.status));
    assert_eq!(
        status(&daemon, &build),
        Some(CheckStatus::Pending as i32),
        "held"
    );

    let gone = colliding.clone();
    edit(&daemon, move |tx| {
        tx.remove::<v1::PrCheck>(&gone);
    })
    .await;
    sync.run_once(&daemon).await.unwrap();
    assert_eq!(status(&daemon, &build), Some(CheckStatus::Success as i32));
    assert_eq!(
        status(&daemon, &colliding),
        Some(CheckStatus::Failure as i32)
    );
    let pending = daemon.read(|s| {
        s.tables
            .pr_checks
            .values()
            .filter(|c| c.pr_id == PR_248 && c.status == Some(CheckStatus::Pending as i32))
            .count()
    });
    assert_eq!(pending, 0, "no synthetic hold lingers");
}
