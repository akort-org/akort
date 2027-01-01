// SPDX-License-Identifier: AGPL-3.0-only
//! Claude Code folders written by hand, read through the scan and load that an import uses.

mod evidence;
mod removal;
mod sessions;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use akort_daemon_kernel::test_support::TempDir;
use serde_json::{Value, json};

use crate::error::Rejection;
use crate::import::snapshots::{LoadedThreadTurns, MigrationPlan, scan_and_load_snapshot};
use crate::import::source::SourceKind;
use crate::import::t3::tests::logs::logged;
use crate::import::umcode::{AgentSlot, LoadedTree};

const MANAGED: &str = "<t3_context version=\"1\">x</t3_context>\nDo it";
const AT: &str = "2026-05-01T10:00:00Z";

struct Source {
    state: TempDir,
    _dir: TempDir,
    root: PathBuf,
}

/// What one scan and the load of every thread it found gave.
struct Imported {
    plan: MigrationPlan,
    loaded: BTreeMap<String, LoadedThreadTurns>,
    log: String,
}

impl Source {
    fn new(label: &str) -> Self {
        let dir = TempDir::new(label);
        let root = fs::canonicalize(&dir.0).unwrap();
        Self {
            state: TempDir::new("claude-state"),
            _dir: dir,
            root,
        }
    }

    fn write(&self, rel_path: &str, records: &[Value]) {
        let lines: Vec<String> = records.iter().map(|record| format!("{record}\n")).collect();
        let path = self.root.join(rel_path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, lines.concat()).unwrap();
    }

    /// Sets the time a file was changed, in seconds after a fixed start.
    fn touch(&self, rel_path: &str, seconds: u64) {
        let file = fs::OpenOptions::new()
            .append(true)
            .open(self.root.join(rel_path))
            .unwrap();
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_750_000_000 + seconds);
        file.set_modified(at).unwrap();
    }

    fn read(&self, rel_path: &str, threads: &[String]) -> Result<Imported, Rejection> {
        let path = if rel_path.is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel_path)
        };
        let raw = path.to_str().unwrap();
        let (found, log) = logged(|| {
            scan_and_load_snapshot(SourceKind::ClaudeCode, raw, &self.state.0, threads, 500)
        });
        let (scan, loaded) = found?;
        Ok(Imported {
            plan: scan.migration.unwrap(),
            loaded,
            log,
        })
    }

    /// Scans the whole folder and loads the named sessions.
    fn load(&self, sessions: &[&str]) -> Imported {
        let threads: Vec<String> = sessions.iter().map(|s| format!("thread:{s}")).collect();
        self.read("", &threads).expect("a readable source")
    }
}

impl Imported {
    fn sessions(&self) -> Vec<&str> {
        let threads = self.plan.threads.iter();
        threads
            .map(|thread| thread.source_path.strip_prefix("thread:").unwrap())
            .collect()
    }

    fn titles(&self) -> Vec<&str> {
        let threads = self.plan.threads.iter();
        threads.map(|thread| thread.title.as_str()).collect()
    }

    fn tree(&self, session: &str) -> &LoadedTree {
        let turns = &self.loaded[&format!("thread:{session}")];
        turns.tree.as_deref().expect("a tree")
    }

    /// Every agent with the id of its parent, `None` for the session itself.
    fn parents(&self, session: &str) -> BTreeMap<&str, Option<&str>> {
        let agents = &self.tree(session).agents;
        let id = |at: usize| agents[at].source_id.as_str();
        let placed = agents.iter().map(|agent| {
            let parent = match agent.parent {
                AgentSlot::Root => None,
                AgentSlot::Child(at) => Some(id(at)),
            };
            (agent.source_id.as_str(), parent)
        });
        placed.collect()
    }

    fn counted(&self, reason: &str, count: usize) -> bool {
        let line = format!("reason=\"{reason}\" source=\"claude_code\" count={count}\n");
        self.log.matches(&line).count() == 1
    }

    fn reports(&self, reason: &str) -> bool {
        self.log.contains(&format!("reason=\"{reason}\""))
    }
}

fn message(session: &str, role: &str, content: Value) -> Value {
    json!({
        "type": role,
        "sessionId": session,
        "isSidechain": false,
        "cwd": "/synthetic/demo",
        "timestamp": AT,
        "message": {"role": role, "content": content},
    })
}

fn user(session: &str, text: &str) -> Value {
    message(session, "user", json!(text))
}

fn answer(session: &str) -> Value {
    message(
        session,
        "assistant",
        json!([{"type": "text", "text": "Done"}]),
    )
}

fn with(mut record: Value, field: &str, value: Value) -> Value {
    record[field] = value;
    record
}

/// The same record as an agent of the session writes it.
fn of_agent(agent: &str, record: Value) -> Value {
    with(
        with(record, "isSidechain", json!(true)),
        "agentId",
        json!(agent),
    )
}

fn tool_use(session: &str, id: &str, tool: &str) -> Value {
    let block = json!({"type": "tool_use", "id": id, "name": tool, "input": {}});
    message(session, "assistant", json!([block]))
}

fn tool_result(session: &str, id: &str, text: &str) -> Value {
    let content = json!([{"type": "text", "text": text}]);
    let block = json!({"type": "tool_result", "tool_use_id": id, "content": content});
    message(session, "user", json!([block]))
}

/// A session with a prompt, an answer and `more`.
fn session(id: &str, more: &[Value]) -> Vec<Value> {
    let mut records = vec![user(id, "Build it"), answer(id)];
    records.extend_from_slice(more);
    records
}

/// The file of an agent with a prompt that names it, an answer and `more`.
fn agent(session: &str, id: &str, more: &[Value]) -> Vec<Value> {
    let mut records = vec![user(session, &format!("Task of {id}")), answer(session)];
    records.extend_from_slice(more);
    let records = records.into_iter();
    records.map(|record| of_agent(id, record)).collect()
}

#[cfg(target_os = "linux")]
#[ignore = "reads live ~/.claude read-only; set AKORT_CLAUDE_TIMING"]
#[test]
fn real_claude_timing_probe() {
    use std::time::Instant;

    if std::env::var_os("AKORT_CLAUDE_TIMING").is_none() {
        return;
    }
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME set"));
    let root = fs::canonicalize(home.join(".claude")).expect("~/.claude");
    let state = TempDir::new("real-claude-timing");
    let mut files = 0;
    for folder in fs::read_dir(root.join("projects")).expect("projects") {
        let Ok(entries) = fs::read_dir(folder.expect("folder").path()) else {
            continue;
        };
        for path in entries.map(|entry| entry.expect("entry").path()) {
            if path.extension().is_some_and(|ext| ext == "jsonl") {
                let file = fs::File::open(&path).expect("open readonly");
                rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed).expect("fadvise");
                files += 1;
            }
        }
    }
    for label in ["cold", "warm"] {
        let started = Instant::now();
        let raw = root.to_str().expect("utf8 path");
        let (found, log) =
            logged(|| scan_and_load_snapshot(SourceKind::ClaudeCode, raw, &state.0, &[], 0));
        let ms = started.elapsed().as_millis();
        let threads = found.expect("scan").0.migration.expect("plan").threads;
        let paths: Vec<&str> = threads.iter().map(|t| t.source_path.as_str()).collect();
        let digest = paths.join("\n");
        println!(
            "[timing] {label} ms={ms} files={files} threads={}\n{log}",
            paths.len()
        );
        if let Some(out) = std::env::var_os("AKORT_CLAUDE_TIMING_OUT") {
            fs::write(out, digest).expect("write");
        }
    }
}
