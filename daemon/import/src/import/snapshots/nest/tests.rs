// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::PathBuf;

use akort_daemon_kernel::test_support::TempDir;
use serde_json::json;

use super::*;
use crate::error::Rejection;
use crate::import::snapshots::dir::{Dir, read_bounded_line};
use crate::import::snapshots::header::{HeadLine, HeadRecords};
use crate::import::snapshots::session::{RawTurns, SessionFile};
use crate::import::snapshots::{LoadedThreadTurns, SessionHeader};
use crate::import::t3::tests::logs::logged;
use crate::import::umcode::{LoadedTree, SYSTEM_ROLE, TreeOutline};

fn key(id: &str) -> NodeKey {
    NodeKey::new("", id)
}

fn node(id: &str, mtime_ns: i64, kind: NodeKind) -> SessionNode {
    SessionNode {
        key: key(id),
        rel_path: format!("{id}.jsonl"),
        mtime_ns,
        kind,
    }
}

fn root(id: &str, mtime_ns: i64) -> SessionNode {
    let thread = MigrationThread {
        source_path: format!("thread:{id}"),
        thread_id: id.to_owned(),
        title: "t".into(),
        project_key: None,
        workspace_root: None,
        provider: None,
        model: None,
        native_session_id: None,
        message_count: 1,
        created_at: None,
        updated_at: None,
        detail: "codex".into(),
        outline: TreeOutline::default(),
        folder: None,
    };
    let kind = NodeKind::Root {
        thread: Box::new(thread),
        ownership_unknown: false,
    };
    node(id, mtime_ns, kind)
}

fn child(id: &str, parent: Option<&str>) -> SessionNode {
    let head = ChildHead {
        identity: Identity {
            source_id: id.to_owned(),
            claim: parent.map(str::to_owned),
        },
        identity_bytes: 0,
        parent: parent.map(key),
        title: None,
        role_name: Some("worker".into()),
        provider: Some("codex".into()),
        model: None,
        native_session_id: Some(id.to_owned()),
        created_at: None,
    };
    node(id, 0, NodeKind::Child(Box::new(head)))
}

fn empty_plan() -> MigrationPlan {
    MigrationPlan {
        flavor: SourceKind::Codex,
        projects: Vec::new(),
        threads: Vec::new(),
        mcp_servers: Vec::new(),
        preferences: None,
        item_meta: BTreeMap::new(),
        markers: Vec::new(),
        folders: Vec::new(),
        owned_sessions: Vec::new(),
        managed_paths: Vec::new(),
    }
}

fn link(max_roots: usize, nodes: Vec<SessionNode>) -> (MigrationPlan, ChildMap, String) {
    let mut plan = empty_plan();
    let (map, log) = logged(|| {
        let mut nest = Nest::new(SourceKind::Codex, max_roots);
        for node in nodes {
            nest.add(node);
        }
        nest.finish(&mut plan)
    });
    (plan, map, log)
}

fn placed<'a>(map: &'a ChildMap, root: &str) -> Vec<(&'a str, AgentSlot, usize)> {
    let nested = &map.roots[&format!("thread:{root}")];
    let children = nested.children.iter();
    children
        .map(|child| {
            let id = child.head.identity.source_id.as_str();
            (id, child.parent, child.depth)
        })
        .collect()
}

#[test]
fn children_are_linked_three_levels_deep_in_any_file_order() {
    let nodes = vec![
        child("c", Some("b")),
        child("b", Some("a")),
        child("z", Some("r")),
        root("r", 1),
        child("a", Some("r")),
    ];
    let (plan, map, log) = link(5, nodes);
    let expected = [
        ("a", AgentSlot::Root, 1),
        ("z", AgentSlot::Root, 1),
        ("b", AgentSlot::Child(0), 2),
        ("c", AgentSlot::Child(2), 3),
    ];
    assert_eq!(placed(&map, "r"), expected);
    assert_eq!(plan.threads.len(), 1, "a child is never a thread");
    assert_eq!(plan.threads[0].outline.agents, Tally { found: 4, kept: 4 });
    assert_eq!(plan.threads[0].detail, "4 agents · codex");
    assert_eq!(log, "");
}

#[test]
fn cycles_and_missing_parents_are_counted_orphans() {
    let nodes = vec![
        root("r", 1),
        child("x", Some("y")),
        child("y", Some("x")),
        child("self", Some("self")),
        child("lost", Some("gone")),
        child("below-lost", Some("lost")),
        child("none", None),
    ];
    let (plan, map, log) = link(5, nodes);
    assert!(map.roots.is_empty());
    assert_eq!(plan.threads.len(), 1);
    assert!(plan.threads[0].outline.is_empty());
    let info = "reason=\"codex_subagent_orphan\" source=\"codex\" count=6";
    assert_eq!(log.matches(info).count(), 1, "{log}");
}

