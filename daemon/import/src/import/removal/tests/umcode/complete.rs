//! A removal leaves nothing that names the import, found by reading every table.

use super::*;
use crate::harness::session_store::{MigratedThreadMeta, write_migrated_thread_meta};
use crate::import::removal::verify::TRANSCRIPT_ROWS;
use crate::import::store;
use crate::storage::codec;

/// Writes every staged row, and the internal state, which a savepoint stores only once it was borrowed.
fn flush(tx: &mut Tx) {
    let flushed = tx.savepoint(|tx| {
        tx.internal();
        Ok::<_, DaemonError>(())
    });
    flushed.expect("usable").expect("flushed");
}

/// Every table outside the history class, and the whole state in memory, with a decoded value holding one of `ids`.
fn places_naming(tx: &mut Tx, ids: &[String]) -> BTreeSet<String> {
    flush(tx);
    let names = |text: &[u8]| {
        let mut ids = ids.iter();
        ids.any(|id| text.windows(id.len()).any(|part| part == id.as_bytes()))
    };
    let mut places = BTreeSet::new();
    if names(format!("{:?}", tx.state()).as_bytes()) {
        places.insert("memory".to_owned());
    }
    let mut tables = tx
        .sql()
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .expect("tables");
    let tables = tables.query_map([], |row| row.get::<_, String>(0));
    for table in tables.expect("tables").map(|name| name.expect("name")) {
        let class = SQL_TABLES.iter().find(|(name, _)| *name == table);
        if matches!(class, Some((_, Class::History))) {
            continue;
        }
        let mut rows = tx
            .sql()
            .prepare(&format!("SELECT * FROM {table}"))
            .expect("table");
        let columns = rows.column_count();
        let encoded = rows
            .column_index("codec")
            .ok()
            .map(|codec| (codec, rows.column_index("body").expect("an encoded body")));
        let mut rows = rows.query([]).expect("rows");
        while let Some(row) = rows.next().expect("row") {
            for column in 0..columns {
                use rusqlite::types::ValueRef::{Blob, Text};
                let (Text(value) | Blob(value)) = row.get_ref(column).expect("value") else {
                    continue;
                };
                let codec = match encoded {
                    Some((codec, body)) if body == column => row.get(codec).expect("codec"),
                    _ => 0,
                };
                if names(&codec::decode(&table, codec, value).expect("decoded")) {
                    places.insert(table.clone());
                }
            }
        }
    }
    places
}

/// MCP server keys are left out: they are names, and their generation is kept on purpose.
fn footprint_ids(created: &[v1::Ref]) -> Vec<String> {
    let ids = created.iter().filter(|entity| entity.kind != MCP_SERVERS);
    ids.map(|entity| entity.id.clone()).collect()
}

