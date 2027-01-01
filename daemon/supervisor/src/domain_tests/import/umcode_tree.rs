//! An Umcode mission with its agent tree, from preview to commit, and what a second import makes of it.

mod after;

use std::collections::BTreeSet;

use akort_proto::v1::{self, AgentState, DuplicatePolicy, ImportItemDisposition};

use super::umcode_source::Source;
use super::umcode_support::{Imported, Rig, item};

const ROOT_DETAIL: &str =
    "2 messages · 4 agents · plan 4 nodes · 2 todos · 2 PRs · 1 side chat not imported · claude";
const FORK_DETAIL: &str = "2 messages · 1 agent · claude";

fn disposition(items: &[v1::ImportItem], thread: &str) -> ImportItemDisposition {
    item(items, thread).disposition()
}

fn missions(rig: &Rig) -> BTreeSet<String> {
    let other = &rig.other.mission;
    rig.daemon.read(|s| {
        let ids = s.rows::<v1::Mission>().keys();
        ids.filter(|id| *id != other).cloned().collect()
    })
}

/// Agents without the root, plan nodes without PR lanes and the findings node, findings, todos and PRs of `mission`.
fn written(rig: &Rig, mission: &str) -> [usize; 5] {
    rig.daemon.read(|s| {
        let agents = &s.internal.agents;
        let nodes = &s.internal.nodes;
        let ours = |id: &String| agents.get(id).is_some_and(|m| m.mission_id == mission);
        let lane = |id: &String| nodes.get(id).is_some_and(|m| m.mission_id == mission);
        let prs = s.rows::<v1::PullRequest>().values();
        let prs = prs.filter(|pr| lane(&pr.lane_id)).count();
        let extra = |node: &&v1::PlanNode| {
            node.title().starts_with('#') || node.title() == "Plan-wide findings"
        };
        let plan = s.rows::<v1::PlanNode>().values();
        let findings = s.rows::<v1::Finding>().values();
        let todos = s.rows::<v1::Todo>().values();
        [
            s.rows::<v1::Agent>().keys().filter(|id| ours(id)).count() - 1,
            plan.filter(|node| lane(&node.id) && !extra(node)).count(),
            findings.filter(|finding| lane(&finding.lane_id)).count(),
            todos.filter(|todo| ours(&todo.agent_id)).count(),
            prs,
        ]
    })
}

fn assert_promise_kept(imported: &Imported, thread: &str, detail: &str) {
    let [before, after] = [&imported.previewed, &imported.committed].map(|i| item(i, thread));
    assert_eq!(before.detail(), detail, "{thread} preview");
    assert_eq!(after.detail(), detail, "{thread} commit");
    assert_eq!(before.message_count, after.message_count, "{thread}");
    assert_eq!(after.disposition(), ImportItemDisposition::Imported);
}

#[tokio::test]
async fn a_full_import_writes_the_whole_tree_with_the_previewed_counts() {
    let source = Source::full("tree");
    let rig = Rig::new("tree").await;
    let imported = rig.import(&source, DuplicatePolicy::Skip, &[]).await;

    assert_promise_kept(&imported, "r", ROOT_DETAIL);
    assert_promise_kept(&imported, "f", FORK_DETAIL);
    assert_promise_kept(
        &imported,
        "flat",
        item(&imported.previewed, "flat").detail(),
    );
    let listed = imported.previewed.iter();
    let listed = listed.filter(|item| item.item_kind() == "thread").count();
    assert_eq!(listed, 3, "the side chat and the agents are no items");
    let [mission, fork, flat] = ["r", "f", "flat"].map(|thread| imported.mission(thread));
    assert_eq!(written(&rig, &mission), [4, 4, 2, 2, 2]);
    assert_eq!(written(&rig, &fork), [1, 0, 0, 0, 0]);
    assert_eq!(written(&rig, &flat), [0; 5]);

    let root = rig.agent(&mission, "r").await;
    let a = rig.agent(&mission, "a").await;
    let expected = [
        ("r", None, AgentState::Waiting, 2, "Coordinator"),
        (
            "a",
            Some(&root),
            AgentState::Done,
            2,
            "Agent s-a · was running",
        ),
        (
            "b",
            Some(&a),
            AgentState::Done,
            0,
            "Agent s-b · was waiting",
        ),
        (
            "live",
            Some(&root),
            AgentState::Done,
            0,
            "Agent s-live · was running",
        ),
        (
            "subagent:leaf",
            Some(&a),
            AgentState::Done,
            0,
            "Agent leaf · was pending",
        ),
    ];
    for (thread, parent, state, children, title) in expected {
        let agent = rig.agent(&mission, thread).await;
        let row = rig.daemon.read(|s| s.get::<v1::Agent>(&agent.id).cloned());
        let row = row.expect("agent");
        let parent = parent.map(|parent| parent.id.clone());
        assert_eq!(
            (row.parent_id.clone(), row.state()),
            (parent, state),
            "{thread}"
        );
        assert_eq!(
            (row.child_count, row.title.as_str()),
            (children, title),
            "{thread}"
        );
    }
    let origins = rig.origins(&mission).await;
    assert!(
        !origins
            .values()
            .any(|origin| origin.source_thread_id == "settled"),
        "settled subagent must not be imported"
    );
    let row = rig.daemon.read(|s| s.get::<v1::Mission>(&mission).cloned());
    let counts = row.expect("mission").counts.expect("counts");
    assert_eq!((counts.waiting, counts.done, counts.failed), (1, 4, 0));
    let leaf = rig.agent(&mission, "subagent:leaf").await;
    assert_eq!(rig.texts(&leaf)[..2], ["Do leaf", "Did leaf"]);

    let b = rig.agent(&mission, "b").await;
    let nodes = [
        ("Node n1", true, a.id.as_str()),
        ("Node n2", true, b.id.as_str()),
        ("Node n3", false, ""),
        ("Node n4", false, ""),
        ("Plan-wide findings", true, ""),
        ("#1 Fix · open", true, a.id.as_str()),
        ("#2 Fix · merged", true, b.id.as_str()),
    ];
    for (title, done, owner) in nodes {
        let node = rig.node(&mission, title);
        let meta = rig.daemon.read(|s| s.internal.nodes.get(&node.id).cloned());
        assert_eq!(
            (meta.expect("meta").done, node.owner.as_str()),
            (done, owner),
            "{title}"
        );
        assert_eq!(
            (node.verdict, node.reviewed_sha.as_deref()),
            (None, None),
            "{title}"
        );
        assert_eq!(node.requires_pr, done.then_some(false), "{title}");
    }
}

