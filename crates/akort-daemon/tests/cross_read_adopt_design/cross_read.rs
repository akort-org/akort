// SPDX-License-Identifier: AGPL-3.0-only

use akort_daemon::fixture::ids;
use akort_daemon::mcp::preamble::estimate_tokens;
use akort_daemon::mcp::tools::dispatch_builtin_tool;
use akort_daemon::storage::{ThreadReadGrant, insert_thread_read_grant, revoke_thread_read_grant};
use akort_daemon::{Actor, AkortDaemon, v1};
use serde_json::{Value, json};

use super::common::*;

const SR_ROOT: &str = "agent-sr-root";
const AI_ROOT: &str = "agent-ai-root";
const THREAD_EVENTS: &str = "thread-events";

async fn agent_actor(daemon: &AkortDaemon, token: &str, agent: &str, role: &str) -> Actor {
    let mission = daemon
        .read(|s| s.internal.agents.get(agent).map(|m| m.mission_id.clone()))
        .expect("seeded agent");
    let pin_agent = agent.to_owned();
    let pin_generation = daemon
        .host(move |tx| {
            if let Some(pin) = tx.get::<v1::Pin>(&pin_agent) {
                return Ok(pin.generation);
            }
            let generation = akort_daemon::mcp::auth::next_pin_generation(tx, &pin_agent, 1)?;
            let pin_ref = tx.make_ref("pins", &pin_agent, generation);
            tx.put(v1::Pin {
                r#ref: Some(pin_ref.clone()),
                agent_id: pin_agent.clone(),
                generation,
                ..Default::default()
            });
            if let Some(mut row) = tx.get::<v1::Agent>(&pin_agent).cloned() {
                row.pin_ref = Some(pin_ref);
                tx.put(row);
            }
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("pin");
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(&mission)
            .map_or(1, |m| m.owner_epoch)
    });
    let bearer = format!("akort-agent:{token}:a1b2c3d4e5f60718293a4b5c6d7e8f90");
    let digest = akort_daemon::authz::token_digest_hex(&bearer);
    let (token_id, agent_id, role_key, mission_id) = (
        token.to_owned(),
        agent.to_owned(),
        role.to_owned(),
        mission.clone(),
    );
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                    rusqlite::params![
                        token_id,
                        agent_id,
                        role_key,
                        mission_id,
                        owner_epoch as i64,
                        pin_generation as i64,
                        digest
                    ],
                )
                .expect("token row");
            Ok(())
        })
        .await
        .expect("host")
        .expect("token");
    Actor::agent(token, agent, role, mission, owner_epoch, pin_generation)
}

async fn grant(
    daemon: &AkortDaemon,
    id: &str,
    kind: &str,
    grantee: &str,
    thread: &str,
    mission: &str,
) {
    let row = ThreadReadGrant {
        grant_id: id.to_owned(),
        grantor_principal: "owner".to_owned(),
        grantee_kind: kind.to_owned(),
        grantee_id: grantee.to_owned(),
        target_thread_id: thread.to_owned(),
        target_mission_id: mission.to_owned(),
        created_at_ms: 1,
    };
    daemon
        .host(move |tx| {
            insert_thread_read_grant(tx.sql, &row).expect("insert grant");
            Ok(())
        })
        .await
        .expect("host")
        .expect("grant");
}

async fn revoke(daemon: &AkortDaemon, id: &str) {
    let id = id.to_owned();
    let revoked = daemon
        .host(move |tx| Ok(revoke_thread_read_grant(tx.sql, &id, "owner", 2).expect("revoke")))
        .await
        .expect("host")
        .expect("revoke");
    assert!(revoked);
}