#[test]
fn an_id_only_inside_a_compressed_body_is_found() {
    with_tx(|tx| {
        let id = "leftover-000099";
        let words = "words of a long answer ".repeat(100);
        let mut item = crate::transcript::test_support::row("holder", "elsewhere", 1);
        item.body = Some(v1::transcript_item::Body::Text(v1::TextSegment {
            text: format!("{words}{id} {words}"),
            ..Default::default()
        }));
        tx.put(item);
        flush(tx);
        let query =
            "SELECT codec, instr(body, CAST(?1 AS BLOB)) FROM transcript_items WHERE id = 'holder'";
        let stored: (i64, i64) = tx
            .sql()
            .query_row(query, [id], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("row");
        assert_eq!(stored, (1, 0), "a raw search cannot see the id");
        let expected = BTreeSet::from(["transcript_items".to_owned()]);
        assert_eq!(places_naming(tx, &[id.to_owned()]), expected);
    });
}

#[test]
fn nothing_names_a_removed_import() {
    imported(|tx, created| {
        let ids = footprint_ids(created);
        for (table, column, id) in [
            ("transcript_attachments", "item_id", ITEM),
            ("transcript_refs", "item_id", ITEM),
            ("project_settings", "project_id", PROJECT),
            ("project_tracked_folders", "project_id", PROJECT),
        ] {
            insert_relaxed(tx, table, column, id);
        }
        let places = places_naming(tx, &ids);
        let expected = [
            "entities",
            "memory",
            "meta",
            "project_settings",
            "project_tracked_folders",
            "state_snapshots",
            "transcript_attachments",
            "transcript_items",
            "transcript_refs",
        ];
        assert_eq!(
            places,
            expected.map(str::to_owned).into(),
            "the search works"
        );

        let before = events(tx).len();
        remove(tx, named(MISSIONS, MISSION)).expect("removed");
        assert_eq!(places_naming(tx, &ids), BTreeSet::new());

        let deleted = events(tx).split_off(before);
        let mut kinds: Vec<&str> = deleted.iter().map(|event| event.0.as_str()).collect();
        kinds.dedup();
        assert_eq!(
            kinds,
            [
                "findings",
                "prs",
                "edges",
                "plan_nodes",
                "todos",
                "transcript",
                "agents",
                "missions",
                "projects"
            ]
        );
        assert_eq!(deleted.len(), created.len());
        for (kind, id, project) in &deleted {
            assert_eq!(project.as_deref(), Some(PROJECT), "{kind} {id}");
        }
        assert!(
            remove(tx, named(MISSIONS, MISSION)).is_err(),
            "removed once"
        );
    });
}

fn insert_relaxed(tx: &Tx, table: &str, column: &str, id: &str) {
    tx.sql()
        .execute_batch("PRAGMA ignore_check_constraints = ON")
        .expect("relax");
    insert(tx, table, column, id);
}

#[test]
fn a_cycle_is_removed_like_a_tree() {
    imported(|tx, created| {
        let last = ids_of(created, AGENTS).last().expect("child").to_owned();
        let mut root = tx.get::<v1::Agent>(AGENT).expect("root").clone();
        root.parent_id = Some(last);
        tx.put(root);
        let mut edge = tx.get::<v1::Edge>(EDGE).expect("edge").clone();
        edge.dependent_id = edge.prerequisite_id.clone();
        tx.put(edge);
        remove(tx, named(MISSIONS, MISSION)).expect("removed");
        assert_eq!(places_naming(tx, &footprint_ids(created)), BTreeSet::new());
    });
}

#[test]
fn the_docs_index_neither_blocks_nor_goes() {
    imported(|tx, _| {
        for key in ["docs_rev", "docs_invalid"] {
            set_meta(tx.sql(), &format!("{key}:{PROJECT}:docs/a.md"), "1").expect("meta");
        }
        insert_relaxed(tx, "project_docs", "project_id", PROJECT);
        remove(tx, named(PROJECTS, PROJECT)).expect("removed");
        let kept = "SELECT (SELECT COUNT(*) FROM project_docs WHERE project_id = ?1)
             + (SELECT COUNT(*) FROM meta WHERE key LIKE 'docs\\_%:' || ?1 || ':%' ESCAPE '\\')";
        let kept: i64 = tx
            .sql()
            .query_row(kept, [PROJECT], |row| row.get(0))
            .expect("count");
        assert_eq!(kept, 3);
    });
}

#[test]
fn flat_imports_of_every_tool_are_removed_with_all_their_missions() {
    for kind in [
        SourceKind::T3Code,
        SourceKind::ClaudeCode,
        SourceKind::Codex,
    ] {
        with_tx(|tx| {
            let thread = |id| (id, Some(loaded(&["hi", "there"], 0, None)));
            let record = commit(tx, kind, vec![thread("a"), thread("b")]).expect("commit");
            let ids = footprint_ids(&record.created);
            assert_eq!(ids_of(&record.created, MISSIONS).count(), 2);
            assert!(!places_naming(tx, &ids).is_empty());
            remove(tx, named(MISSIONS, MISSION)).expect("removed");
            assert_eq!(places_naming(tx, &ids), BTreeSet::new(), "{kind:?}");
        });
    }
}

/// Writes what the commit code before agent trees (0bbd6368) wrote for one flat thread.
fn put_flat_import(tx: &mut Tx) -> Vec<v1::Ref> {
    // Metadata as the first version stored it: fields added since are absent and take their serde defaults.
    let mission = serde_json::json!({
        "owner_epoch": 1,
        "owner_environment_id": "env",
        "runtime_mode": v1::RuntimeMode::ApprovalRequired as i32,
    });
    let agent = serde_json::json!({
        "mission_id": MISSION,
        "turn_id": format!("turn-{AGENT}-1"),
        "explicit_stop": false,
        "recovery_paused": false,
        "failback_pending": false,
        "policy_id": null,
        "route_ordinal": 0,
        "reconnect_attempts": 0,
        "ordinal": 0,
        "turn_settled": true,
    });
    let mission = serde_json::from_value(mission).expect("mission");
    let agent = serde_json::from_value(agent).expect("agent");
    tx.internal().missions.insert(MISSION.into(), mission);
    tx.internal().agents.insert(AGENT.into(), agent);
    let origin = MigratedThreadMeta {
        source_flavor: "t3_code".into(),
        source_thread_id: "t".into(),
        source_provider: None,
        source_model: None,
        native_session_id: None,
        imported_through_ordinal: 1,
    };
    write_migrated_thread_meta(tx.sql(), AGENT, &origin).expect("origin");
    let refs = [
        (PROJECTS, PROJECT),
        (TRANSCRIPT, ITEM),
        (AGENTS, AGENT),
        (MISSIONS, MISSION),
    ]
    .map(|(kind, id)| tx.make_ref(kind, id, 1));
    let [project_ref, item_ref, agent_ref, mission_ref] = refs.clone().map(Some);
    tx.put(v1::Project {
        r#ref: project_ref,
        workspace_ref: Some(tx.make_ref("imported", "imported:t3_code", 0)),
        ..Default::default()
    });
    tx.put(v1::Mission {
        r#ref: mission_ref,
        project_id: PROJECT.into(),
        root_id: AGENT.into(),
        pause_phase: Some(v1::PausePhase::Live as i32),
        counts: Some(v1::AgentCounts {
            waiting: 1,
            ..Default::default()
        }),
        ..Default::default()
    });
    tx.put(v1::Agent {
        r#ref: agent_ref,
        thread_id: THREAD.into(),
        role_key: "coordinator".into(),
        state: Some(v1::AgentState::Waiting as i32),
        ..Default::default()
    });
    let mut item = crate::transcript::test_support::row(ITEM, THREAD, 1);
    item.r#ref = item_ref;
    tx.put(item);
    refs.to_vec()
}

#[test]
fn an_import_from_before_agent_trees_is_removed() {
    with_tx(|tx| {
        let created = put_flat_import(tx);
        let mut row = ImportRow {
            id: "old".into(),
            actor: tx.actor.to_owned(),
            kind: SourceKind::T3Code,
            path: "/src".into(),
            state: State::Previewed,
            record: ImportRecord {
                created,
                snapshot_flavor: Some("t3_code".into()),
                ..Default::default()
            },
        };
        store::insert(tx.sql(), &row, 1).expect("insert");
        for state in [State::Staged, State::Committed] {
            let from = std::mem::replace(&mut row.state, state);
            store::update(tx.sql(), &row, from, 1).expect("advance");
        }
        let ids = footprint_ids(&row.record.created);
        assert!(!places_naming(tx, &ids).is_empty());
        remove(tx, named(MISSIONS, MISSION)).expect("removed");
        assert_eq!(places_naming(tx, &ids), BTreeSet::new());
    });
}

#[test]
fn transcript_rows_are_found_by_index() {
    with_tx(|tx| {
        let mut plan = tx
            .sql()
            .prepare(&format!("EXPLAIN QUERY PLAN {TRANSCRIPT_ROWS}"))
            .expect("plan");
        let steps = plan.query_map(["[]", "[]"], |row| row.get::<_, String>(3));
        let steps: Result<Vec<_>, _> = steps.expect("steps").collect();
        let steps = steps.expect("steps").join("\n");
        assert!(steps.contains("SEARCH transcript_items"), "{steps}");
        assert!(!steps.contains("SCAN transcript_items"), "{steps}");
    });
}