#[tokio::test]
async fn a_partial_import_writes_the_previewed_counts_and_nothing_else() {
    let source = Source::full("partial");
    for (thread, detail, counts) in [
        ("r", ROOT_DETAIL, [4, 4, 2, 2, 2]),
        ("f", FORK_DETAIL, [1, 0, 0, 0, 0]),
    ] {
        let rig = Rig::new("partial").await;
        let imported = rig.import(&source, DuplicatePolicy::Skip, &[thread]).await;
        assert_promise_kept(&imported, thread, detail);
        let mission = imported.mission(thread);
        assert_eq!(written(&rig, &mission), counts, "{thread}");
        assert_eq!(missions(&rig), BTreeSet::from([mission]), "{thread}");
    }
}

#[tokio::test]
async fn a_second_import_skips_the_tree_or_keeps_both() {
    let source = Source::full("again");
    let rig = Rig::new("again").await;
    let first = rig.import(&source, DuplicatePolicy::Skip, &[]).await;
    let before = missions(&rig);
    assert_eq!(before.len(), 3);

    let (id, previewed) = rig.preview(&source).await;
    for thread in ["r", "f", "flat"] {
        let found = disposition(&previewed, thread);
        assert_eq!(found, ImportItemDisposition::Duplicate, "{thread}");
    }
    // Nothing is left to select, so this import ends at its preview or commits nothing.
    let skipped = rig.stage_and_commit(&id, DuplicatePolicy::Skip, &[]).await;
    assert_eq!(missions(&rig), before, "{skipped:?}");
    let issue = skipped.issue.as_ref().map(|issue| issue.code());
    assert_eq!(
        (skipped.phase(), issue),
        (v1::ReceiptPhase::Completed, None)
    );

    let both = rig.import(&source, DuplicatePolicy::KeepBoth, &["r"]).await;
    let copy = both.mission("r");
    assert!(!before.contains(&copy));
    assert_eq!(missions(&rig).len(), 4);
    assert_eq!(
        written(&rig, &copy),
        [4, 4, 2, 2, 0],
        "its PRs are stored already"
    );
    assert_eq!(written(&rig, &first.mission("r")), [4, 4, 2, 2, 2]);
    let root = rig.agent(&copy, "r").await;
    let note = rig.texts(&root).pop().expect("note");
    assert!(note.contains("2 already linked in Akort"), "{note}");
}

#[tokio::test]
async fn a_root_with_the_native_session_of_an_imported_one_stays_importable() {
    let source = Source::empty("native");
    for (thread, updated) in [("one", "2"), ("two", "1")] {
        source.root_thread(thread, updated);
        source.message(
            thread,
            &format!("m-{thread}"),
            "user",
            &format!("Ask {thread}"),
        );
        source.native_session(thread, "native-7");
    }
    let rig = Rig::new("native").await;
    let first = rig.import(&source, DuplicatePolicy::Skip, &["one"]).await;
    let one = rig.origins(&first.mission("one")).await;
    let native = one
        .values()
        .map(|origin| origin.native_session_id.as_deref());
    assert_eq!(native.collect::<Vec<_>>(), [Some("native-7")]);

    let (id, again) = rig.preview(&source).await;
    assert_eq!(disposition(&again, "one"), ImportItemDisposition::Duplicate);
    assert_eq!(disposition(&again, "two"), ImportItemDisposition::New);
    assert_eq!(item(&again, "two").copy_ref, None);
    rig.stage_and_commit(&id, DuplicatePolicy::Skip, &["one"])
        .await;
    let kept = rig.items(&id).await;
    assert_ne!(disposition(&kept, "two"), ImportItemDisposition::Imported);
    assert_eq!(
        item(&kept, "two").copy_ref,
        None,
        "nothing claims a copy of it"
    );

    let second = rig.import(&source, DuplicatePolicy::Skip, &[]).await;
    let two = rig.agent(&second.mission("two"), "two").await;
    assert_eq!(rig.texts(&two), ["Ask two"]);
    assert_eq!(missions(&rig).len(), 2);
}
