use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use akort_daemon_kernel::outbox::{OUTBOX_KIND_SEND, OUTBOX_KIND_STEER};
use akort_daemon_workspace::artifacts::write_artifact_blob;
use akort_proto::v1;

use super::paths::{attachments_path, file_name, is_file_name, turn_folder};
use super::write::place;
use super::{is_own_file, sweep};
use crate::daemon::AkortDaemon;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::session_store::{self as store, HandleState};
use crate::state::{ActiveAttempt, AgentMeta, AttemptKey, AttemptKind, AttemptPhase};

const PNG: &[u8] = b"not really a picture";
const BIG: u64 = 100 * 1024 * 1024;

struct World {
    daemon: Arc<AkortDaemon>,
    dir: TempDir,
}

impl World {
    fn new(label: &str) -> Self {
        let dir = TempDir::new(label);
        chmod(&dir.0, 0o700);
        let daemon = ts::open(&dir, ts::clock());
        Self { daemon, dir }
    }

    fn restarted(self) -> Self {
        let Self { daemon, dir } = self;
        drop(daemon);
        let daemon = ts::open(&dir, ts::clock());
        Self { daemon, dir }
    }

    fn state(&self) -> &Path {
        self.daemon.state_dir()
    }

    fn stored(&self, name: &str, bytes: &[u8]) -> v1::Attachment {
        v1::Attachment {
            id: "artifact-1".into(),
            media_type: "image/png".into(),
            byte_size: bytes.len() as u64,
            sha256: write_artifact_blob(self.state(), bytes).unwrap(),
            name: name.into(),
            ..Default::default()
        }
    }

    fn blob(&self, attachment: &v1::Attachment) -> PathBuf {
        self.state()
            .join("artifacts/sha256")
            .join(&attachment.sha256)
    }

    fn folder(&self, agent: &str, intent: &str) -> PathBuf {
        attachments_path(self.state(), agent)
            .unwrap()
            .join(turn_folder(intent))
    }

    /// Places one small file and answers its path.
    async fn placed(&self, agent: &str, intent: &str) -> PathBuf {
        let list = [self.stored("a.png", PNG)];
        place(&self.daemon, agent, intent, &list).await.unwrap();
        let path = self.folder(agent, intent).join("1-a.png");
        assert_eq!(std::fs::read(&path).unwrap(), PNG);
        path
    }

    /// Makes a placed file count as big without using disk space.
    fn grow(&self, agent: &str, intent: &str) {
        let path = self.folder(agent, intent).join("1-a.png");
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(BIG).unwrap();
    }

    fn has(&self, agent: &str, intent: &str) -> bool {
        self.folder(agent, intent).exists()
    }

