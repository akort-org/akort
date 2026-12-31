// SPDX-License-Identifier: AGPL-3.0-only
//! How rollouts are classified, nested, titled and loaded.

mod removal;

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use akort_daemon_kernel::test_support::TempDir;
use serde_json::json;

use super::*;
use crate::import::snapshots::{MigrationThread, scan_and_load_snapshot};
use crate::import::t3::tests::logs::logged;
use crate::import::umcode::{AgentSlot, LoadedAgent, SYSTEM_ROLE, Tally};

const MANAGED: &str = "<t3_context version=\"1\">x</t3_context>\nDo it";
const AT: &str = "2026-05-01T10:00:00Z";

fn meta(id: &str, source: Value) -> Value {
    json!({"type": "session_meta", "timestamp": AT, "payload": {"id": id, "source": source}})
}

fn message(role: &str, text: &str) -> Value {
    let content = json!([{"type": "input_text", "text": text}]);
    let payload = json!({"type": "message", "role": role, "content": content});
    json!({"type": "response_item", "timestamp": AT, "payload": payload})
}

fn event(kind: &str, text: &str) -> Value {
    json!({"type": "event_msg", "timestamp": AT, "payload": {"type": kind, "message": text}})
}

/// The source of a subagent of `parent`, in the current spelling.
fn spawned(parent: &str) -> Value {
    json!({"subagent": {"thread_spawn": {"parent_thread_id": parent, "depth": 1}}})
}

