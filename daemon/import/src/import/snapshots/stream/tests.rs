// SPDX-License-Identifier: AGPL-3.0-only
//! The order of a plan, and how its threads are split and handed over.

use super::*;
use crate::import::snapshots::{MAX_IMPORT_ITEMS, MigrationThread};
use crate::import::umcode::TreeOutline;

const KINDS: [SourceKind; 3] = [
    SourceKind::T3Code,
    SourceKind::ClaudeCode,
    SourceKind::Codex,
];

fn thread(id: &str, created_at: Option<&str>, updated_at: Option<&str>) -> MigrationThread {
    MigrationThread {
        source_path: format!("thread:{id}"),
        thread_id: id.into(),
        title: id.into(),
        project_key: None,
        workspace_root: None,
        provider: None,
        model: None,
        native_session_id: None,
        message_count: 1,
        created_at: created_at.map(str::to_owned),
        updated_at: updated_at.map(str::to_owned),
        detail: String::new(),
        outline: TreeOutline::default(),
        folder: None,
    }
}

fn plan(flavor: SourceKind, threads: Vec<MigrationThread>) -> MigrationPlan {
    MigrationPlan {
        flavor,
        projects: Vec::new(),
        threads,
        mcp_servers: Vec::new(),
        preferences: None,
        item_meta: BTreeMap::new(),
        markers: Vec::new(),
        folders: Vec::new(),
        owned_sessions: Vec::new(),
        managed_paths: Vec::new(),
    }
}

fn paths(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| format!("thread:{id}")).collect()
}

/// Feeds `plan`, stops after `max_parts` parts, and returns the batches and every loaded path.
fn feed(
    plan: MigrationPlan,
    selected: &[String],
    max_parts: usize,
) -> (Vec<Vec<String>>, Vec<String>) {
    let request = StreamRequest {
        thread_source_paths: selected,
        max_messages_per_thread: 1,
        first_batch: 1,
        later_batches: 2,
    };
    let (mut batches, mut parts, mut loaded) = (Vec::new(), 0, Vec::new());
    let mut emit = |part: Streamed| -> ControlFlow<()> {
        parts += 1;
        if let Streamed::Threads(batch) = part {
            batches.push(batch.paths);
        }
        if parts < max_parts {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    };
    let mut feed = Feed {
        path: "/src".into(),
        identity: (0, 0),
        request: &request,
        emit: &mut emit,
    };
    let ordered = feed.scanned(plan, "v").expect("scan");
    let mut load = |path: &str| {
        loaded.push(path.to_owned());
        Ok(Some(LoadedThreadTurns::default()))
    };
    feed.threads(&ordered, &mut load, |_| Ok(()))
        .expect("threads");
    (batches, loaded)
}

#[test]
fn every_source_is_loaded_newest_first_and_undated_threads_last() {
    for kind in KINDS {
        let threads = vec![
            thread("undated", None, None),
            thread("old", None, Some("2026-01-01T00:00:00Z")),
            thread("same-1", None, Some("2026-02-01T00:00:00Z")),
            thread("same-2", None, Some("2026-02-01T00:00:00Z")),
            thread("created", Some("2026-03-01T00:00:00Z"), None),
            thread("new", None, Some("2026-04-01T00:00:00Z")),
        ];
        let selected = paths(&[
            "old", "undated", "same-2", "gone", "same-1", "new", "created",
        ]);
        let (batches, loaded) = feed(plan(kind, threads), &selected, usize::MAX);
        let order = paths(&[
            "new", "created", "same-1", "same-2", "old", "undated", "gone",
        ]);
        assert_eq!(loaded, order, "{kind:?}");
        let sizes: Vec<usize> = batches.iter().map(Vec::len).collect();
        assert_eq!(sizes, [1, 2, 2, 2], "{kind:?}");
        assert_eq!(batches.concat(), order, "{kind:?}");
    }
}

#[test]
fn the_order_does_not_decide_which_threads_the_limit_keeps() {
    let mut threads: Vec<MigrationThread> = (0..MAX_IMPORT_ITEMS)
        .map(|at| thread(&format!("t{at}"), None, None))
        .collect();
    threads[7].updated_at = Some("2026-01-01T00:00:00Z".into());
    threads.push(thread("cut", None, Some("2026-04-01T00:00:00Z")));
    let (kept, ..) = finalize_plan("/src", plan(SourceKind::T3Code, threads), "v");
    assert_eq!(kept.threads.len(), MAX_IMPORT_ITEMS);
    assert!(kept.threads.iter().all(|thread| thread.thread_id != "cut"));
    assert_eq!(kept.threads[0].thread_id, "t7");
    assert_eq!(kept.threads[1].thread_id, "t0");
}

#[test]
fn nothing_more_is_read_once_the_receiver_is_gone() {
    let threads = || {
        let ids = ["a", "b", "c", "d"];
        ids.iter().map(|id| thread(id, None, None)).collect()
    };
    let selected = paths(&["a", "b", "c", "d"]);
    for (max_parts, read) in [(1, 0), (2, 1), (3, 3)] {
        let plan = plan(SourceKind::Codex, threads());
        let (_, loaded) = feed(plan, &selected, max_parts);
        assert_eq!(loaded.len(), read, "after {max_parts} parts");
    }
}
