//! The classes cover the whole schema and state, every blocker counts, and an import never blocks itself.

mod cases;

use std::collections::BTreeSet;

use akort_daemon_kernel::session::{MigratedThreadMeta, write_migrated_thread_meta};

use super::*;
use crate::error::DaemonError;
use crate::import::store::UMCODE_SESSION_META_PREFIX;
use crate::state::*;
use crate::storage::{run_detached, set_meta};
use cases::{Case, KIND_CASES, STATE_CASES};

const PROJECT: &str = "project-000001";
const MISSION: &str = "mission-000002";
const AGENT: &str = "agent-000003";
const THREAD: &str = "thread-agent-000003";
const NODE: &str = "node-000004";
const EDGE: &str = "edge-000005";
const PR: &str = "pr-atlas/app.js-7";
const ITEM: &str = "transcript-000006";

fn created() -> Vec<v1::Ref> {
    [
        ("projects", PROJECT),
        ("missions", MISSION),
        ("agents", AGENT),
        ("plan_nodes", NODE),
        ("edges", EDGE),
        ("findings", "finding-000007"),
        ("todos", "todo-000008"),
        ("prs", PR),
        ("transcript", ITEM),
        ("mcp_servers", "github"),
    ]
    .map(|(kind, id)| named(kind, id))
    .to_vec()
}

fn named(kind: &str, id: &str) -> v1::Ref {
    v1::Ref {
        kind: kind.into(),
        id: id.into(),
        revision: 1,
        ..Default::default()
    }
}

fn row(id: &str) -> Option<v1::Ref> {
    Some(named("", id))
}

fn detached(check: impl FnOnce(&mut Tx)) {
    run_detached(
        &mut DaemonState::default(),
        "env",
        chrono::Utc::now(),
        |tx| {
            check(tx);
            Ok(())
        },
    )
    .expect("run")
    .expect("accepted");
}

/// Everything `created` lists, stored as an import commits it.
fn put_import(tx: &mut Tx) {
    let internal = tx.internal();
    internal
        .missions
        .insert(MISSION.into(), MissionMeta::default());
    internal.agents.insert(
        AGENT.into(),
        AgentMeta {
            mission_id: MISSION.into(),
            ..Default::default()
        },
    );
    internal.nodes.insert(
        NODE.into(),
        NodeMeta {
            mission_id: MISSION.into(),
            done: true,
            ..Default::default()
        },
    );
    tx.put(v1::Project {
        r#ref: row(PROJECT),
        ..Default::default()
    });
    tx.put(v1::Mission {
        r#ref: row(MISSION),
        project_id: PROJECT.into(),
        root_id: AGENT.into(),
        ..Default::default()
    });
    tx.put(v1::Agent {
        r#ref: row(AGENT),
        parent_id: Some(AGENT.into()),
        thread_id: THREAD.into(),
        ..Default::default()
    });
    tx.put(v1::TranscriptItem {
        r#ref: row(ITEM),
        thread_id: THREAD.into(),
        ..Default::default()
    });
    tx.put(v1::PlanNode {
        id: NODE.into(),
        owner: AGENT.into(),
        ..Default::default()
    });
    tx.put(v1::Edge {
        r#ref: row(EDGE),
        prerequisite_id: NODE.into(),
        dependent_id: NODE.into(),
        ..Default::default()
    });
    tx.put(v1::Finding {
        r#ref: row("finding-000007"),
        lane_id: NODE.into(),
        ..Default::default()
    });
    tx.put(v1::Todo {
        r#ref: row("todo-000008"),
        agent_id: AGENT.into(),
        ..Default::default()
    });
    tx.put(v1::PullRequest {
        r#ref: row(PR),
        lane_id: NODE.into(),
        ..Default::default()
    });
    let origin = MigratedThreadMeta {
        source_flavor: "t3_code".into(),
        source_thread_id: "t".into(),
        source_provider: None,
        source_model: None,
        native_session_id: Some("native-t".into()),
        imported_through_ordinal: 1,
    };
    write_migrated_thread_meta(tx.sql(), AGENT, &origin).expect("origin");
}

fn count(tx: &Tx) -> u64 {
    foreign_references(tx, &Footprint::new(&created())).expect("readable")
}

/// Counts after `change`, which is undone again.
fn count_after(tx: &mut Tx, change: impl FnOnce(&mut Tx)) -> u64 {
    let mut found = 0;
    let undone = tx.savepoint(|tx| {
        change(tx);
        found = count(tx);
        Err::<(), _>(DaemonError::Invalid("undo".into()))
    });
    assert!(undone.expect("usable").is_err());
    found
}