fn lines(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

/// One rollout with a prompt and its answer.
fn rollout(id: &str, source: Value, prompt: &str) -> String {
    lines(&[
        meta(id, source),
        message("user", prompt),
        message("assistant", "Done"),
    ])
}

/// A made-up Codex home.
struct Home {
    state: TempDir,
    _dir: TempDir,
    root: PathBuf,
}

/// What a scan and a load of every listed thread gave.
struct Loaded {
    plan: MigrationPlan,
    turns: BTreeMap<String, LoadedThreadTurns>,
    log: String,
}

impl Home {
    fn new(label: &str) -> Self {
        let dir = TempDir::new(label);
        let root = fs::canonicalize(&dir.0).unwrap();
        fs::create_dir_all(root.join("sessions/2026")).unwrap();
        Self {
            state: TempDir::new(&format!("{label}-state")),
            _dir: dir,
            root,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(format!("sessions/2026/{name}.jsonl"))
    }

    /// `age` is the change time, in seconds after a fixed one.
    fn write(&self, name: &str, age: u64, content: &str) {
        let path = self.path(name);
        fs::write(&path, content).unwrap();
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + age);
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(at).unwrap();
    }

    fn index(&self, names: &[(&str, &str)]) {
        let entries = names.iter();
        let entries: Vec<Value> = entries
            .map(|(id, name)| json!({"id": id, "thread_name": name}))
            .collect();
        fs::write(self.root.join(SESSION_INDEX), lines(&entries)).unwrap();
    }

    fn load(&self) -> Loaded {
        let read = |paths: &[String]| {
            let raw = self.root.to_str().unwrap();
            scan_and_load_snapshot(SourceKind::Codex, raw, &self.state.0, paths, 50).unwrap()
        };
        let listed = read(&[]).0.migration.unwrap().threads;
        let paths: Vec<String> = listed.into_iter().map(|t| t.source_path).collect();
        let ((scan, turns), log) = logged(|| read(&paths));
        Loaded {
            plan: scan.migration.unwrap(),
            turns,
            log,
        }
    }
}

impl Loaded {
    fn thread(&self, id: &str) -> &MigrationThread {
        let mut threads = self.plan.threads.iter();
        threads.find(|thread| thread.thread_id == id).expect(id)
    }

    fn ids(&self) -> Vec<&str> {
        let threads = self.plan.threads.iter();
        let mut ids: Vec<&str> = threads.map(|thread| thread.thread_id.as_str()).collect();
        ids.sort_unstable();
        ids
    }

    fn agents(&self, root: &str) -> &[LoadedAgent] {
        let turns = &self.turns[&self.thread(root).source_path];
        assert!(turns.session.is_some(), "{root} drifted");
        match &turns.tree {
            Some(tree) => &tree.agents,
            None => &[],
        }
    }

    fn places(&self, root: &str) -> Vec<(&str, AgentSlot)> {
        let agents = self.agents(root).iter();
        agents
            .map(|agent| (agent.source_id.as_str(), agent.parent))
            .collect()
    }

    fn assert_logged(&self, reason: &str, count: usize) {
        let with_source = format!("reason=\"{reason}\" source=\"codex\" count={count}\n");
        let without = format!("reason=\"{reason}\" count={count}\n");
        let found = self.log.matches(&with_source).count() + self.log.matches(&without).count();
        assert_eq!(found, 1, "{reason} {count}: {}", self.log);
    }
}

/// The root `r` with the chain `a`, `b`, `c` below it, each in another accepted form.
fn write_chain(home: &Home) {
    home.index(&[("a", "Map the parser")]);
    home.write("r", 1, &rollout("r", json!("cli"), "Fix the build"));
    let spawn = json!({
        "parent_thread_id": "r", "depth": 1, "agent_nickname": "Kepler", "agent_role": "worker"
    });
    let source = json!({"subagent": {"thread_spawn": spawn}});
    home.write("a", 2, &rollout("a", source, "not the title"));
    let spawn = json!({
        "parent_thread_id": "a", "depth": 9, "agent_nickname": "Euler", "agent_role": null
    });
    let source = json!({"subAgent": {"thread_spawn": spawn}});
    home.write("b", 3, &rollout("b", source, "Read the lexer"));
    let mut own = meta("c", json!({"subagent": "review"}));
    own["payload"]["parent_thread_id"] = json!("b");
    let records = [own, message("user", "Check it"), message("assistant", "Ok")];
    home.write("c", 4, &lines(&records));
}

#[test]
fn subagents_nest_three_levels_deep_in_both_spellings() {
    let home = Home::new("codex-chain");
    write_chain(&home);
    let loaded = home.load();
    assert_eq!(loaded.ids(), ["r"], "a subagent is never a thread");
    let root = loaded.thread("r");
    assert_eq!(root.title, "Fix the build");
    assert_eq!(root.outline.agents, Tally { found: 3, kept: 3 });
    assert_eq!(root.detail, "3 agents · codex");
    let chain = [
        ("a", AgentSlot::Root),
        ("b", AgentSlot::Child(0)),
        ("c", AgentSlot::Child(1)),
    ];
    assert_eq!(loaded.places("r"), chain);
    let agents = loaded.agents("r").iter();
    let said: Vec<_> = agents
        .map(|agent| {
            let native = agent.native_session_id.as_deref();
            (agent.title.as_str(), agent.role_key, native)
        })
        .collect();
    let expected = [
        ("Kepler: Map the parser", "implementer", Some("a")),
        ("Euler: Read the lexer", "researcher", Some("b")),
        ("Check it", "researcher", Some("c")),
    ];
    assert_eq!(said, expected);
    let turns = &loaded.agents("r")[0].turns;
    let texts: Vec<&str> = turns.iter().map(|turn| turn.text.as_str()).collect();
    let note = "Imported from Codex; not resumed. Status there: unknown. Role: worker. Depth: 1.";
    assert_eq!(texts, ["not the title", "Done", note]);
    assert_eq!(turns[2].role, SYSTEM_ROLE);
}

#[test]
fn subagents_without_a_known_parent_are_counted_and_never_threads() {
    let home = Home::new("codex-orphans");
    for (at, source) in [json!("vscode"), Value::Null].into_iter().enumerate() {
        let id = format!("root-{at}");
        home.write(&id, 1, &rollout(&id, source, "Hello"));
    }
    for (id, source) in [
        ("review", json!({"subagent": "review"})),
        ("compact", json!({"subAgent": "compact"})),
        ("other", json!({"subagent": {"other": "guardian"}})),
        ("lost", spawned("gone")),
        ("below-lost", spawned("lost")),
        ("x", spawned("y")),
        ("y", spawned("x")),
    ] {
        home.write(id, 2, &rollout(id, source, "Hello"));
    }
    let loaded = home.load();
    assert_eq!(loaded.ids(), ["root-0", "root-1"]);
    assert!(loaded.turns.values().all(|turns| turns.tree.is_none()));
    loaded.assert_logged("codex_subagent_orphan", 7);
}

#[test]
fn only_the_first_metadata_describes_a_file() {
    let home = Home::new("codex-replay");
    let parent = rollout("r", json!("cli"), "Fix the build");
    home.write("r", 1, &parent);
    let own = lines(&[meta("fork", spawned("r"))]);
    let after = lines(&[message("user", "Now the tests"), message("assistant", "Ok")]);
    home.write("fork", 2, &(own + &parent + &after));
    // Each would be a newer copy of `r` if the metadata after the first record counted.
    let cut = "{\"type\":\"session_meta\",\"payload\":{\"id\":\n".to_owned();
    home.write("cut", 3, &(cut + &parent));
    let mut long = meta("long", spawned("r"));
    long["payload"]["base_instructions"] = json!("x".repeat(MAX_JSONL_LINE_BYTES));
    home.write("long", 4, &(lines(&[long]) + &parent));
    let nameless = json!({"type": "session_meta", "payload": {"source": "cli"}});
    home.write(
        "nameless",
        5,
        &(lines(std::slice::from_ref(&nameless)) + &parent),
    );
    // The replay begins after the start of the file that is always read.
    let settled = [
        nameless,
        message("user", "Hello"),
        message("assistant", &"x".repeat(100 * 1024)),
    ];
    home.write("late", 6, &(lines(&settled) + &parent));

    let loaded = home.load();
    assert_eq!(loaded.ids(), ["r"]);
    assert!(loaded.thread("r").source_path.ends_with("/r.jsonl"));
    assert_eq!(loaded.places("r"), [("fork", AgentSlot::Root)]);
    loaded.assert_logged("session_unread", 4);
    assert!(!loaded.log.contains("superseded"), "{}", loaded.log);
}

#[test]
fn one_rollout_of_a_rewound_thread_is_kept_with_its_children() {
    let home = Home::new("codex-rewound");
    home.write("r", 1, &rollout("r", json!("cli"), "Fix the build"));
    home.write("mid", 2, &rollout("mid", spawned("r"), "Before"));
    home.write("mid_2", 3, &rollout("mid", spawned("r"), "After"));
    home.write("low", 4, &rollout("low", spawned("mid"), "Deeper"));
    let loaded = home.load();
    let places = [("mid", AgentSlot::Root), ("low", AgentSlot::Child(0))];
    assert_eq!(loaded.places("r"), places);
    assert_eq!(loaded.agents("r")[0].turns[0].text, "After");
    loaded.assert_logged("codex_rollout_superseded", 1);
}

#[test]
fn managed_sessions_are_left_out_with_everything_below_them() {
    let home = Home::new("codex-managed");
    let prose = "Explain what <t3_context version=\"1\"> does";
    home.write("real", 1, &rollout("real", json!("cli"), prose));
    for at in 0..200 {
        let id = format!("m{at:03}");
        home.write(&id, 10 + at, &rollout(&id, json!("exec"), MANAGED));
    }
    home.write("below", 300, &rollout("below", spawned("m000"), "Hi"));
    home.write("deep", 301, &rollout("deep", spawned("below"), "Hi"));
    let records = [
        meta("developer", json!("exec")),
        message("developer", MANAGED),
        message("user", "Do it"),
    ];
    home.write("developer", 302, &lines(&records));
    let mut long = meta("long", json!("exec"));
    long["payload"]["base_instructions"] = json!("x".repeat(100 * 1024));
    home.write("long", 303, &lines(&[long, message("user", MANAGED)]));

    let loaded = home.load();
    assert_eq!(loaded.ids(), ["real"]);
    assert_eq!(loaded.thread("real").title, prose);
    loaded.assert_logged("umcode_managed_skipped", 204);
    assert!(!loaded.log.contains("orphan"), "{}", loaded.log);
    let markers = &loaded.plan.markers;
    assert_eq!(markers.len(), 1);
    assert!(markers[0].title.starts_with("204 sessions "));
}

#[test]
fn a_managed_block_after_the_first_answer_decides_nothing() {
    let home = Home::new("codex-later");
    let start = rollout("r", json!("cli"), "Hello");
    home.write("r", 1, &(start + &lines(&[message("user", MANAGED)])));
    assert_eq!(home.load().ids(), ["r"]);
}

#[test]
fn titles_are_clean_and_no_message_counts_twice() {
    const NOISE: &str = "<system-reminder>be brief</system-reminder>";
    let home = Home::new("codex-titles");
    let named = format!("{NOISE}Refactor parser");
    home.index(&[("noise", NOISE), ("named", named.as_str())]);
    let records = [
        meta("noise", json!("cli")),
        message("developer", "Be careful"),
        message("user", "<environment_context>x</environment_context>"),
        message("user", "Fix the build"),
        event("user_message", "Fix the build"),
        event("agent_message", "Done"),
        message("assistant", "Done"),
    ];
    home.write("noise", 1, &lines(&records));
    home.write("named", 2, &rollout("named", json!("cli"), "not the title"));
    home.write("rollout-x", 3, &rollout("untitled", json!("cli"), NOISE));

    let mut nicknamed = spawned("named");
    nicknamed["subagent"]["thread_spawn"]["agent_nickname"] = json!(format!("{NOISE}Kepler"));
    home.write("k", 4, &rollout("k", nicknamed, NOISE));
    home.write("n", 5, &rollout("n", spawned("named"), NOISE));

    let loaded = home.load();
    let titles = ["noise", "named", "untitled"].map(|id| loaded.thread(id).title.as_str());
    assert_eq!(titles, ["Fix the build", "Refactor parser", "rollout-x"]);
    assert_eq!(loaded.thread("noise").message_count, 3);
    let agents = loaded.agents("named").iter();
    let titles: Vec<&str> = agents.map(|agent| agent.title.as_str()).collect();
    assert_eq!(titles, ["Kepler", "Subagent"]);
}

#[test]
fn old_compressed_and_continued_rollouts_are_imported_or_counted() {
    let home = Home::new("codex-old");
    let old = json!({"type": "message", "role": "user", "content": "Old one"});
    home.write("old", 1, &lines(&[old]));
    let mut continued = meta("continued", json!("cli"));
    continued["payload"]["history_base"] = json!({"rollout": "elsewhere"});
    let records = [continued, message("user", "Go on")];
    home.write("continued", 2, &lines(&records));
    home.write("empty", 3, &lines(&[meta("empty", json!("cli"))]));
    fs::write(home.root.join("sessions/2026/z.jsonl.zst"), "zstd").unwrap();

    let loaded = home.load();
    assert_eq!(loaded.ids(), ["continued", "old"]);
    let old = loaded.thread("old");
    assert_eq!(
        (old.title.as_str(), &old.native_session_id),
        ("Old one", &None)
    );
    let turns = &loaded.turns[&loaded.thread("continued").source_path].turns;
    assert_eq!(turns.len(), 1);
    loaded.assert_logged("codex_rollout_compressed", 1);
    loaded.assert_logged("codex_history_base_ignored", 1);
    loaded.assert_logged("codex_rollout_empty", 1);
}

#[test]
fn a_chosen_file_must_be_a_session_of_its_own() {
    let home = Home::new("codex-single");
    home.write("r", 1, &rollout("r", json!("cli"), "Hello"));
    home.write("a", 2, &rollout("a", spawned("r"), "Hello"));
    home.write("m", 3, &rollout("m", json!("exec"), MANAGED));
    home.write("p", 4, &named_parent("p", "r"));
    for (name, is_accepted) in [("r", true), ("a", false), ("m", false), ("p", false)] {
        let path = home.path(name);
        let raw = path.to_str().unwrap();
        let read = scan_and_load_snapshot(SourceKind::Codex, raw, &home.state.0, &[], 0);
        assert_eq!(read.is_ok(), is_accepted, "{name}");
    }
}

#[test]
fn a_subagent_file_may_grow_but_not_change_its_parent_before_the_load() {
    let home = Home::new("codex-recheck");
    home.write("r", 1, &rollout("r", json!("cli"), "Hello"));
    let before = rollout("a", spawned("r"), "One");
    home.write("a", 2, &before);
    let mut budget = 100;
    let scan = scan(&home.root, true, &mut budget).unwrap();
    let paths = [scan.plan.threads[0].source_path.clone()];
    for (now, agents, is_same) in [
        (before + &lines(&[message("user", "Two")]), 1, true),
        (rollout("a", spawned("elsewhere"), "One"), 0, false),
        (rollout("a", json!("cli"), "One"), 0, false),
        ("not json\n".to_owned(), 0, true),
    ] {
        home.write("a", 3, &now);
        let loaded = load_threads_turns(&home.root, true, &paths, &scan.children, 50).unwrap();
        let turns = &loaded[&paths[0]];
        let tree = turns.tree.as_deref().expect("a tree");
        assert_eq!(tree.agents.len(), agents, "{now}");
        assert_eq!(turns.session.is_some(), is_same, "{now}");
    }
}

/// A rollout that names its parent beside its source, without a subagent marker.
fn named_parent(id: &str, parent: &str) -> String {
    let mut own = meta(id, json!("cli"));
    own["payload"]["parent_thread_id"] = json!(parent);
    lines(&[own, message("user", "Help"), message("assistant", "Done")])
}

#[test]
fn a_parent_named_beside_the_source_makes_a_subagent() {
    let home = Home::new("codex-named-parent");
    home.write("r", 1, &rollout("r", json!("cli"), "Hello"));
    home.write("p", 2, &named_parent("p", "r"));
    let loaded = home.load();
    assert_eq!(loaded.ids(), ["r"]);
    assert_eq!(loaded.places("r"), [("p", AgentSlot::Root)]);
}

#[test]
fn metadata_without_an_id_is_a_session_only_when_it_is_no_subagent() {
    let home = Home::new("codex-no-id");
    let bare = json!({"type": "session_meta", "payload": {"status": "completed"}});
    home.write("bare", 1, &lines(&[bare, message("user", "Hello")]));
    let mut child = meta("x", spawned("r"));
    child["payload"].as_object_mut().unwrap().remove("id");
    home.write("child", 2, &lines(&[child, message("user", "Help")]));
    for (name, payload) in [
        ("null", json!(null)),
        ("text", json!("x")),
        ("list", json!([])),
    ] {
        let broken = json!({"type": "session_meta", "payload": payload});
        home.write(name, 3, &lines(&[broken, message("user", "Hello")]));
    }
    let missing = json!({"type": "session_meta"});
    home.write("missing", 3, &lines(&[missing, message("user", "Hello")]));
    let loaded = home.load();
    assert_eq!(loaded.ids(), ["bare"]);
    loaded.assert_logged("session_unread", 5);
}

#[test]
fn a_long_metadata_record_is_loaded_however_many_agents_are_selected() {
    let home = Home::new("codex-long-meta");
    for root in 0..4 {
        let id = format!("r{root}");
        home.write(&id, 1, &rollout(&id, json!("cli"), "Hello"));
        for at in 0..200 {
            let child = format!("{id}-a{at}");
            let mut own = meta(&child, spawned(&id));
            if root == 0 && at == 0 {
                own["payload"]["base_instructions"] = json!("x".repeat(400 * 1024));
            }
            home.write(&child, 2, &lines(&[own, message("user", "Help")]));
        }
    }
    let loaded = home.load();
    for root in 0..4 {
        assert_eq!(loaded.agents(&format!("r{root}")).len(), 200, "r{root}");
    }
}

#[test]
fn originator_and_umcode_folders_mark_roots_managed_while_children_follow_parent() {
    let home = Home::new("codex-originator-folder");
    let with_meta = |id: &str, source: Value, key: &str, val: &str| {
        let mut rec = meta(id, source);
        rec["payload"][key] = json!(val);
        lines(&[rec, message("user", "Hello"), message("assistant", "Done")])
    };

    home.write(
        "orig_exact",
        1,
        &with_meta("orig_exact", json!("cli"), "originator", "T3 Code"),
    );
    home.write(
        "orig_child",
        2,
        &rollout("orig_child", spawned("orig_exact"), "Sub"),
    );
    home.write(
        "orig_case",
        3,
        &with_meta("orig_case", json!("cli"), "originator", "t3 code"),
    );
    home.write(
        "orig_other",
        4,
        &with_meta("orig_other", json!("cli"), "originator", "T3 Code CLI"),
    );

    home.write(
        "wt_root",
        5,
        &with_meta(
            "wt_root",
            json!("cli"),
            "cwd",
            "/synthetic/.t3/worktrees/p/w",
        ),
    );
    home.write(
        "wt_child",
        6,
        &with_meta(
            "wt_child",
            spawned("wt_root"),
            "cwd",
            "/synthetic/.t3/worktrees/p/w",
        ),
    );
    home.write(
        "sc_root",
        7,
        &with_meta(
            "sc_root",
            json!("cli"),
            "cwd",
            "C:\\u\\.t3\\scratch\\2026-12-28-plain",
        ),
    );

    home.write(
        "bare_wt",
        8,
        &with_meta("bare_wt", json!("cli"), "cwd", "/synthetic/.t3/worktrees"),
    );
    home.write(
        "bare_sc",
        9,
        &with_meta("bare_sc", json!("cli"), "cwd", "/synthetic/.t3/scratch/"),
    );

    home.write(
        "real",
        10,
        &with_meta("real", json!("cli"), "cwd", "/synthetic/demo"),
    );
    home.write(
        "real_child",
        11,
        &with_meta(
            "real_child",
            spawned("real"),
            "cwd",
            "/synthetic/.t3/worktrees/p/w",
        ),
    );

    let loaded = home.load();
    assert_eq!(loaded.ids(), ["bare_sc", "bare_wt", "orig_other", "real"]);
    assert_eq!(loaded.places("real"), [("real_child", AgentSlot::Root)]);
    loaded.assert_logged("umcode_managed_skipped", 6);
    assert!(!loaded.log.contains("orphan"), "{}", loaded.log);
}

#[test]
fn developer_and_user_messages_reach_opening_instructions() {
    let home = Home::new("codex-opening-instructions");
    let weak = "<runtime_info>plain</runtime_info>";
    home.write(
        "dev_managed",
        1,
        &lines(&[
            meta("dev_managed", json!("cli")),
            message("developer", MANAGED),
            message("user", "Do it"),
        ]),
    );
    home.write(
        "user_managed",
        2,
        &lines(&[
            meta("user_managed", json!("cli")),
            message("developer", "Be careful"),
            message("user", MANAGED),
        ]),
    );
    home.write(
        "dev_weak",
        3,
        &lines(&[
            meta("dev_weak", json!("cli")),
            message("developer", weak),
            message("user", "Do it"),
        ]),
    );
    home.write(
        "user_weak",
        4,
        &lines(&[
            meta("user_weak", json!("cli")),
            message("user", &format!("{weak} Hi")),
        ]),
    );

    let loaded = home.load();
    assert_eq!(loaded.ids(), ["dev_weak", "user_weak"]);
    loaded.assert_logged("umcode_managed_skipped", 2);
    loaded.assert_logged("umcode_ownership_unknown", 2);
}

#[test]
fn explicit_native_children_follow_parent_even_with_originator_or_envelope() {
    let home = Home::new("codex-child-precedence");
    home.write("real", 1, &rollout("real", json!("cli"), "Real root"));

    let mut child_orig = meta("child_orig", spawned("real"));
    child_orig["payload"]["originator"] = json!("T3 Code");
    home.write(
        "child_orig",
        2,
        &lines(&[
            child_orig,
            message("user", "Child with originator"),
            message("assistant", "Done"),
        ]),
    );

    home.write(
        "child_env",
        3,
        &rollout("child_env", spawned("real"), MANAGED),
    );

    let mut managed = meta("managed", json!("cli"));
    managed["payload"]["originator"] = json!("T3 Code");
    home.write(
        "managed",
        4,
        &lines(&[
            managed,
            message("user", "Managed root"),
            message("assistant", "Done"),
        ]),
    );
    let mut managed_child = meta("managed_child", spawned("managed"));
    managed_child["payload"]["originator"] = json!("T3 Code");
    home.write(
        "managed_child",
        5,
        &lines(&[
            managed_child,
            message("user", "Managed child"),
            message("assistant", "Done"),
        ]),
    );

    let loaded = home.load();
    assert_eq!(loaded.ids(), ["real"]);
    let mut places = loaded.places("real");
    places.sort_unstable_by_key(|(id, _)| *id);
    assert_eq!(
        places,
        [
            ("child_env", AgentSlot::Root),
            ("child_orig", AgentSlot::Root),
        ]
    );
    loaded.assert_logged("umcode_managed_skipped", 2);
    assert!(!loaded.log.contains("orphan"), "{}", loaded.log);
}