async fn seed_items(daemon: &AkortDaemon, thread: &str, texts: Vec<String>) {
    let thread = thread.to_owned();
    daemon
        .host(move |tx| {
            for (index, text) in texts.into_iter().enumerate() {
                let ordinal = index as u64 + 1;
                let id = format!("{thread}-ti-{ordinal:03}");
                let r#ref = tx.make_ref("transcript", &id, 1);
                tx.put(v1::TranscriptItem {
                    r#ref: Some(r#ref),
                    thread_id: thread.clone(),
                    turn_id: "turn-x".to_owned(),
                    ordinal,
                    body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                        author_id: "agent-events".to_owned(),
                        text,
                        ..Default::default()
                    })),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("items");
}

async fn read(daemon: &AkortDaemon, actor: &Actor, args: Value) -> Result<Value, String> {
    let mut call = json!({ "action": "read_transcript" });
    for (key, value) in args.as_object().expect("object") {
        call[key] = value.clone();
    }
    match dispatch_builtin_tool(daemon, actor, "akort.subtree_read", call).await {
        Ok(result) => {
            assert!(!result.is_error, "{:?}", result.payload);
            Ok(result.payload)
        }
        Err(error) => {
            assert_eq!(error.code(), "PERMISSION_DENIED", "{error:?}");
            Err(error.to_string())
        }
    }
}

fn ordinals(page: &Value) -> Vec<u64> {
    page["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["ordinal"].as_u64().expect("ordinal"))
        .collect()
}

#[tokio::test]
async fn same_mission_read_follows_subtree_visibility() {
    let dir = TestDir::new("cross-read-same");
    let daemon = open_seeded(&dir, clock());
    let client = agent_actor(&daemon, "tok-client", ids::AGENT_CLIENT, "lead").await;
    let page = read(&daemon, &client, json!({ "agent_id": ids::AGENT_MAP_VIEW }))
        .await
        .expect("direct child is visible");
    assert_eq!(page["thread_id"], ids::THREAD_MAP_VIEW);
    assert!(!ordinals(&page).is_empty());
    let by_thread = read(
        &daemon,
        &client,
        json!({ "thread_id": ids::THREAD_MAP_VIEW }),
    )
    .await
    .expect("thread id resolves to the same thread");
    assert_eq!(by_thread["items"], page["items"]);
    read(&daemon, &client, json!({ "agent_id": ids::AGENT_EVENTS }))
        .await
        .expect_err("a lead sees only its direct children");
    shutdown(daemon);
}

#[tokio::test]
async fn cross_mission_read_requires_an_active_matching_grant() {
    let dir = TestDir::new("cross-read-grant");
    let daemon = open_seeded(&dir, clock());
    let reader = agent_actor(&daemon, "tok-sr", SR_ROOT, "coordinator").await;
    let target = json!({ "agent_id": ids::AGENT_MAP_VIEW });

    let ungranted = read(&daemon, &reader, target.clone())
        .await
        .expect_err("no grant");

    grant(
        &daemon,
        "g-other",
        "agent",
        AI_ROOT,
        ids::THREAD_MAP_VIEW,
        ids::MISSION_LIVE,
    )
    .await;
    let other = read(&daemon, &reader, target.clone())
        .await
        .expect_err("other grantee");
    assert_eq!(other, ungranted);

    grant(
        &daemon,
        "g-wrong-mission",
        "agent",
        SR_ROOT,
        ids::THREAD_MAP_VIEW,
        ids::MISSION_USAGE,
    )
    .await;
    let wrong = read(&daemon, &reader, target.clone())
        .await
        .expect_err("non-canonical mission");
    assert_eq!(wrong, ungranted);
    revoke(&daemon, "g-wrong-mission").await;

    grant(
        &daemon,
        "g-live",
        "agent",
        SR_ROOT,
        ids::THREAD_MAP_VIEW,
        ids::MISSION_LIVE,
    )
    .await;
    let page = read(&daemon, &reader, target.clone())
        .await
        .expect("granted");
    assert_eq!(page["thread_id"], ids::THREAD_MAP_VIEW);
    assert!(!ordinals(&page).is_empty());
    read(
        &daemon,
        &reader,
        json!({ "thread_id": ids::THREAD_COORDINATOR }),
    )
    .await
    .expect_err("a grant covers only its own thread");

    revoke(&daemon, "g-live").await;
    let revoked = read(&daemon, &reader, target.clone())
        .await
        .expect_err("revoked");
    assert_eq!(revoked, ungranted);

    grant(
        &daemon,
        "g-principal",
        "principal",
        SR_ROOT,
        ids::THREAD_MAP_VIEW,
        ids::MISSION_LIVE,
    )
    .await;
    read(&daemon, &reader, target)
        .await
        .expect("principal grant");
    shutdown(daemon);
}

#[tokio::test]
async fn unknown_target_is_indistinguishable_from_unauthorized() {
    let dir = TestDir::new("cross-read-oracle");
    let daemon = open_seeded(&dir, clock());
    let reader = agent_actor(&daemon, "tok-sr", SR_ROOT, "coordinator").await;
    let unauthorized = read(&daemon, &reader, json!({ "agent_id": ids::AGENT_MAP_VIEW }))
        .await
        .expect_err("ungranted");
    for target in [
        json!({ "agent_id": "agent-does-not-exist" }),
        json!({ "thread_id": "thread-does-not-exist" }),
        json!({ "thread_id": ids::THREAD_MAP_VIEW }),
    ] {
        let err = read(&daemon, &reader, target.clone())
            .await
            .expect_err("denied");
        assert_eq!(err, unauthorized, "{target}");
    }
    let unknown_for_owner = read(
        &daemon,
        &owner(),
        json!({ "agent_id": "agent-does-not-exist" }),
    )
    .await
    .expect_err("unknown");
    assert_eq!(unknown_for_owner, unauthorized);
    shutdown(daemon);
}

#[tokio::test]
async fn pages_respect_items_tail_cursor_and_token_bounds() {
    let dir = TestDir::new("cross-read-bounds");
    let daemon = open_seeded(&dir, clock());
    seed_items(
        &daemon,
        THREAD_EVENTS,
        (1..=10).map(|n| format!("event {n}")).collect(),
    )
    .await;
    let root = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;

    let first = read(
        &daemon,
        &root,
        json!({ "agent_id": ids::AGENT_EVENTS, "max_items": 3 }),
    )
    .await
    .expect("root sees its mission");
    assert_eq!(ordinals(&first), [1, 2, 3]);
    assert_eq!(first["next_after_ordinal"], 3);

    let second = read(
        &daemon,
        &root,
        json!({ "thread_id": THREAD_EVENTS, "after_ordinal": 3, "max_items": 3 }),
    )
    .await
    .expect("cursor page");
    assert_eq!(ordinals(&second), [4, 5, 6]);
    assert_eq!(second["next_after_ordinal"], 6);

    let tail = read(
        &daemon,
        &root,
        json!({ "thread_id": THREAD_EVENTS, "tail": 2 }),
    )
    .await
    .expect("tail");
    assert_eq!(ordinals(&tail), [9, 10]);
    assert_eq!(tail["next_after_ordinal"], Value::Null);

    let rest = read(
        &daemon,
        &root,
        json!({ "thread_id": THREAD_EVENTS, "after_ordinal": 8 }),
    )
    .await
    .expect("last page");
    assert_eq!(ordinals(&rest), [9, 10]);
    assert_eq!(rest["next_after_ordinal"], Value::Null);
    shutdown(daemon);
}

#[tokio::test]
async fn token_budget_bounds_every_page_and_still_makes_progress() {
    let dir = TestDir::new("cross-read-tokens");
    let daemon = open_seeded(&dir, clock());
    let long = "lorem ipsum dolor sit amet ".repeat(400);
    seed_items(
        &daemon,
        THREAD_EVENTS,
        vec![long.clone(), long.clone(), long],
    )
    .await;
    let root = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;
    for max_tokens in [2_000_u64, 120, 1] {
        let mut after = 0;
        let mut seen = Vec::new();
        loop {
            let page = read(
                &daemon,
                &root,
                json!({ "thread_id": THREAD_EVENTS, "after_ordinal": after, "max_tokens": max_tokens }),
            )
            .await
            .expect("page");
            let items = page["items"].to_string();
            let envelope_fits = max_tokens >= 120;
            assert!(
                !envelope_fits || estimate_tokens(&items) as u64 <= max_tokens,
                "{max_tokens}: {items}"
            );
            let got = ordinals(&page);
            assert!(!got.is_empty(), "every page makes progress");
            seen.extend(got);
            match page["next_after_ordinal"].as_u64() {
                Some(next) => after = next,
                None => break,
            }
        }
        assert_eq!(seen, [1, 2, 3], "{max_tokens}");
    }
    shutdown(daemon);
}

#[tokio::test]
async fn agent_bearers_in_the_transcript_are_redacted() {
    let dir = TestDir::new("cross-read-redact");
    let daemon = open_seeded(&dir, clock());
    let secret = "akort-agent:tok-leak:0123456789abcdef0123456789abcdef";
    seed_items(
        &daemon,
        THREAD_EVENTS,
        vec![format!("export TOKEN={secret} and go")],
    )
    .await;
    let root = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;
    let page = read(&daemon, &root, json!({ "thread_id": THREAD_EVENTS }))
        .await
        .expect("page");
    let rendered = page.to_string();
    assert!(!rendered.contains("0123456789abcdef"), "{rendered}");
    assert!(rendered.contains("[redacted]"), "{rendered}");
    shutdown(daemon);
}
