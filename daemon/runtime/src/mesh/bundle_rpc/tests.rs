use std::path::Path;
use std::process::{Command, Stdio};

use super::*;
use crate::mesh::bundle::dispatch_in_ref;
use crate::mesh::bundle::test_support::host_git;
use crate::mesh::lane_process;
use crate::mesh::open_core::open_core;
use crate::mesh::quarantine::AttemptBinding;
use crate::mesh::test_host::CoreConfig;

fn mesh_ctx(env_id: &str) -> ConnCtx {
    use crate::mesh::{ChannelBinding, Locality, MeshPeer, Transport};
    ConnCtx {
        locality: Locality::Remote,
        transport: Transport::MeshNoise,
        binding: ChannelBinding::Noise([4; 32]),
        mesh_peer: Some(MeshPeer {
            env_id: env_id.to_owned(),
            noise_static: [1; 32],
        }),
        device_static: None,
    }
}

fn negotiation(tip: &str) -> v1::NegotiateBundleRefsRequest {
    v1::NegotiateBundleRefsRequest {
        repo_id: "repo1".into(),
        candidate_tips: vec![tip.to_owned()],
        ..Default::default()
    }
}

/// Two pinned origins, `env-a` and `env-b`, on a daemon with a mesh work root under `root`.
async fn two_origin_daemon(root: &Path) -> Arc<DaemonCore> {
    use crate::mesh::PeerPin;
    let daemon =
        open_core(CoreConfig::new(root.join("state")).with_mesh_work_root(root.join("work")))
            .expect("daemon");
    daemon
        .host(|tx| {
            for (env, key) in [("env-a", 1u8), ("env-b", 2u8)] {
                let pin = PeerPin {
                    env_id: env.into(),
                    ed25519_pub: [key; 32],
                    noise_x25519_pub: [key; 32],
                    sealing_x25519_pub: [key; 32],
                    revoked: false,
                };
                crate::mesh::pin_peer(tx, &pin, 1)?;
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("pins");
    daemon
}

fn scratch_root(tag: &str) -> PathBuf {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/{tag}-{}", &id[id.len() - 8..]));
    std::fs::create_dir_all(&root).expect("root");
    root
}

#[tokio::test]
async fn negotiation_refuses_revoked_and_unpinned_origins_before_any_mirror() {
    let root = scratch_root("akneg");
    let daemon = two_origin_daemon(&root).await;
    daemon
        .host(|tx| crate::mesh::revoke_peer_pin(tx, "env-b"))
        .await
        .expect("host")
        .expect("revoke");
    let tip = "a".repeat(40);
    for env in ["env-b", "env-c"] {
        let refused = negotiate_bundle_refs(&daemon, &mesh_ctx(env), negotiation(&tip)).await;
        assert!(refused.is_err(), "{env} must be refused");
    }
    assert!(
        !root.join("work/mirrors").exists(),
        "a refused negotiation never creates a mirror"
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
#[tokio::test]
async fn negotiation_answers_only_from_the_callers_own_mirror() {
    let root = scratch_root("akneg2");
    let daemon = two_origin_daemon(&root).await;
    let host = DispatchHost::new(
        &daemon,
        lane_process::test_launcher(daemon.mesh(), crate::SHIM_ENTRY),
    )
    .expect("host");
    let theirs = host.layout.mirror("env-a", "repo1").expect("mirror");
    host.owned_repo(&theirs, Vec::new()).expect("init");
    let src = root.join("src");
    std::fs::create_dir_all(&src).expect("src");
    host_git(&src, &["init", "-q", "-b", "main"]);
    std::fs::write(src.join("f.txt"), "secret\n").expect("write");
    host_git(&src, &["add", "-A"]);
    host_git(&src, &["commit", "-q", "-m", "a"]);
    let tip = host_git(&src, &["rev-parse", "HEAD"]);
    host_git(
        &src,
        &[
            "push",
            "-q",
            theirs.to_str().expect("utf8"),
            "main:refs/heads/base",
        ],
    );

    let probe = negotiate_with(&host, "env-b", &negotiation(&tip))
        .await
        .expect("answered");
    assert_eq!(
        probe.peer_base_sha, None,
        "env-b learns nothing about env-a's objects"
    );
    assert!(
        !host.layout.mirror("env-b", "repo1").expect("path").exists(),
        "negotiation never creates the caller's mirror"
    );
    let own = negotiate_with(&host, "env-a", &negotiation(&tip))
        .await
        .expect("answered");
    assert_eq!(own.peer_base_sha.as_deref(), Some(tip.as_str()));
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

/// A peer host over a two-origin daemon, with `env-a`'s `repo1` mirror holding `base`.
struct PeerFixture {
    root: PathBuf,
    daemon: Arc<DaemonCore>,
    host: DispatchHost,
    src: PathBuf,
    mirror: PathBuf,
    base: String,
}

impl Drop for PeerFixture {
    fn drop(&mut self) {
        self.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const STAGED_AT: i64 = 1_000;

/// `env-a`'s pinned ed25519 key in [`two_origin_daemon`].
const ENV_A_PIN: [u8; 32] = [1; 32];

fn ttl() -> i64 {
    i64::try_from(crate::mesh::quarantine::STAGED_ATTEMPT_TTL.as_millis()).expect("ttl")
}

/// One seeded `quarantine_attempts` row of dispatch `d1` in `env-a`'s `repo1`.
struct Seed {
    attempt: String,
    state: &'static str,
    staged_at: i64,
    pinned: Option<i64>,
    claimed: Option<i64>,
    bound: bool,
    with_ref: bool,
}

impl Seed {
    fn staged(attempt: impl Into<String>) -> Self {
        Self {
            attempt: attempt.into(),
            state: "staged",
            staged_at: STAGED_AT,
            pinned: None,
            claimed: None,
            bound: true,
            with_ref: true,
        }
    }
}

impl PeerFixture {
    async fn new(tag: &str) -> Self {
        let root = scratch_root(tag);
        let daemon = two_origin_daemon(&root).await;
        let host = DispatchHost::new(
            &daemon,
            lane_process::test_launcher(daemon.mesh(), crate::SHIM_ENTRY),
        )
        .expect("host");
        let mirror = host.layout.mirror("env-a", "repo1").expect("mirror");
        host.owned_repo(&mirror, Vec::new()).expect("init");
        let src = root.join("src");
        std::fs::create_dir_all(&src).expect("src");
        host_git(&src, &["init", "-q", "-b", "main"]);
        std::fs::write(src.join("f.txt"), "base\n").expect("write");
        host_git(&src, &["add", "-A"]);
        host_git(&src, &["commit", "-q", "-m", "base"]);
        let base = host_git(&src, &["rev-parse", "HEAD"]);
        host_git(
            &src,
            &[
                "push",
                "-q",
                mirror.to_str().expect("utf8"),
                "main:refs/heads/base",
            ],
        );
        Self {
            root,
            daemon,
            host,
            src,
            mirror,
            base,
        }
    }

    fn binding(&self) -> AttemptBinding {
        AttemptBinding {
            origin_env_id: "env-a".into(),
            repo_id: "repo1".into(),
            owner_epoch: 1,
            dispatch_fence: 1,
            ref_name: dispatch_in_ref("d1"),
        }
    }

    fn key(attempt: &str) -> AttemptKey {
        AttemptKey {
            dispatch_id: "d1".into(),
            attempt_id: attempt.into(),
            direction: QuarantineDirection::PeerReceive,
        }
    }

    async fn seed(&self, seeds: Vec<Seed>) {
        let tip = self.base.clone();
        let refs: String = seeds
            .iter()
            .filter(|seed| seed.with_ref)
            .map(|seed| format!("create refs/akort/staging/d1/{} {tip}\n", seed.attempt))
            .collect();
        let ttl = ttl();
        self.daemon
            .host(move |tx| {
                for seed in &seeds {
                    let (origin, repo) = if seed.bound {
                        (Some("env-a"), Some("repo1"))
                    } else {
                        (None, None)
                    };
                    tx.sql()
                        .execute(
                            "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state, tip_sha,
                                   origin_env_id, repo_id, owner_epoch, dispatch_fence, ref_name,
                                   staged_at_ms, gc_due_at_ms, pinned_at_ms, gc_claimed_at_ms, pin_ed25519)
                                 VALUES ('d1', ?1, 'peer_receive', ?2, ?3, ?4, ?5, 1, 1, 'refs/akort/dispatch/d1/in',
                                   ?6, ?6 + ?7, ?8, ?9, (SELECT ed25519_pub FROM mesh_peer_pins WHERE env_id = ?4))",
                            rusqlite::params![
                                seed.attempt,
                                seed.state,
                                tip,
                                origin,
                                repo,
                                seed.staged_at,
                                ttl,
                                seed.pinned,
                                seed.claimed
                            ],
                        )
                        .expect("seed");
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        if !refs.is_empty() {
            let out = Command::new("git")
                .arg("-C")
                .arg(&self.mirror)
                .args(["update-ref", "--stdin"])
                .stdin(Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write;
                    child
                        .stdin
                        .take()
                        .expect("stdin")
                        .write_all(refs.as_bytes())?;
                    child.wait()
                })
                .expect("refs");
            assert!(out.success());
        }
    }

    fn refs(&self) -> String {
        host_git(
            &self.mirror,
            &["for-each-ref", "--format=%(objectname) %(refname)"],
        )
    }

    fn has_ref(&self, attempt: &str) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(&self.mirror)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/akort/staging/d1/{attempt}"),
            ])
            .output()
            .expect("git")
            .status
            .success()
    }

    /// `(gc_claimed_at_ms, gc_done_at_ms, gc_due_at_ms)`.
    async fn gc(&self, attempt: &str) -> (Option<i64>, Option<i64>, Option<i64>) {
        let attempt = attempt.to_owned();
        self.daemon
            .query_ledger(move |sql| {
                Ok(sql.query_row(
                    "SELECT gc_claimed_at_ms, gc_done_at_ms, gc_due_at_ms FROM quarantine_attempts
                         WHERE dispatch_id = 'd1' AND attempt_id = ?1",
                    [attempt],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?)
            })
            .await
            .expect("row")
    }

    async fn pin(&self, attempt: &str, wnow: i64) -> bool {
        let (key, binding) = (Self::key(attempt), self.binding());
        self.daemon
            .host(move |tx| {
                crate::mesh::quarantine::pin_staged_attempt(tx.sql(), &key, &binding, wnow)
                    .map_err(|_| crate::error::issue(akort_proto::v1::IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("pin")
    }

    fn empty_delta_request(&self, attempt: &str) -> QuarantineRequest {
        let attempt_dir = self
            .host
            .layout
            .attempt_dir("d1", attempt)
            .expect("attempt");
        std::fs::create_dir_all(attempt_dir.join("rw")).expect("rw");
        QuarantineRequest {
            key: Self::key(attempt),
            binding: self.binding(),
            bundle: attempt_dir.join("rw/in.bundle"),
            attempt_dir,
            mirror: self.mirror.clone(),
            mirror_alternates: Vec::new(),
            advertised_ref: dispatch_in_ref("d1"),
            expected_prerequisites: Vec::new(),
            expected_tip: None,
            ro_dir: self.host.layout.ro_dir(),
        }
    }

    async fn rows(&self) -> i64 {
        self.daemon
            .query_ledger(|sql| {
                Ok(
                    sql.query_row("SELECT COUNT(*) FROM quarantine_attempts", [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .await
            .expect("count")
    }
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn empty_delta_naming_an_unchecked_ancestor_is_rejected() {
    let fx = PeerFixture::new("akem").await;
    std::fs::write(fx.src.join(".gitattributes"), "* filter=lfs\n").expect("attrs");
    host_git(&fx.src, &["add", "-A"]);
    host_git(&fx.src, &["commit", "-q", "-m", "unchecked"]);
    let ancestor = host_git(&fx.src, &["rev-parse", "HEAD"]);
    host_git(&fx.src, &["rm", "-q", ".gitattributes"]);
    host_git(&fx.src, &["commit", "-q", "-m", "checked"]);
    let checked = host_git(&fx.src, &["rev-parse", "HEAD"]);
    host_git(
        &fx.src,
        &[
            "push",
            "-q",
            fx.mirror.to_str().expect("utf8"),
            "main:refs/heads/checked",
        ],
    );
    let quarantine = fx.host.quarantine();
    stage_present_tip(
        &quarantine,
        &fx.empty_delta_request("e1"),
        &ancestor,
        &ENV_A_PIN,
    )
    .await
    .expect_err("the ancestor's tree was never S6-checked");
    assert!(!fx.has_ref("e1"));
    assert_eq!(
        fx.rows().await,
        0,
        "no attempt row before the tree checks pass"
    );
    let staged = stage_present_tip(
        &quarantine,
        &fx.empty_delta_request("e2"),
        &checked,
        &ENV_A_PIN,
    )
    .await
    .expect("a clean tip stages");
    let Staged::Done(staged) = staged else {
        panic!("{staged:?}");
    };
    assert_eq!(staged.tip_sha.as_deref(), Some(checked.as_str()));
    assert!(fx.has_ref("e2"));
}

#[tokio::test]
async fn stream_git_bundle_answers_unavailable_until_peer_lanes_are_ready() {
    let root = scratch_root("aknr");
    let daemon = two_origin_daemon(&root).await;
    let ctx = ConnCtx {
        mesh_peer: Some(crate::mesh::MeshPeer {
            env_id: "env-a".into(),
            noise_static: [1; 32],
        }),
        ..ConnCtx::from_peer_transport(crate::identity::PeerTransport::InProcess)
    };
    let chunks = tokio_stream::iter(Vec::<Result<v1::BundleChunk, tonic::Status>>::new());
    let refused = stream_git_bundle(&daemon, &ctx, chunks)
        .await
        .expect_err("not ready");
    assert_eq!(refused.code(), tonic::Code::Unavailable, "{refused:?}");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn a_re_pair_under_a_new_key_never_stages_a_receive_verified_under_the_old_one() {
    let fx = PeerFixture::new("akrp").await;
    let new_key = [3u8; 32];
    fx.daemon
        .host(move |tx| {
            crate::mesh::revoke_peer_pin(tx, "env-a")?;
            let pin = crate::mesh::PeerPin {
                env_id: "env-a".into(),
                ed25519_pub: new_key,
                noise_x25519_pub: new_key,
                sealing_x25519_pub: new_key,
                revoked: false,
            };
            crate::mesh::pin_peer(tx, &pin, 2)
        })
        .await
        .expect("host")
        .expect("re-pair");
    let quarantine = fx.host.quarantine();
    stage_present_tip(
        &quarantine,
        &fx.empty_delta_request("e1"),
        &fx.base,
        &ENV_A_PIN,
    )
    .await
    .expect_err("verified under the revoked key");
    let state: String = fx
        .daemon
        .query_ledger(|sql| {
            Ok(sql.query_row(
                "SELECT state FROM quarantine_attempts WHERE attempt_id = 'e1'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("row");
    assert_eq!(state, "imported_unreferenced", "never staged");
    let staged = stage_present_tip(
        &quarantine,
        &fx.empty_delta_request("e2"),
        &fx.base,
        &new_key,
    )
    .await
    .expect("the live key stages");
    assert!(matches!(staged, Staged::Done(_)), "{staged:?}");
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn a_vanished_empty_delta_tip_is_typed_missing() {
    let fx = PeerFixture::new("akvm").await;
    std::fs::write(fx.src.join("g.txt"), "g\n").expect("write");
    host_git(&fx.src, &["add", "-A"]);
    host_git(&fx.src, &["commit", "-q", "-m", "never sent"]);
    let vanished = host_git(&fx.src, &["rev-parse", "HEAD"]);
    let request = fx.empty_delta_request("e1");
    let staged = stage_present_tip(&fx.host.quarantine(), &request, &vanished, &ENV_A_PIN)
        .await
        .expect("typed, not an error");
    let Staged::Missing(shas) = staged else {
        panic!("{staged:?}");
    };
    assert_eq!(shas, vec![vanished]);
    assert_eq!(
        missing_receipt("d1", shas)
            .missing
            .map(|missing| missing.shas.len()),
        Some(1)
    );
    assert!(!request.attempt_dir.exists());
    assert_eq!(fx.rows().await, 0);
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn staged_attempts_past_ttl_are_collected_unless_started_or_unproven() {
    let fx = PeerFixture::new("akgc1").await;
    let wnow = STAGED_AT + ttl() + 1;
    fx.seed(vec![
        Seed::staged("old"),
        Seed {
            pinned: Some(STAGED_AT + 5),
            ..Seed::staged("started")
        },
        Seed {
            staged_at: wnow - 10,
            ..Seed::staged("young")
        },
        Seed {
            state: "imported_unreferenced",
            ..Seed::staged("unproven")
        },
    ])
    .await;
    let before = fx.refs();
    let pass = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
    assert_eq!(
        pass,
        GcPass {
            processed: 1,
            more: false
        }
    );
    assert!(!fx.has_ref("old"), "AttemptKey::staging_ref() is removed");
    let kept: Vec<&str> = before
        .lines()
        .filter(|line| !line.ends_with("refs/akort/staging/d1/old"))
        .collect();
    assert_eq!(
        fx.refs(),
        kept.join("\n"),
        "every other ref is byte-identical"
    );
    assert_eq!(
        fx.gc("old").await,
        (Some(wnow), Some(wnow), Some(STAGED_AT + ttl()))
    );
    for attempt in ["started", "young", "unproven"] {
        assert_eq!(fx.gc(attempt).await.1, None, "{attempt}");
    }
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn gc_claim_before_admit_refuses_a_new_start_but_not_an_exact_replay() {
    let fx = PeerFixture::new("akgc2").await;
    let wnow = STAGED_AT + ttl() + 1;
    fx.seed(vec![
        Seed::staged("fresh"),
        Seed {
            pinned: Some(STAGED_AT + 5),
            ..Seed::staged("replayed")
        },
    ])
    .await;
    collect_staged_attempts(&fx.host, wnow).await.expect("pass");
    assert_eq!(fx.gc("fresh").await.0, Some(wnow), "claimed");
    assert!(
        !fx.pin("fresh", wnow).await,
        "a new Start after the claim is refused"
    );
    assert!(
        !fx.pin("fresh", STAGED_AT + 1).await,
        "the claim alone refuses it, even inside the TTL"
    );
    assert!(
        fx.pin("replayed", wnow).await,
        "an exact replay stays admitted"
    );
    assert!(fx.has_ref("replayed"));
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn admit_before_gc_claim_pins_the_attempt() {
    let fx = PeerFixture::new("akgc3").await;
    fx.seed(vec![Seed::staged("a")]).await;
    assert!(fx.pin("a", STAGED_AT + 1).await);
    let pass = collect_staged_attempts(&fx.host, STAGED_AT + 2 * ttl())
        .await
        .expect("pass");
    assert_eq!(pass.processed, 0, "a pinned row leaves the GC index");
    assert!(fx.has_ref("a"));
    assert_eq!(fx.gc("a").await.0, None);
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn restart_after_ref_deletion_before_gc_done_completes_idempotently() {
    let fx = PeerFixture::new("akgc4").await;
    let wnow = STAGED_AT + ttl() + 1;
    fx.seed(vec![
        Seed {
            claimed: Some(5),
            with_ref: false,
            ..Seed::staged("gone")
        },
        Seed {
            claimed: Some(5),
            ..Seed::staged("kept")
        },
    ])
    .await;
    let pass = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
    assert_eq!(pass.processed, 2);
    for attempt in ["gone", "kept"] {
        let (claimed, done, _) = fx.gc(attempt).await;
        assert_eq!(
            claimed,
            Some(5),
            "{attempt}: the resume branch runs no claim tx"
        );
        assert_eq!(done, Some(wnow), "{attempt}");
    }
    assert!(!fx.has_ref("kept"));
    let again = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
    assert_eq!(again.processed, 0);
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn an_eligible_row_behind_a_fully_pinned_and_failing_batch_is_collected() {
    let fx = PeerFixture::new("akgc5").await;
    let mut seeds: Vec<Seed> = (0..10)
        .map(|i| Seed {
            pinned: Some(STAGED_AT + 1),
            ..Seed::staged(format!("pinned{i}"))
        })
        .collect();
    seeds.extend((0..GC_BATCH).map(|i| Seed {
        bound: false,
        with_ref: false,
        ..Seed::staged(format!("failing{i}"))
    }));
    seeds.push(Seed {
        staged_at: STAGED_AT + 1_000,
        ..Seed::staged("eligible")
    });
    fx.seed(seeds).await;
    let wnow = STAGED_AT + 1_000 + ttl() + 1;
    let first = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
    assert_eq!(
        first,
        GcPass {
            processed: GC_BATCH,
            more: true
        }
    );
    assert!(fx.has_ref("eligible"));
    let backed_off = fx.gc("failing0").await;
    assert!(backed_off.2.is_some_and(|due| due > wnow), "{backed_off:?}");
    assert_eq!(backed_off.1, None);
    let second = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
    assert_eq!(
        second,
        GcPass {
            processed: 1,
            more: false
        }
    );
    assert!(!fx.has_ref("eligible"));
    assert!(fx.has_ref("pinned0"));
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn a_full_batch_of_already_claimed_rows_is_resumed_and_does_not_hide_an_eligible_row() {
    let fx = PeerFixture::new("akgc6").await;
    let mut seeds: Vec<Seed> = (0..GC_BATCH)
        .map(|i| Seed {
            claimed: Some(5),
            with_ref: i % 2 == 0,
            ..Seed::staged(format!("claimed{i}"))
        })
        .collect();
    seeds.push(Seed {
        staged_at: STAGED_AT + 1_000,
        ..Seed::staged("eligible")
    });
    fx.seed(seeds).await;
    let wnow = STAGED_AT + 1_000 + ttl() + 1;
    let first = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
    assert_eq!(
        first,
        GcPass {
            processed: GC_BATCH,
            more: true
        }
    );
    for i in 0..GC_BATCH {
        let attempt = format!("claimed{i}");
        assert_eq!(
            fx.gc(&attempt).await,
            (Some(5), Some(wnow), Some(STAGED_AT + ttl()))
        );
        assert!(!fx.has_ref(&attempt));
    }
    assert!(fx.has_ref("eligible"));
    let second = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
    assert_eq!(
        second,
        GcPass {
            processed: 1,
            more: false
        }
    );
    assert!(!fx.has_ref("eligible"));
}