#[test]
fn one_file_per_identity_is_kept_and_its_parent_claim_is_used() {
    let copy = |path: &str, mtime_ns, parent| SessionNode {
        rel_path: path.to_owned(),
        mtime_ns,
        ..child("a", Some(parent))
    };
    let newest = copy("1.jsonl", 9, "s");
    let nodes = vec![
        root("r", 2),
        root("s", 1),
        newest,
        copy("2.jsonl", 8, "r"),
        copy("0.jsonl", 9, "r"),
    ];
    let (plan, map, log) = link(5, nodes);
    assert_eq!(placed(&map, "s"), [("a", AgentSlot::Root, 1)]);
    assert_eq!(map.roots["thread:s"].children[0].rel_path, "1.jsonl");
    assert!(plan.threads[0].outline.is_empty(), "nothing below r");
    for part in [
        "reason=\"codex_rollout_superseded\" source=\"codex\" count=2",
        "reason=\"session_parent_claims_differ\" source=\"codex\" count=2",
    ] {
        assert!(log.contains(part), "{log}");
    }
}

#[test]
fn the_root_cap_ignores_managed_sessions_and_never_makes_orphans() {
    let nodes = vec![
        node("m", 9, NodeKind::Managed),
        child("m1", Some("m")),
        child("m2", Some("m1")),
        root("new", 5),
        child("n1", Some("new")),
        root("old", 1),
        child("o1", Some("old")),
        child("o2", Some("o1")),
    ];
    let (plan, map, log) = link(1, nodes);
    assert_eq!(plan.threads.len(), 1);
    assert_eq!(plan.managed_paths, ["thread:m.jsonl"]);
    assert_eq!(placed(&map, "new"), [("n1", AgentSlot::Root, 1)]);
    for part in [
        "reason=\"umcode_managed_skipped\" source=\"codex\" count=3",
        "reason=\"session_over_limit\" source=\"codex\" count=1",
        "reason=\"subagent_parent_over_limit\" source=\"codex\" count=2",
    ] {
        assert!(log.contains(part), "{log}");
    }
    assert!(!log.contains("orphan"), "{log}");
    assert_eq!(plan.markers.len(), 1);
    assert_eq!(plan.markers[0].source_path, MANAGED_NOTICE);
    assert!(plan.markers[0].title.starts_with("3 sessions "));
}

#[test]
fn a_single_managed_file_leaves_neither_a_thread_nor_a_notice() {
    let mut plan = empty_plan();
    let mut nest = Nest::new(SourceKind::Codex, 1);
    nest.add(node("m", 1, NodeKind::Managed));
    assert!(nest.finish_file(&mut plan).roots.is_empty());
    assert!(plan.threads.is_empty() && plan.markers.is_empty());
}

#[test]
fn shares_stay_within_the_state_budget_and_match_the_outlines() {
    let mut nodes = Vec::new();
    for (at, size) in [300, 300, 300, 300, 10].into_iter().enumerate() {
        let id = format!("r{at}");
        nodes.push(root(&id, 10 - at as i64));
        nodes.extend((0..size).map(|n| child(&format!("{id}-{n:03}"), Some(&id))));
    }
    let (plan, map, log) = link(5, nodes);
    let kept: Vec<usize> = plan
        .threads
        .iter()
        .map(|thread| map.roots[&thread.source_path].children.len())
        .collect();
    assert_eq!(kept.iter().sum::<usize>(), MAX_STATE_ENTITIES);
    assert_eq!(kept[4], 10);
    assert!(kept.iter().all(|&kept| kept <= MAX_AGENTS), "{kept:?}");
    for (thread, kept) in plan.threads.iter().zip(kept) {
        assert_eq!(thread.outline.agents.kept as usize, kept);
    }
    let cut = "reason=\"subagents_over_limit\" source=\"codex\" found=1210 kept=800";
    assert!(log.contains(cut), "{log}");
}