    async fn agent(&self, agent: &str, mission: &str) {
        ts::seed_agent(&self.daemon, agent, v1::AgentState::Waiting).await;
        let (agent, mission_id) = (agent.to_owned(), mission.to_owned());
        store::write(&self.daemon, move |tx| {
            let meta = AgentMeta {
                mission_id,
                ..Default::default()
            };
            tx.internal().agents.insert(agent, meta);
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn mission(&self, id: &str, archived: bool) {
        let id = id.to_owned();
        store::write(&self.daemon, move |tx| {
            let mission = v1::Mission {
                r#ref: Some(tx.make_ref("missions", &id, 1)),
                archived,
                ..Default::default()
            };
            tx.put(mission);
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn outbox(
        &self,
        agent: &str,
        intent: &str,
        kind: &'static str,
        state: &'static str,
        turn: u64,
    ) {
        let (agent, intent) = (agent.to_owned(), intent.to_owned());
        let payload = serde_json::json!({ "turn_generation": turn }).to_string();
        store::write(&self.daemon, move |tx| {
            tx.sql.execute(
                "INSERT INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
                 VALUES (?1, ?2, ?3, ?4, 1, 0, 'agents', ?5)",
                rusqlite::params![intent, kind, payload.into_bytes(), state, agent],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn open_turn(&self, agent: &str, intent: &str, turn: u64) {
        let agent = agent.to_owned();
        let attempt = ActiveAttempt {
            intent_key: intent.to_owned(),
            turn_id: format!("turn-{turn}"),
            turn_generation: turn,
            kind: AttemptKind::Send,
            key: AttemptKey {
                harness_key: "claude".into(),
                provider_key: "anthropic".into(),
                account_key: "acct".into(),
            },
            session_gen: 1,
            session_bind_token: "bind-1".into(),
            pin_generation: 1,
            phase: AttemptPhase::Accepted {
                provider_turn_id: None,
            },
        };
        store::write(&self.daemon, move |tx| {
            let meta = tx.internal().agents.get_mut(&agent).unwrap();
            meta.active_attempt = Some(attempt);
            Ok(())
        })
        .await
        .unwrap();
    }
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

#[test]
fn a_name_becomes_one_safe_component_with_its_extension() {
    assert_eq!(file_name(1, "screenshot.png"), "1-screenshot.png");
    assert_eq!(file_name(2, "../../etc/passwd"), "2-_.._etc_passwd");
    assert_eq!(file_name(3, "a\u{202e}b\n c.txt"), "3-a_b_c.txt");
    assert_eq!(file_name(4, ""), "4-file");
    assert_eq!(file_name(5, ".."), "5-file");
    let long = file_name(16, &format!("{}.jpeg", "ş".repeat(300)));
    assert_eq!(long.len(), 100);
    assert!(long.starts_with("16-") && long.ends_with(".jpeg"), "{long}");
    let odd = file_name(1, &format!("a.{}", "b".repeat(300)));
    assert_eq!(odd.len(), 100);
    for made in [long.as_str(), odd.as_str(), "1-file", "4-a-b.png"] {
        assert!(is_file_name(made), "{made}");
    }
    for other in ["", "file", "0-a", "1-", "-a", ".1-a.tmp.0190", "1-a b"] {
        assert!(!is_file_name(other), "{other}");
    }
}

/// T32, without the sandbox: what is placed is private, read-only by its mount, and nobody else's.
#[tokio::test]
async fn placed_files_are_private_and_belong_to_one_agent() {
    let world = World::new("attach-private");
    let mine = world.placed("a1", "send-1").await;
    let other = world.placed("a2", "send-1").await;

    assert_eq!(mode(&mine), 0o600);
    for folder in mine.ancestors().skip(1).take(4) {
        assert_eq!(mode(folder), 0o700, "{}", folder.display());
    }
    assert_ne!(
        std::fs::metadata(&mine).unwrap().ino(),
        std::fs::metadata(world.blob(&world.stored("a.png", PNG)))
            .unwrap()
            .ino(),
        "a copy, never a link to the stored original"
    );
    assert!(is_own_file(world.state(), "a1", &mine));
    assert!(is_own_file(world.state(), "a2", &other));
    assert!(!is_own_file(world.state(), "a1", &other));
    assert!(
        !is_own_file(world.state(), "a", &mine),
        "a prefix of the id"
    );
    let folder = mine.parent().unwrap();
    assert!(!is_own_file(world.state(), "a1", folder));
    assert!(!is_own_file(
        world.state(),
        "a1",
        &folder.join("../../../a2/attachments/x/1-a.png")
    ));
    assert!(!is_own_file(world.state(), "a1", Path::new("1-a.png")));
    let restarted = world.restarted();
    assert!(is_own_file(restarted.state(), "a1", &mine));
}

/// T33: a missing or altered original fails the send.
#[tokio::test]
async fn a_missing_or_damaged_original_fails_with_a_reason() {
    let world = World::new("attach-missing");
    let (good, bad) = (world.stored("a.png", PNG), world.stored("b.png", b"other"));
    let refusal = |list: Vec<v1::Attachment>| {
        let daemon = world.daemon.clone();
        async move { place(&daemon, "a1", "send-1", &list).await.err().unwrap() }
    };

    let wrong_size = v1::Attachment {
        byte_size: 4,
        ..bad.clone()
    };
    let reason = refusal(vec![good.clone(), wrong_size]).await;
    assert!(
        reason.contains("2-b.png") && reason.contains("damaged"),
        "{reason}"
    );

    let blob = world.blob(&bad);
    std::fs::remove_file(&blob).unwrap();
    std::fs::write(&blob, b"OTHER").unwrap();
    chmod(&blob, 0o600);
    let reason = refusal(vec![good.clone(), bad.clone()]).await;
    assert!(reason.contains("damaged"), "{reason}");

    std::fs::remove_file(&blob).unwrap();
    let reason = refusal(vec![good, bad]).await;
    assert!(reason.contains("missing"), "{reason}");
}

/// T33: a crafted name stays inside the folder.
#[tokio::test]
async fn a_crafted_name_stays_in_the_turn_folder() {
    let world = World::new("attach-crafted");
    let list = [world.stored("../../../../escape.png", PNG)];
    let files = place(&world.daemon, "a1", "send-1", &list).await.unwrap();
    let folder = world.folder("a1", "send-1");
    let names: Vec<_> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names.len(), 1);
    assert!(is_file_name(&names[0]), "{names:?}");
    assert_eq!(
        files.block,
        format!(
            "[Attachments: open these files]\n- {} (image/png, {} bytes)",
            folder.join(&names[0]).display(),
            PNG.len()
        )
    );
}

/// T33: an exact copy is used again, an altered one is replaced.
#[tokio::test]
async fn a_redelivery_reuses_an_exact_copy_and_replaces_an_altered_one() {
    let world = World::new("attach-reuse");
    let path = world.placed("a1", "send-1").await;
    let ino = |path: &Path| std::fs::symlink_metadata(path).unwrap().ino();
    let first = ino(&path);
    world.placed("a1", "send-1").await;
    assert_eq!(ino(&path), first, "an exact copy is not written again");

    let altered: Vec<u8> = PNG.iter().rev().copied().collect();
    std::fs::write(&path, altered).unwrap();
    world.placed("a1", "send-1").await;

    std::fs::hard_link(&path, world.dir.0.join("second-name")).unwrap();
    assert!(!is_own_file(world.state(), "a1", &path), "a second link");
    world.placed("a1", "send-1").await;
    assert_eq!(std::fs::metadata(&path).unwrap().nlink(), 1);

    chmod(&path, 0o644);
    world.placed("a1", "send-1").await;
    assert_eq!(mode(&path), 0o600);

    let outside = world.dir.0.join("outside");
    std::fs::write(&outside, b"mine").unwrap();
    std::fs::remove_file(&path).unwrap();
    symlink(&outside, &path).unwrap();
    assert!(!is_own_file(world.state(), "a1", &path), "a linked file");
    world.placed("a1", "send-1").await;
    assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
    assert_eq!(std::fs::read(&outside).unwrap(), b"mine");
}

/// T54: a link at any folder level is refused for writing, reuse, approval and cleanup.
#[tokio::test]
async fn a_link_at_any_level_is_refused_everywhere() {
    for level in 0..4 {
        let world = World::new("attach-links");
        let path = world.placed("a1", "send-1").await;
        let linked = path.ancestors().nth(level + 1).unwrap().to_owned();
        let below = path.strip_prefix(&linked).unwrap().to_owned();
        let moved = world.dir.0.join("moved");
        std::fs::rename(&linked, &moved).unwrap();
        symlink(&moved, &linked).unwrap();
        assert!(path.exists(), "the link leads to the file");

        let list = [world.stored("a.png", PNG)];
        let written = place(&world.daemon, "a1", "send-1", &list).await;
        assert!(written.is_err(), "level {level}");
        assert!(!is_own_file(world.state(), "a1", &path), "level {level}");
        sweep(&world.daemon).await;
        assert!(
            moved.join(&below).exists(),
            "level {level}: cleanup followed the link"
        );
    }
}

#[tokio::test]
async fn a_folder_with_any_other_mode_is_refused() {
    let world = World::new("attach-modes");
    let path = world.placed("a1", "send-1").await;
    let attachments = path.ancestors().nth(2).unwrap().to_owned();
    for other in [0o500, 0o750, 0o1700] {
        chmod(&attachments, other);
        let list = [world.stored("a.png", PNG)];
        let written = place(&world.daemon, "a1", "send-2", &list).await;
        assert!(written.is_err(), "{other:o}");
        assert!(!is_own_file(world.state(), "a1", &path), "{other:o}");
    }
    chmod(&attachments, 0o700);
    assert!(is_own_file(world.state(), "a1", &path));
}

/// T55: only turns that nothing can read any more are pruned, also after a restart.
#[tokio::test]
async fn pruning_keeps_every_turn_that_may_still_be_read() {
    let world = World::new("attach-prune");
    world.agent("a1", "m1").await;
    let intents = ["old", "active", "steered", "steered-before", "queued"];
    for intent in intents {
        world.placed("a1", intent).await;
    }
    // Grown only now, so that placing one does not prune another before its records exist.
    for intent in intents {
        world.grow("a1", intent);
    }
    world.outbox("a1", "old", OUTBOX_KIND_SEND, "done", 1).await;
    world
        .outbox("a1", "steered-before", OUTBOX_KIND_STEER, "done", 1)
        .await;
    world
        .outbox("a1", "active", OUTBOX_KIND_SEND, "done", 2)
        .await;
    world
        .outbox("a1", "steered", OUTBOX_KIND_STEER, "done", 2)
        .await;
    world
        .outbox("a1", "queued", OUTBOX_KIND_SEND, "pending", 3)
        .await;
    world.open_turn("a1", "active", 2).await;

    let world = world.restarted();
    world.placed("a1", "current").await;

    for kept in ["active", "steered", "queued", "current"] {
        assert!(world.has("a1", kept), "{kept} was pruned");
    }
    for gone in ["old", "steered-before"] {
        assert!(!world.has("a1", gone), "{gone} was kept");
    }
}

#[tokio::test]
async fn pruning_starts_with_the_oldest_and_stops_below_the_limit() {
    let world = World::new("attach-oldest");
    world.agent("a1", "m1").await;
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    for (intent, age) in [("third", 3), ("first", 1), ("second", 2)] {
        world.placed("a1", intent).await;
        world.placed("a2", intent).await;
        world.grow("a1", intent);
        let folder = std::fs::File::open(world.folder("a1", intent)).unwrap();
        folder
            .set_modified(start + Duration::from_secs(age))
            .unwrap();
    }
    world.placed("a1", "current").await;
    assert!(!world.has("a1", "first"));
    for kept in ["second", "third", "current"] {
        assert!(world.has("a1", kept), "{kept}");
    }
    assert!(world.has("a2", "first"), "another agent's files");
}

#[tokio::test]
async fn the_sweep_removes_only_agents_that_are_finished() {
    let world = World::new("attach-sweep");
    world.mission("live", false).await;
    world.mission("archived", true).await;
    for (agent, mission) in [
        ("working", "live"),
        ("done", "archived"),
        ("asleep", "archived"),
        ("in-session", "archived"),
        ("in-turn", "archived"),
        ("has-mail", "archived"),
    ] {
        world.agent(agent, mission).await;
        world.placed(agent, "send-1").await;
    }
    world.placed("unknown", "send-1").await;
    for (agent, state) in [
        ("asleep", HandleState::Hibernated),
        ("in-session", HandleState::RecoveryHold),
    ] {
        let key = ts::key(agent, "claude", "acct");
        ts::seed(&world.daemon, ts::handle(&key, state)).await;
    }
    world.open_turn("in-turn", "send-1", 1).await;
    world
        .outbox("has-mail", "send-2", OUTBOX_KIND_SEND, "pending", 1)
        .await;
    let lane = world.state().join("agent-sockets/lane-1");
    std::fs::create_dir(&lane).unwrap();
    chmod(&lane, 0o700);

    sweep(&world.daemon).await;

    for kept in ["working", "in-session", "in-turn", "has-mail"] {
        assert!(world.has(kept, "send-1"), "{kept} was removed");
    }
    for gone in ["done", "asleep", "unknown"] {
        let folder = world.state().join("agent-sockets").join(gone);
        assert!(!folder.exists(), "{gone} was kept");
    }
    assert!(lane.exists(), "a lane is not an agent");
}
