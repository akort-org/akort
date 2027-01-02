//! When the boot probe may create state, and which memory groups an operator stop ends.

use std::collections::BTreeSet;
use std::io;
use std::sync::Mutex;

use akort_daemon_containment::resources::Support;
use akort_daemon_containment::resources::probe::Tools;
use akort_daemon_containment::resources::slices::{Names, SliceFs, SliceUsage};

use super::super::resources::{ScopesAtStop, probe};
use super::*;

/// Scopes that exist, and one that no kill removes.
#[derive(Default)]
struct Folders {
    running: Mutex<BTreeSet<String>>,
    stuck: Option<String>,
    killed: Mutex<Vec<String>>,
}

impl SliceFs for Folders {
    fn read(&self, _slice: &str) -> io::Result<Option<SliceUsage>> {
        Ok(None)
    }

    fn set(&self, _slice: &str, _max: Option<u64>, _high: Option<u64>) -> io::Result<()> {
        Err(io::Error::other("a stop changes no limit"))
    }

    fn populated(&self, _slice: &str) -> io::Result<bool> {
        Ok(false)
    }

    fn scopes_with_prefix(&self, prefix: &str) -> io::Result<Vec<PathBuf>> {
        let running = self.running.lock().unwrap();
        let ours = running.iter().filter(|unit| unit.starts_with(prefix));
        Ok(ours
            .map(|unit| PathBuf::from("/groups").join(unit))
            .collect())
    }

    fn end_scope(&self, unit: &str, _limit: Duration) -> io::Result<bool> {
        self.killed.lock().unwrap().push(unit.to_owned());
        if self.stuck.as_deref() == Some(unit) {
            return Ok(false);
        }
        self.running.lock().unwrap().remove(unit);
        Ok(true)
    }
}

fn names() -> Names {
    Names::new(std::path::Path::new("/test/stop"))
}

fn scope() -> String {
    names().session("agent", uuid::Uuid::now_v7())
}

fn over(folders: &Arc<Folders>) -> Arc<Resources> {
    let tool = |name: &str| PathBuf::from("/bin").join(name);
    Resources::with(Ok(Support {
        tools: Arc::new(Tools {
            systemd_run: tool("systemd-run"),
            systemctl: tool("systemctl"),
            sh: tool("sh"),
            sed: tool("sed"),
            grep: tool("grep"),
            mkdir: tool("mkdir"),
            cat: tool("cat"),
            sleep: tool("sleep"),
            runtime_dir: PathBuf::from("/run"),
        }),
        names: names(),
        slices: folders.clone(),
        pool_bytes: 16 << 30,
    }))
}

#[tokio::test]
async fn a_stop_ends_what_the_shims_left_and_nothing_of_a_successor() {
    let (stuck, left) = (scope(), scope());
    let folders = Arc::new(Folders {
        running: Mutex::new(BTreeSet::from([stuck.clone(), left.clone()])),
        stuck: Some(stuck.clone()),
        ..Folders::default()
    });
    let noted = ScopesAtStop::note(&over(&folders)).await;
    let successor = scope();
    folders.running.lock().unwrap().insert(successor.clone());
    noted.end_after(Duration::ZERO).await;
    let killed: BTreeSet<String> = folders.killed.lock().unwrap().iter().cloned().collect();
    assert_eq!(killed, BTreeSet::from([stuck.clone(), left]));
    let running = folders.running.lock().unwrap().clone();
    assert_eq!(running, BTreeSet::from([stuck, successor]));
}

#[tokio::test]
async fn scopes_that_end_with_their_shims_are_not_killed() {
    let unit = scope();
    let folders = Arc::new(Folders {
        running: Mutex::new(BTreeSet::from([unit])),
        ..Folders::default()
    });
    let noted = ScopesAtStop::note(&over(&folders)).await;
    let emptied = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        folders.running.lock().unwrap().clear();
    };
    let ended = async { tokio::join!(noted.end_after(Duration::from_secs(20)), emptied) };
    tokio::time::timeout(Duration::from_secs(10), ended)
        .await
        .expect("an empty list ends the wait");
    assert!(folders.killed.lock().unwrap().is_empty());
}

#[test]
fn the_probe_creates_no_state_for_a_start_that_is_refused_or_needs_none() {
    let cases: [(&[&str], bool); 2] = [
        (&["--listen", "0.0.0.0:0"], !cfg!(target_os = "linux")),
        (&["--cgroup-delegated", CGROUP_DIR], true),
    ];
    for (extra, passes) in cases {
        let dir = temp_state_dir("probe");
        let state_dir = dir.to_string_lossy().into_owned();
        let mut raw = vec!["--state-dir", state_dir.as_str()];
        raw.extend(extra);
        let parsed = parse(args(&raw), no_env).expect("parse");
        let probed = probe(&parsed);
        assert_eq!(probed.is_ok(), passes, "{extra:?}");
        if let Ok(resources) = probed {
            assert!(resources.capability().is_err(), "{extra:?}");
        }
        assert!(!dir.exists(), "{extra:?} created the state folder");
    }
}

/// The names of the memory groups come from the real path, which a first start does not have yet.
#[cfg(target_os = "linux")]
#[test]
fn a_first_start_has_a_state_folder_before_the_probe() {
    let dir = temp_state_dir("first");
    let state_dir = dir.to_string_lossy().into_owned();
    let parsed = parse(args(&["--state-dir", &state_dir]), no_env).expect("parse");
    let resources = probe(&parsed).expect("a usable state folder");
    assert!(dir.is_dir());
    if let Err(unavailable) = resources.capability() {
        assert_ne!(unavailable.step, "state_dir", "{unavailable}");
        // Only these steps come after the look at the folder; any other failure says nothing about it.
        if !["limits", "scope", "job_group", "cleanup"].contains(&unavailable.step) {
            akort_daemon_kernel::test_support::without_rig(unavailable);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