#[test]
fn a_cut_keeps_every_parent_and_drops_what_is_too_deep() {
    let mut nodes = vec![root("wide", 2), root("deep", 1)];
    for n in 0..150 {
        let id = format!("a{n:03}");
        nodes.push(child(&format!("{id}-below"), Some(&id)));
        nodes.push(child(&id, Some("wide")));
    }
    for n in 0..MAX_DEPTH + 5 {
        let above = if n == 0 {
            "deep".to_owned()
        } else {
            format!("d{}", n - 1)
        };
        nodes.push(child(&format!("d{n}"), Some(&above)));
    }
    let (plan, map, _) = link(5, nodes);
    let wide = placed(&map, "wide");
    assert_eq!(wide.len(), MAX_AGENTS);
    for (at, (id, parent, _)) in wide.iter().enumerate() {
        if let AgentSlot::Child(above) = *parent {
            assert!(above < at);
            assert_eq!(*id, format!("{}-below", wide[above].0));
        }
    }
    let found = count(MAX_DEPTH + 5);
    let kept = count(MAX_DEPTH);
    assert_eq!(plan.threads[1].outline.agents, Tally { found, kept });
}

/// First line `{"id", "parent"}`, then one `{"text"}` per message.
struct Lines;

impl ChildFormat for Lines {
    fn recheck(&self, records: &mut HeadRecords<'_>, _: &Child) -> Recheck {
        let Some(HeadLine::Record { value, .. }) = records.read_next(false) else {
            return Recheck::Unread;
        };
        let Some(id) = value["id"].as_str() else {
            return Recheck::Other;
        };
        Recheck::Child(Identity {
            source_id: id.to_owned(),
            claim: value["parent"].as_str().map(str::to_owned),
        })
    }

    fn turns(
        &self,
        file: &SessionFile,
        tail_bytes: u64,
        max_turns: usize,
    ) -> Result<RawTurns, Rejection> {
        let (mut reader, cut) = file.tail(tail_bytes)?;
        let mut turns = RawTurns::new(max_turns);
        turns.cut = cut;
        let mut line = Vec::new();
        while read_bounded_line(&mut reader, &mut line, 1 << 20)
            .unwrap()
            .is_some()
        {
            let value: serde_json::Value = serde_json::from_slice(&line).unwrap();
            if let Some(text) = value["text"].as_str() {
                turns.push("assistant", text.to_owned(), None);
            }
        }
        Ok(turns)
    }
}

/// A root with the chain a, b, c below it, whose files hold two messages each.
struct Source {
    _dir: TempDir,
    root: PathBuf,
    map: ChildMap,
}

impl Source {
    fn new(label: &str) -> Self {
        let dir = TempDir::new(label);
        let root_path = fs::canonicalize(&dir.0).unwrap();
        let chain = [("a", "r"), ("b", "a"), ("c", "b")];
        let mut nodes = vec![root("r", 1)];
        nodes.extend(chain.map(|(id, parent)| child(id, Some(parent))));
        let (_, map, _) = link(5, nodes);
        let source = Self {
            _dir: dir,
            root: root_path,
            map,
        };
        for (id, parent) in chain {
            source.write(id, id, parent, &["one", "two"]);
        }
        source
    }

    fn write(&self, file: &str, id: &str, parent: &str, texts: &[&str]) {
        let mut lines = format!("{}\n", json!({"id": id, "parent": parent}));
        for text in texts {
            lines += &format!("{}\n", json!({"text": text}));
        }
        fs::write(self.root.join(format!("{file}.jsonl")), lines).unwrap();
    }

    fn load(&self) -> (LoadedThreadTurns, LoadedTree, String) {
        let session = SessionHeader {
            thread_id: "r".into(),
            folder: None,
        };
        let turns = LoadedThreadTurns {
            session: Some(session),
            ..LoadedThreadTurns::default()
        };
        let mut loaded = BTreeMap::from([("thread:r".to_owned(), turns)]);
        let dir = Dir::open(&self.root).unwrap();
        let ((), log) =
            logged(|| load_trees(SourceKind::Codex, &dir, &self.map, &Lines, &mut loaded));
        let mut turns = loaded.remove("thread:r").unwrap();
        let tree = *turns.tree.take().expect("a tree");
        assert!(tree.check().is_ok());
        (turns, tree, log)
    }
}

fn agents(tree: &LoadedTree) -> Vec<(&str, AgentSlot)> {
    let agents = tree.agents.iter();
    agents
        .map(|agent| (agent.source_id.as_str(), agent.parent))
        .collect()
}