fn listed<B>(classes: &[(&'static str, Class<B>)]) -> BTreeSet<&'static str> {
    let names: BTreeSet<_> = classes.iter().map(|(name, _)| *name).collect();
    assert_eq!(names.len(), classes.len(), "a name has two classes");
    names
}

fn blocking<B>(classes: &[(&'static str, Class<B>)]) -> BTreeSet<&'static str> {
    let blocks = classes
        .iter()
        .filter(|(_, class)| matches!(class, Class::Blocks(_)));
    blocks.map(|(name, _)| *name).collect()
}

#[test]
fn every_table_of_a_migrated_database_has_a_class() {
    detached(|tx| {
        let mut statement = tx
            .sql()
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'")
            .expect("query");
        let tables = statement
            .query_map([], |row| row.get::<_, String>(0))
            .expect("rows")
            .collect::<Result<BTreeSet<_>, _>>()
            .expect("names");
        assert!(tables.len() > 50, "{tables:?}");
        let listed = listed(SQL_TABLES).into_iter().map(str::to_owned).collect();
        assert_eq!(tables, listed);
        for (table, class) in SQL_TABLES {
            if let Class::Blocks(rows) = class {
                tx.sql().prepare(&rows.query(table)).expect(table);
            }
        }
    });
}

macro_rules! kinds {
    ($($field:ident)*) => {{
        fn kind<T: TableEntity>(_: &BTreeMap<String, T>) -> &'static str {
            T::KIND
        }
        let Tables { $($field),* } = &Tables::default();
        BTreeSet::from([$(kind($field)),*])
    }};
}

macro_rules! fields {
    ($($field:ident)*) => {{
        let InternalState { $($field: _),* } = InternalState::default();
        BTreeSet::from([$(stringify!($field)),*])
    }};
}

#[test]
fn every_entity_kind_and_state_field_has_a_class() {
    let kinds = kinds!(
        agents missions waves queue_items requests todos projects watchers plan_nodes
        edges findings milestones file_locks landing_stages prs pr_checks
        review_threads guides harnesses models pools accounts pins route_events policies
        fallback_entries capabilities roles mcp_servers quotas usage environments routes devices
        leases waiters handoffs host_receipts processes recovery_batches recovery_leads stages
        stage_checks artifacts chunks watcher_runs contracts log_chunks scheduled_tasks
        activity
    );
    assert_eq!(kinds, listed(ENTITY_KINDS));
    let fields = fields!(
        seeded_atlas sequence agent_ordinal agents nodes node_design_adoption accounts missions
        review_slots policy_active_ordinal resources staged_bindings
        device_credentials inference_reservations transfer_acknowledgments uncertain_outbox_intents
        removed_watcher_missions removed_watcher_targets wave_meta lease_scopes route_endpoints
        queued_send_meta node_specs lane_pr_order pipelining
    );
    assert_eq!(fields, listed(STATE_FIELDS));
}

#[test]
fn an_untouched_import_never_blocks_itself() {
    detached(|tx| {
        put_import(tx);
        assert_eq!(count(tx), 0);
        let derived = count_after(tx, |tx| {
            for key in [
                format!("docs_rev:{PROJECT}:docs/a.md"),
                format!("docs_invalid:{PROJECT}:docs/a.md"),
                "mcp_server_generation:github".to_owned(),
                format!("{UMCODE_SESSION_META_PREFIX}{AGENT}"),
                format!("{UMCODE_SESSION_META_PREFIX}x:{MISSION}/{PR}"),
            ] {
                set_meta(tx.sql(), &key, "1").expect("meta");
            }
            tx.put(v1::Mission {
                r#ref: row("mission-9"),
                project_id: "project-9".into(),
                ..Default::default()
            });
        });
        assert_eq!(derived, 0);
    });
}

/// Inserts one row whose `column` is `value`; every other required column gets a filler that keeps the row live.
fn insert(tx: &Tx, table: &str, column: &str, value: &str, state: Option<(&str, &str)>) {
    let mut info = tx
        .sql()
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("info");
    let columns = info
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })
        .expect("columns")
        .collect::<Result<Vec<_>, _>>()
        .expect("columns");
    let (mut names, mut values) = (Vec::new(), Vec::new());
    for (name, kind, required) in columns {
        let literal = if name == column {
            format!("'{value}'")
        } else if let Some((_, state)) = state.filter(|(of, _)| *of == name) {
            state.to_owned()
        } else if !required {
            continue;
        } else if name == "unresolved" {
            "1".into()
        } else if kind == "INTEGER" {
            "0".into()
        } else {
            "'x'".into()
        };
        names.push(name);
        values.push(literal);
    }
    let insert = format!(
        "INSERT INTO {table} ({}) VALUES ({})",
        names.join(", "),
        values.join(", ")
    );
    tx.sql().execute(&insert, []).expect(&insert);
}

/// Lets a filler row stand for a real one: only the columns the blocker query reads matter.
fn relax_schema(tx: &Tx) {
    let mut triggers = tx
        .sql()
        .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger'")
        .expect("query");
    let names = triggers
        .query_map([], |row| row.get::<_, String>(0))
        .expect("rows")
        .collect::<Result<Vec<_>, _>>()
        .expect("names");
    for name in names {
        tx.sql()
            .execute_batch(&format!("DROP TRIGGER {name}"))
            .expect("drop");
    }
    tx.sql()
        .execute_batch("PRAGMA ignore_check_constraints = ON; PRAGMA defer_foreign_keys = ON")
        .expect("relax");
}

#[test]
fn every_blocking_column_counts_only_while_it_names_the_import() {
    detached(|tx| {
        put_import(tx);
        relax_schema(tx);
        for (table, class) in SQL_TABLES {
            let Class::Blocks(rows) = class else { continue };
            for column in rows.columns {
                for (value, expected) in [(NODE, 1), ("node-9", 0)] {
                    let found = count_after(tx, |tx| insert(tx, table, column, value, None));
                    assert_eq!(found, expected, "{table}.{column} = {value}");
                }
            }
        }
        for (table, column, state) in [
            ("agent_tokens", "agent_id", ("revoked", "1")),
            ("browser_tab_policies", "actor", ("revoked_at_ms", "1")),
            (
                "model_approval_grants",
                "mission_id",
                ("revoked_at_ms", "1"),
            ),
            ("outbox", "target_id", ("state", "'done'")),
            ("recovery_leads", "lead_id", ("unresolved", "0")),
            (
                "resource_scopes",
                "agent_id",
                ("ended_at", "'2027-01-01T00:00:00Z'"),
            ),
            ("session_handles", "agent_id", ("state", "'closed'")),
            (
                "thread_read_grants",
                "target_thread_id",
                ("revoked_at_ms", "1"),
            ),
            ("update_resume_list", "agent_id", ("resumed_at_ms", "1")),
        ] {
            let found = count_after(tx, |tx| insert(tx, table, column, AGENT, Some(state)));
            assert_eq!(found, 0, "{table} is settled");
        }
    });
}

#[test]
fn composite_meta_keys_block() {
    detached(|tx| {
        put_import(tx);
        let hexed = hex::encode(MISSION);
        for key in [
            format!("adopt.owner_epoch.{NODE}"),
            format!("design.native_root.14:{MISSION}:1:n:1"),
            format!("browser.popup_grant.{hexed}.00.00"),
            format!("import.umcode_sessions:{AGENT}"),
        ] {
            let found = count_after(tx, |tx| set_meta(tx.sql(), &key, "1").expect("meta"));
            assert_eq!(found, 1, "{key}");
        }
    });
}

#[test]
fn a_composite_key_names_a_pull_request_only_as_a_whole() {
    let created = [named("prs", "pr-acme/app-13")];
    let footprint = Footprint::new(&created);
    for value in [
        "pr-acme/app-13",
        "project=p;entity=pr-acme/app-13",
        "entity=pr-acme/app-13;turn=t",
        "forge:approve:pr-acme/app-13:abc:1",
        "archived-pr/14/pr-acme/app-13/node-000099",
    ] {
        assert!(footprint.names(value), "{value}");
    }
    for value in [
        "entity=pr-acme/app-1",
        "entity=pr-acme/app-130",
        "entity=xpr-acme/app-13",
        "pr-acme/app-13.preview-7",
        "entity=pr-acme/app-13.preview-7",
        "pr-acme/app-13/tools-2",
        "pr-git.example.com/pr-acme/app-13",
        "archived-pr/24/pr-acme/app-13.preview-7/node-000099",
        "acme/app",
    ] {
        assert!(!footprint.names(value), "{value}");
    }
}

#[test]
fn a_check_of_another_repository_never_blocks() {
    detached(|tx| {
        put_import(tx);
        for (pr_id, blocks) in [(format!("{PR}.preview-7"), 0), (PR.to_owned(), 1)] {
            let check = v1::PrCheck {
                r#ref: row("check-foreign"),
                pr_id,
                ..Default::default()
            };
            assert_eq!(count_after(tx, |tx| tx.put(check)), blocks);
        }
    });
}

#[test]
fn an_unreadable_table_refuses() {
    detached(|tx| {
        put_import(tx);
        tx.sql()
            .execute_batch("ALTER TABLE outbox RENAME TO gone")
            .expect("damage");
        assert!(foreign_references(tx, &Footprint::new(&created())).is_err());
    });
}

#[test]
fn every_blocking_kind_and_state_field_counts() {
    detached(|tx| {
        put_import(tx);
        for (name, change) in KIND_CASES.iter().chain(STATE_CASES) {
            assert_eq!(count_after(tx, change), 1, "{name}");
        }
        // Recovery rows are written to SQL at once, so both mirrors count, and only while unresolved.
        for (unresolved, expected) in [(true, 2), (false, 0)] {
            let found = count_after(tx, |tx| {
                let lead = v1::RecoveryLeadEntry {
                    recovery_id: "r".into(),
                    lead_id: AGENT.into(),
                    unresolved,
                    last_outcome: None,
                };
                let flushed = tx.savepoint(|tx| {
                    tx.put(lead);
                    Ok::<_, DaemonError>(())
                });
                flushed.expect("usable").expect("flushed");
            });
            assert_eq!(found, expected, "recovery_leads");
        }
        assert_eq!(count(tx), 0, "every change was undone");
    });
    let covered = |cases: &[Case]| cases.iter().map(|(name, _)| *name).collect::<BTreeSet<_>>();
    let mut kinds = covered(KIND_CASES);
    kinds.insert("recovery_leads");
    assert_eq!(kinds, blocking(ENTITY_KINDS));
    assert_eq!(covered(STATE_CASES), blocking(STATE_FIELDS));
}
