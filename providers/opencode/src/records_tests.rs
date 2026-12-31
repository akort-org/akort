use std::time::SystemTime;

use super::*;
use akort_daemon_kernel::test_support::TempDir;

fn instance(state: &Path, name: &str, unbound: bool) -> PathBuf {
    let dir = state.join(name);
    create_private_dir(&dir).unwrap();
    let held = StoredBinding {
        resume_attempt_id: "r".into(),
        session_gen: 1,
        session_bind_token: "bind".into(),
        control_channel_uri: Some(format!("http://127.0.0.1:1#{name}")),
        unbound,
        external_session_id: None,
        effort: None,
    };
    for (file, bytes) in [
        (HOST_FILE, b"{}".to_vec()),
        (PASSWORD_FILE, b"pw".to_vec()),
        (SERVE_LOG_FILE, b"log".to_vec()),
        (BINDINGS_FILE, serde_json::to_vec(&[held]).unwrap()),
    ] {
        write_durably(&dir, file, &bytes).unwrap();
    }
    dir
}

#[test]
fn a_stopped_host_keeps_only_the_records_of_a_proven_unbind() {
    let state = TempDir::new("opencode-tombstone");
    let open = instance(&state.0, "open", false);
    assert!(cleanup_host_instance(&open, None, None, None).is_none());
    assert!(!open.exists(), "an open binding proves nothing");

    let ended = instance(&state.0, "ended", true);
    assert!(!is_tombstone(&ended));
    assert!(cleanup_host_instance(&ended, None, None, None).is_none());
    assert!(is_tombstone(&ended));
    assert!(ended.join(BINDINGS_FILE).exists() && ended.join(HOST_FILE).exists());
}

#[test]
fn only_old_tombstones_are_pruned() {
    let state = TempDir::new("opencode-prune");
    let old = SystemTime::now() - TOMBSTONE_AGE - Duration::from_secs(60);
    let age = |dir: &Path| {
        let file = std::fs::File::options()
            .write(true)
            .open(dir.join(BINDINGS_FILE));
        file.unwrap().set_modified(old).unwrap();
    };
    let [running, recent, gone] =
        ["running", "recent", "gone"].map(|name| instance(&state.0, name, true));
    for dir in [&recent, &gone] {
        cleanup_host_instance(dir, None, None, None);
    }
    age(&running);
    age(&gone);
    prune_tombstones(&state.0);
    assert!(running.exists(), "a host that may run keeps its records");
    assert!(recent.exists());
    assert!(!gone.exists());
}