#[test]
fn an_unchanged_source_loads_what_the_scan_counted() {
    let source = Source::new("nest-load");
    let (turns, tree, log) = source.load();
    let chain = [
        ("a", AgentSlot::Root),
        ("b", AgentSlot::Child(0)),
        ("c", AgentSlot::Child(1)),
    ];
    assert_eq!(agents(&tree), chain);
    assert_eq!(tree.outline.agents, Tally { found: 3, kept: 3 });
    assert!(turns.session.is_some());
    let last = &tree.agents[2];
    assert_eq!(
        (last.role_key, last.title.as_str()),
        ("implementer", "Subagent")
    );
    let texts: Vec<&str> = last.turns.iter().map(|turn| turn.text.as_str()).collect();
    let note = "Imported from Codex; not resumed. Status there: unknown. Role: worker. Depth: 3.";
    assert_eq!(texts, ["one", "two", note]);
    assert_eq!(last.turns[2].role, SYSTEM_ROLE);
    assert_eq!(log, "");
}

#[test]
fn the_children_of_a_missing_file_move_to_the_nearest_kept_ancestor() {
    let source = Source::new("nest-gone");
    fs::remove_file(source.root.join("b.jsonl")).unwrap();
    let (turns, tree, log) = source.load();
    let left = [("a", AgentSlot::Root), ("c", AgentSlot::Child(0))];
    assert_eq!(agents(&tree), left);
    assert_eq!(tree.outline.agents, Tally { found: 3, kept: 2 });
    assert!(turns.session.is_some(), "a missing child is no drift");
    let warning = "reason=\"subagent_file_missing\" source=\"codex\" count=1";
    assert!(log.contains(warning), "{log}");
}

#[test]
fn a_child_file_with_another_identity_makes_its_thread_drift() {
    for (id, parent) in [("other", "a"), ("b", "elsewhere")] {
        let source = Source::new("nest-changed");
        source.write("b", id, parent, &["foreign"]);
        let (turns, tree, log) = source.load();
        assert_eq!(turns.session, None, "the commit refuses it as drifted");
        assert_eq!(agents(&tree).len(), 2);
        let warning = "reason=\"subagent_file_changed\" source=\"codex\" count=1";
        assert!(log.contains(warning), "{log}");
    }
}

#[test]
fn a_file_that_grew_leaves_the_others_their_identity_reads() {
    let mut source = Source::new("nest-grown");
    let mut kept_back = 0;
    let nested = source.map.roots.get_mut("thread:r").unwrap();
    for child in &mut nested.children {
        let text = fs::read_to_string(source.root.join(&child.rel_path)).unwrap();
        let first = text.lines().next().unwrap().len() as u64 + 1;
        child.head.identity_bytes = first;
        kept_back += first;
    }
    source.write("a", "a", "r", &["more"; 2_000]);
    let session = LoadedThreadTurns::default();
    let mut loaded = BTreeMap::from([("thread:r".to_owned(), session)]);
    let dir = Dir::open(&source.root).unwrap();
    let kind = SourceKind::Codex;
    load::load_trees_within(kept_back, kind, &dir, &source.map, &Lines, &mut loaded);
    let tree = loaded["thread:r"].tree.as_deref().expect("a tree");
    let ids: Vec<&str> = agents(tree).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, ["a", "b", "c"]);
}

#[test]
fn a_child_keeps_its_newest_messages_within_its_share() {
    let source = Source::new("nest-share");
    let many: Vec<String> = (0..50).map(|n| format!("m{n}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    source.write("a", "a", "r", &many);
    let long = "word ".repeat(8 * 1024);
    source.write("b", "b", "a", &[long.as_str(); 10]);
    let (_, tree, log) = source.load();

    let few = &tree.agents[0].turns;
    assert_eq!(few.len(), 40 + 1, "the note is not counted");
    assert_eq!(few[0].text, "m10");
    assert!(few[40].text.ends_with("10 earlier messages not imported."));

    let big = &tree.agents[1].turns;
    let bytes: usize = big[..big.len() - 1].iter().map(|t| t.text.len()).sum();
    assert!(bytes <= 96 * 1024 && big.len() > 2, "{bytes}");
    let note = &big[big.len() - 1].text;
    assert!(note.contains("long texts shortened."), "{note}");
    assert!(log.contains("reason=\"subagent_turns_capped\""), "{log}");
}

#[test]
fn every_known_role_name_maps_to_a_working_role() {
    let role = load::agent_role;
    for (name, key) in [
        ("Explore", "researcher"),
        ("explorer", "researcher"),
        ("Plan", "speccer"),
        ("code-reviewer", "reviewer"),
        ("worker", "implementer"),
        ("tester", "tester"),
    ] {
        assert_eq!(role(name), Some(key), "{name}");
    }
    for name in ["general-purpose", "root", "coordinator", ""] {
        assert_eq!(role(name), None, "{name}");
    }
}
