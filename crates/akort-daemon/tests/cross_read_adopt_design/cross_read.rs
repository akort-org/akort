// SPDX-License-Identifier: AGPL-3.0-only

use akort_daemon::authz::cross_read::{
    MIN_TRANSCRIPT_READ_TOKENS, TranscriptTarget, read_transcript, read_transcript_page,
};
use akort_daemon::fixture::ids;
use akort_daemon::mcp::preamble::estimate_tokens;
use akort_daemon::mcp::tools::dispatch_builtin_tool;
use akort_daemon::storage::{ThreadReadGrant, insert_thread_read_grant};
use akort_daemon::{Actor, AkortDaemon, v1};
use serde_json::{Value, json};

use super::common::*;

const SR_ROOT: &str = "agent-sr-root";
const AI_ROOT: &str = "agent-ai-root";
const THREAD_EVENTS: &str = "thread-events";
const AGENT: v1::ThreadReadGranteeKind = v1::ThreadReadGranteeKind::Agent;
const PRINCIPAL: v1::ThreadReadGranteeKind = v1::ThreadReadGranteeKind::Principal;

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

/// Raw seeding only for rows the public command can never produce, such as a non-canonical mission binding.
async fn raw_grant(daemon: &AkortDaemon, id: &str, grantee: &str, thread: &str, mission: &str) {
    let row = ThreadReadGrant {
        grant_id: id.to_owned(),
        grantor_principal: "owner".to_owned(),
        grantee_kind: "agent".to_owned(),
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

fn create_request(
    kind: v1::ThreadReadGranteeKind,
    grantee: &str,
    thread: &str,
) -> v1::CreateThreadReadGrantRequest {
    v1::CreateThreadReadGrantRequest {
        meta: meta(local(), 0),
        thread_id: thread.to_owned(),
        grantee_id: grantee.to_owned(),
        grantee_kind: Some(kind as i32),
    }
}

/// Sends `meta` with `actor`'s own device, so a refusal comes from grant authorization, not a device mismatch.
fn as_caller(meta: &mut Option<v1::CommandMeta>, actor: &Actor) {
    if let Some(meta) = meta.as_mut() {
        meta.device_id = actor.device.clone();
    }
}

async fn create(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::CreateThreadReadGrantRequest,
) -> Result<v1::Receipt, tonic::Status> {
    let mut request = request.clone();
    as_caller(&mut request.meta, actor);
    daemon.submit(actor, request).await
}

async fn grant(
    daemon: &AkortDaemon,
    kind: v1::ThreadReadGranteeKind,
    grantee: &str,
    thread: &str,
) -> String {
    let receipt = create(daemon, &owner(), &create_request(kind, grantee, thread))
        .await
        .expect("create grant");
    assert_accepted(&receipt);
    receipt.result.expect("grant ref").id
}

async fn try_revoke(
    daemon: &AkortDaemon,
    actor: &Actor,
    id: &str,
) -> Result<v1::Receipt, tonic::Status> {
    let mut request = v1::RevokeThreadReadGrantRequest {
        meta: meta(local(), 0),
        grant_id: id.to_owned(),
    };
    as_caller(&mut request.meta, actor);
    daemon.submit(actor, request).await
}

async fn revoke(daemon: &AkortDaemon, id: &str) {
    assert_accepted(&try_revoke(daemon, &owner(), id).await.expect("revoke"));
}

/// Owner-only refusal from command authorization; a device or validation error fails this.
fn assert_denied(result: Result<v1::Receipt, tonic::Status>, what: &str) {
    match result {
        Err(status) => {
            assert_eq!(
                status.code(),
                tonic::Code::PermissionDenied,
                "{what}: {status:?}"
            );
            assert!(
                !status.message().contains("device"),
                "{what} failed on the device, not grant authorization: {status:?}"
            );
        }
        Ok(receipt) => assert_rejected(&receipt, v1::IssueCode::PermissionDenied),
    }
}

async fn narrow_role(daemon: &AkortDaemon, role_key: &str, allowed: Vec<String>) {
    let config = akort_daemon::harness::RoleConfigOverride {
        allowed_builtin_tools: Some(allowed),
        ..Default::default()
    };
    let bytes = serde_json::to_vec(&config).expect("config json");
    let staged = daemon
        .submit(
            &owner(),
            v1::StageBatchRequest {
                meta: meta(entity(role_key), 0),
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::Config as i32),
                ordinal: 0,
                digest: akort_daemon::staging::digest(&bytes),
                chunk: bytes,
                final_chunk: true,
            },
        )
        .await
        .expect("stage config")
        .result
        .expect("staged ref");
    let receipt = daemon
        .submit(
            &owner(),
            v1::UpdateRoleRequest {
                meta: meta(entity(role_key), 0),
                config_ref: Some(staged),
            },
        )
        .await
        .expect("update role");
    assert_accepted(&receipt);
}

/// Calls the authorized read directly, as an MCP call admitted just before the role changed would.
async fn read_after_admission(
    daemon: &AkortDaemon,
    actor: &Actor,
    thread: &str,
) -> Result<Value, tonic::Status> {
    read_transcript(
        daemon,
        actor,
        TranscriptTarget::Thread(thread.to_owned()),
        v1::TranscriptReadBounds::default(),
    )
    .await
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

    let other_grantee = grant(&daemon, AGENT, AI_ROOT, ids::THREAD_MAP_VIEW).await;
    let other = read(&daemon, &reader, target.clone())
        .await
        .expect_err("other grantee");
    assert_eq!(other, ungranted);

    raw_grant(
        &daemon,
        "g-wrong-mission",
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

    let live = grant(&daemon, AGENT, SR_ROOT, ids::THREAD_MAP_VIEW).await;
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

    revoke(&daemon, &live).await;
    let revoked = read(&daemon, &reader, target.clone())
        .await
        .expect_err("revoked");
    assert_eq!(revoked, ungranted);

    grant(&daemon, PRINCIPAL, SR_ROOT, ids::THREAD_MAP_VIEW).await;
    read(&daemon, &reader, target)
        .await
        .expect("principal grant");
    revoke(&daemon, &other_grantee).await;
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
    for max_tokens in [2_000_u64, 512, u64::from(MIN_TRANSCRIPT_READ_TOKENS)] {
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
            let served = serde_json::to_string(&page).expect("serialized page");
            assert!(
                estimate_tokens(&served) as u64 <= max_tokens,
                "{max_tokens}: {served}"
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

#[tokio::test]
async fn a_capability_revoked_after_admission_denies_the_read() {
    let dir = TestDir::new("cross-read-revoked-cap");
    let daemon = open_seeded(&dir, clock());
    seed_items(&daemon, THREAD_EVENTS, vec!["event".to_owned()]).await;
    let reader = agent_actor(&daemon, "tok-sr", SR_ROOT, "coordinator").await;
    let root = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;
    grant(&daemon, AGENT, SR_ROOT, ids::THREAD_MAP_VIEW).await;
    let reads = [
        (&reader, ids::THREAD_MAP_VIEW),
        (&root, THREAD_EVENTS),
        (&root, ids::THREAD_COORDINATOR),
    ];
    for (actor, thread) in reads {
        read_after_admission(&daemon, actor, thread)
            .await
            .unwrap_or_else(|error| panic!("{thread} readable before narrowing: {error:?}"));
    }
    narrow_role(&daemon, "coordinator", Vec::new()).await;
    for (actor, thread) in reads {
        let error = read_after_admission(&daemon, actor, thread)
            .await
            .expect_err("subtree_read was removed");
        assert_eq!(error.code(), tonic::Code::PermissionDenied, "{thread}");
    }
    shutdown(daemon);
}

#[tokio::test]
async fn bearers_split_across_rows_are_redacted_on_every_page() {
    let dir = TestDir::new("cross-read-redact-split");
    let daemon = open_seeded(&dir, clock());
    seed_items(
        &daemon,
        THREAD_EVENTS,
        vec![
            "export TOKEN=akort-agent:tok-leak:0123456789ab".to_owned(),
            "cdef0123456789abcdef and go".to_owned(),
            "then akort-ag".to_owned(),
            "ent:tok-two:fedcba9876543210fedcba9876543210 done".to_owned(),
        ],
    )
    .await;
    let root = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;
    let fragments = [
        "tok-leak",
        "0123456789ab",
        "cdef0123",
        "akort-ag",
        "ent:tok",
        "tok-two",
        "fedcba98",
    ];
    let mut pages = vec![
        read(&daemon, &root, json!({ "thread_id": THREAD_EVENTS }))
            .await
            .expect("whole thread"),
    ];
    for after in 0..4 {
        pages.push(
            read(
                &daemon,
                &root,
                json!({ "thread_id": THREAD_EVENTS, "after_ordinal": after, "max_items": 1 }),
            )
            .await
            .expect("one-row page"),
        );
    }
    pages.push(
        read(
            &daemon,
            &root,
            json!({ "thread_id": THREAD_EVENTS, "tail": 1 }),
        )
        .await
        .expect("tail page"),
    );
    for page in pages {
        let texts: Vec<&str> = page["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item["text"].as_str().expect("text"))
            .collect();
        let joined = texts.concat();
        for fragment in fragments {
            assert!(!joined.contains(fragment), "{fragment} leaked: {texts:?}");
        }
        assert!(joined.contains("[redacted]"), "{texts:?}");
    }
    shutdown(daemon);
}

#[tokio::test]
async fn budgets_below_the_minimum_are_rejected() {
    let dir = TestDir::new("cross-read-min-budget");
    let daemon = open_seeded(&dir, clock());
    let root = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;
    for max_tokens in [0, 1, MIN_TRANSCRIPT_READ_TOKENS - 1] {
        let call = json!({ "action": "read_transcript", "thread_id": THREAD_EVENTS, "max_tokens": max_tokens });
        let error = dispatch_builtin_tool(&daemon, &root, "akort.subtree_read", call)
            .await
            .expect_err("below the minimum budget");
        assert_eq!(error.code(), "INVALID_ARGUMENT", "{max_tokens}: {error:?}");
    }
    read(
        &daemon,
        &root,
        json!({ "thread_id": THREAD_EVENTS, "max_tokens": MIN_TRANSCRIPT_READ_TOKENS }),
    )
    .await
    .expect("the minimum itself is served");
    shutdown(daemon);
}

#[tokio::test]
async fn owner_creates_and_revokes_grants_through_the_command_path() {
    let dir = TestDir::new("cross-read-grant-commands");
    let daemon = open_seeded(&dir, clock());
    let reader = agent_actor(&daemon, "tok-sr", SR_ROOT, "coordinator").await;
    let target = json!({ "agent_id": ids::AGENT_MAP_VIEW });
    read(&daemon, &reader, target.clone())
        .await
        .expect_err("no grant yet");

    let request = create_request(AGENT, SR_ROOT, ids::THREAD_MAP_VIEW);
    assert_denied(create(&daemon, &reader, &request).await, "agent create");
    read(&daemon, &reader, target.clone())
        .await
        .expect_err("a refused create grants nothing");
    let created = create(&daemon, &owner(), &request).await.expect("create");
    assert_accepted(&created);
    let replay = create(&daemon, &owner(), &request).await.expect("replay");
    assert_eq!(
        replay.result, created.result,
        "create is idempotent per request"
    );
    let grant_id = created.result.expect("grant ref").id;
    let other_request = create(
        &daemon,
        &owner(),
        &create_request(AGENT, SR_ROOT, ids::THREAD_MAP_VIEW),
    )
    .await
    .expect("same binding");
    assert_eq!(
        other_request.result.expect("ref").id,
        grant_id,
        "one active grant per binding"
    );
    let mission = daemon.query_ledger({
        let grant_id = grant_id.clone();
        move |sql| {
            Ok(sql.query_row(
                "SELECT target_thread_id, target_mission_id FROM thread_read_grants WHERE grant_id = ?1",
                [grant_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?)
        }
    });
    assert_eq!(
        mission.await.expect("grant row"),
        (
            ids::THREAD_MAP_VIEW.to_owned(),
            ids::MISSION_LIVE.to_owned()
        ),
        "bound to the canonical thread and mission"
    );

    read(&daemon, &reader, target.clone())
        .await
        .expect("granted");
    assert_denied(
        try_revoke(&daemon, &reader, &grant_id).await,
        "agent revoke",
    );
    read(&daemon, &reader, target.clone())
        .await
        .expect("a refused revoke leaves the grant active");
    revoke(&daemon, &grant_id).await;
    read(&daemon, &reader, target.clone())
        .await
        .expect_err("revoked");
    revoke(&daemon, &grant_id).await;
    read(&daemon, &reader, target)
        .await
        .expect_err("revocation is final");

    let unknown_thread = create(
        &daemon,
        &owner(),
        &create_request(AGENT, SR_ROOT, "thread-does-not-exist"),
    )
    .await
    .expect("receipt");
    assert_rejected(&unknown_thread, v1::IssueCode::NotFound);
    let unknown_grant = try_revoke(&daemon, &owner(), "trg-does-not-exist")
        .await
        .expect("receipt");
    assert_rejected(&unknown_grant, v1::IssueCode::NotFound);
    shutdown(daemon);
}

async fn seed_raw_items(daemon: &AkortDaemon, thread: &str, items: Vec<v1::TranscriptItem>) {
    let thread = thread.to_owned();
    daemon
        .host(move |tx| {
            for (index, mut item) in items.into_iter().enumerate() {
                let ordinal = index as u64 + 1;
                let id = format!("{thread}-raw-{ordinal:04}");
                item.r#ref = Some(tx.make_ref("transcript", &id, 1));
                item.thread_id = thread.clone();
                item.ordinal = ordinal;
                tx.put(item);
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("raw items");
}

#[tokio::test]
async fn independent_text_is_preserved_during_cross_row_redaction() {
    use v1::transcript_item::Body;
    let dir = TestDir::new("cross-read-f299");
    let daemon = open_seeded(&dir, clock());
    let text_item = |turn: &str, author: &str, text: &str| v1::TranscriptItem {
        turn_id: turn.to_owned(),
        body: Some(Body::Text(v1::TextSegment {
            author_id: author.to_owned(),
            text: text.to_owned(),
            ..Default::default()
        })),
        ..Default::default()
    };
    seed_raw_items(
        &daemon,
        THREAD_EVENTS,
        vec![
            text_item(
                "turn-1",
                "agent-events",
                "prefix akort-agent:tok-1:0123456789abcdef0123456789abcdef",
            ),
            v1::TranscriptItem {
                turn_id: "turn-1".to_owned(),
                body: Some(Body::Tool(v1::ToolSummary {
                    tool_key: "bash".to_owned(),
                    summary: "cargo-test-ok".to_owned(),
                    ..Default::default()
                })),
                ..Default::default()
            },
            v1::TranscriptItem {
                turn_id: "turn-1".to_owned(),
                body: Some(Body::Marker(v1::MarkerNotice {
                    marker_id: "m1".to_owned(),
                    label: "checkpoint-alpha".to_owned(),
                })),
                ..Default::default()
            },
            text_item(
                "turn-1",
                "agent-events",
                "leak akort-agent:tok-2:abcdef0123456789abcdef0123456789",
            ),
            v1::TranscriptItem {
                turn_id: "turn-1".to_owned(),
                body: Some(Body::Evidence(v1::Ref {
                    id: "ev-1".to_owned(),
                    ..Default::default()
                })),
                ..Default::default()
            },
            text_item("turn-1", "agent-events", "independent-after-evidence"),
            text_item(
                "turn-1",
                "agent-events",
                "end akort-agent:tok-3:11223344556677881122334455667788",
            ),
            text_item("turn-2", "agent-events", "new-turn-text"),
            text_item(
                "turn-2",
                "agent-events",
                "end akort-agent:tok-4:88776655443322118877665544332211",
            ),
            text_item("turn-2", "owner", "different-author-text"),
        ],
    )
    .await;

    let root = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;
    let whole = read(&daemon, &root, json!({ "thread_id": THREAD_EVENTS }))
        .await
        .expect("whole thread");
    let whole_items = whole["items"].as_array().expect("items");
    assert_eq!(whole_items.len(), 10);

    let mut single_items = Vec::new();
    for after in 0..10 {
        let page = read(
            &daemon,
            &root,
            json!({ "thread_id": THREAD_EVENTS, "after_ordinal": after, "max_items": 1 }),
        )
        .await
        .expect("single-row page");
        single_items.push(page["items"][0].clone());
    }

    for (label, items) in [
        ("whole", whole_items.as_slice()),
        ("single", single_items.as_slice()),
    ] {
        let rendered = Value::Array(items.to_vec()).to_string();
        for secret in [
            "tok-1",
            "tok-2",
            "tok-3",
            "tok-4",
            "0123456789abcdef",
            "abcdef0123456789",
        ] {
            assert!(
                !rendered.contains(secret),
                "{label}: leaked {secret}: {rendered}"
            );
        }
        assert_eq!(items[0]["text"], "prefix [redacted]", "{label}");
        assert_eq!(
            items[1]["text"], "cargo-test-ok",
            "{label}: tool summary intact"
        );
        assert_eq!(
            items[2]["text"], "checkpoint-alpha",
            "{label}: marker label intact"
        );
        assert_eq!(items[3]["text"], "leak [redacted]", "{label}");
        assert_eq!(
            items[5]["text"], "independent-after-evidence",
            "{label}: post-evidence text intact"
        );
        assert_eq!(items[6]["text"], "end [redacted]", "{label}");
        assert_eq!(
            items[7]["text"], "new-turn-text",
            "{label}: new turn text intact"
        );
        assert_eq!(items[8]["text"], "end [redacted]", "{label}");
        assert_eq!(
            items[9]["text"], "different-author-text",
            "{label}: different author text intact"
        );
    }
    shutdown(daemon);
}

#[tokio::test]
async fn empty_rows_around_page_do_not_break_or_bridge_redaction() {
    use v1::transcript_item::Body;
    let dir = TestDir::new("cross-read-f314");
    let daemon = open_seeded(&dir, clock());
    let mut rows = Vec::with_capacity(1_003);
    for i in 0..500 {
        rows.push(v1::TranscriptItem {
            turn_id: "turn-x".to_owned(),
            body: Some(Body::Evidence(v1::Ref {
                id: format!("ev-before-{i}"),
                ..Default::default()
            })),
            ..Default::default()
        });
    }
    let text_row = |text: &str| v1::TranscriptItem {
        turn_id: "turn-x".to_owned(),
        body: Some(Body::Text(v1::TextSegment {
            author_id: "agent-events".to_owned(),
            text: text.to_owned(),
            ..Default::default()
        })),
        ..Default::default()
    };
    rows.push(text_row("lead akort-agent:tok-split:0123"));
    rows.push(text_row(""));
    rows.push(text_row("456789abcdef tail"));
    for i in 0..500 {
        rows.push(v1::TranscriptItem {
            turn_id: "turn-x".to_owned(),
            body: Some(Body::Evidence(v1::Ref {
                id: format!("ev-after-{i}"),
                ..Default::default()
            })),
            ..Default::default()
        });
    }
    seed_raw_items(&daemon, THREAD_EVENTS, rows).await;

    let root = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;
    let page = read(
        &daemon,
        &root,
        json!({ "thread_id": THREAD_EVENTS, "after_ordinal": 500, "max_items": 3 }),
    )
    .await
    .expect("middle page");
    let items = page["items"].as_array().expect("items");
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["text"], "lead [redacted]");
    assert_eq!(items[1]["text"], "");
    assert_eq!(items[2]["text"], "[redacted] tail");
    let single_tail = read(
        &daemon,
        &root,
        json!({ "thread_id": THREAD_EVENTS, "after_ordinal": 502, "max_items": 1 }),
    )
    .await
    .expect("tail half");
    assert_eq!(single_tail["items"][0]["text"], "[redacted] tail");
    shutdown(daemon);
}

#[tokio::test]
async fn empty_row_from_different_speaker_does_not_bridge_across_single_row_pages() {
    use v1::transcript_item::Body;
    let dir = TestDir::new("cross-read-f438-empty-speaker");
    let daemon = open_seeded(&dir, clock());
    let text_row = |author: &str, text: &str| v1::TranscriptItem {
        turn_id: "turn-1".to_owned(),
        body: Some(Body::Text(v1::TextSegment {
            author_id: author.to_owned(),
            text: text.to_owned(),
            ..Default::default()
        })),
        ..Default::default()
    };
    seed_raw_items(
        &daemon,
        THREAD_EVENTS,
        vec![
            text_row("agent-events", "token akort-agent:tok-sep:0123"),
            text_row("other-speaker", ""),
            text_row("agent-events", "independent-text"),
        ],
    )
    .await;

    let root = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;
    let whole = read(&daemon, &root, json!({ "thread_id": THREAD_EVENTS }))
        .await
        .expect("whole page");
    assert_eq!(whole["items"][0]["text"], "token [redacted]");
    assert_eq!(whole["items"][1]["text"], "");
    assert_eq!(whole["items"][2]["text"], "independent-text");

    let single = read(
        &daemon,
        &root,
        json!({ "thread_id": THREAD_EVENTS, "after_ordinal": 2, "max_items": 1 }),
    )
    .await
    .expect("1-row page at ordinal 3");
    assert_eq!(single["items"][0]["text"], "independent-text");
    shutdown(daemon);
}

#[tokio::test]
async fn bounded_pagination_and_direct_service_bounds_enforcement() {
    use akort_proto::{MAX_TRANSCRIPT_READ_ITEMS, MAX_TRANSCRIPT_READ_TOKENS};
    use v1::transcript_read_bounds::Start;
    let dir = TestDir::new("cross-read-f230-f235");
    let daemon = open_seeded(&dir, clock());
    seed_items(
        &daemon,
        THREAD_EVENTS,
        (1..=200).map(|n| format!("row {n}")).collect(),
    )
    .await;
    let root = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;

    let first = read(
        &daemon,
        &root,
        json!({ "thread_id": THREAD_EVENTS, "max_items": 5 }),
    )
    .await
    .expect("first page");
    assert_eq!(ordinals(&first), [1, 2, 3, 4, 5]);
    assert_eq!(first["next_after_ordinal"], 5);

    let mid = read(
        &daemon,
        &root,
        json!({ "thread_id": THREAD_EVENTS, "after_ordinal": 100, "max_items": 5 }),
    )
    .await
    .expect("middle page");
    assert_eq!(ordinals(&mid), [101, 102, 103, 104, 105]);
    assert_eq!(mid["next_after_ordinal"], 105);

    let capped_tail = read(
        &daemon,
        &root,
        json!({ "thread_id": THREAD_EVENTS, "tail": 10, "max_items": 4 }),
    )
    .await
    .expect("tail with smaller max_items");
    assert_eq!(ordinals(&capped_tail), [191, 192, 193, 194]);
    assert_eq!(capped_tail["next_after_ordinal"], 194);

    let tail = read(
        &daemon,
        &root,
        json!({ "thread_id": THREAD_EVENTS, "tail": 5 }),
    )
    .await
    .expect("tail page");
    assert_eq!(ordinals(&tail), [196, 197, 198, 199, 200]);
    assert_eq!(tail["next_after_ordinal"], Value::Null);

    // F235: direct service fn `read_transcript` must enforce bounds itself (not only MCP).
    let invalid_bounds = [
        v1::TranscriptReadBounds {
            max_items: Some(0),
            ..Default::default()
        },
        v1::TranscriptReadBounds {
            max_items: Some(MAX_TRANSCRIPT_READ_ITEMS + 1),
            ..Default::default()
        },
        v1::TranscriptReadBounds {
            max_tokens: Some(MIN_TRANSCRIPT_READ_TOKENS - 1),
            ..Default::default()
        },
        v1::TranscriptReadBounds {
            max_tokens: Some(MAX_TRANSCRIPT_READ_TOKENS + 1),
            ..Default::default()
        },
        v1::TranscriptReadBounds {
            start: Some(Start::Tail(0)),
            ..Default::default()
        },
    ];
    for bounds in invalid_bounds {
        let err = read_transcript(
            &daemon,
            &root,
            TranscriptTarget::Thread(THREAD_EVENTS.to_owned()),
            bounds,
        )
        .await
        .expect_err("direct service call must reject invalid bounds");
        assert_eq!(
            err.code(),
            tonic::Code::InvalidArgument,
            "{bounds:?}: {err:?}"
        );
    }
    shutdown(daemon);
}

#[tokio::test]
async fn same_mission_and_cross_mission_denials_match_unknown_target() {
    let dir = TestDir::new("cross-read-f241");
    let daemon = open_seeded(&dir, clock());
    let client = agent_actor(&daemon, "tok-client", ids::AGENT_CLIENT, "lead").await;
    let unknown_agent = read(
        &daemon,
        &client,
        json!({ "agent_id": "agent-does-not-exist" }),
    )
    .await
    .expect_err("unknown agent");
    for target in [
        json!({ "thread_id": "thread-does-not-exist" }),
        json!({ "agent_id": ids::AGENT_EVENTS }),
        json!({ "thread_id": THREAD_EVENTS }),
        json!({ "agent_id": SR_ROOT }),
    ] {
        let err = read(&daemon, &client, target.clone())
            .await
            .expect_err("denied");
        assert_eq!(err, unknown_agent, "{target}");
    }
    shutdown(daemon);
}

#[tokio::test]
async fn list_thread_read_grants_scopes_by_actor_and_paginates() {
    let dir = TestDir::new("cross-read-list-grants");
    let daemon = open_seeded(&dir, clock());
    let sr = agent_actor(&daemon, "tok-sr", SR_ROOT, "coordinator").await;
    let ai = agent_actor(&daemon, "tok-ai", AI_ROOT, "coordinator").await;

    let g1 = grant(&daemon, AGENT, SR_ROOT, ids::THREAD_MAP_VIEW).await;
    let g2 = grant(&daemon, PRINCIPAL, SR_ROOT, ids::THREAD_COORDINATOR).await;
    revoke(&daemon, &g2).await;
    let g3 = grant(&daemon, AGENT, AI_ROOT, ids::THREAD_MAP_VIEW).await;

    let all = daemon
        .read_thread_read_grants(&owner(), v1::ListThreadReadGrantsRequest { window: None })
        .await
        .expect("owner lists all grants");
    assert!(all.at.is_some(), "cursor attached");
    assert_eq!(all.page.as_ref().and_then(|p| p.total_count_hint), Some(3));
    let ids_all: Vec<&str> = all
        .rows
        .iter()
        .map(|row| row.r#ref.as_ref().expect("ref").id.as_str())
        .collect();
    let mut expected_all = vec![g1.as_str(), g2.as_str(), g3.as_str()];
    expected_all.sort();
    assert_eq!(ids_all, expected_all);

    let g1_row = all
        .rows
        .iter()
        .find(|row| row.r#ref.as_ref().expect("ref").id == g1)
        .expect("g1");
    assert_eq!(
        g1_row.r#ref.as_ref().expect("ref").kind,
        "thread_read_grants"
    );
    assert_eq!(g1_row.r#ref.as_ref().expect("ref").revision, 1);
    assert_eq!(g1_row.thread_id, ids::THREAD_MAP_VIEW);
    assert_eq!(g1_row.grantee_id, SR_ROOT);
    assert_eq!(g1_row.grantee_kind, Some(AGENT as i32));
    assert_eq!(g1_row.mission_id, ids::MISSION_LIVE);
    assert_eq!(g1_row.granted_by, "owner");
    assert!(g1_row.created_at.is_some());
    assert!(g1_row.revoked_at.is_none());
    assert!(g1_row.revoked_by.is_none());

    let g2_row = all
        .rows
        .iter()
        .find(|row| row.r#ref.as_ref().expect("ref").id == g2)
        .expect("g2");
    assert_eq!(g2_row.r#ref.as_ref().expect("ref").revision, 2);
    assert_eq!(g2_row.grantee_kind, Some(PRINCIPAL as i32));
    assert!(g2_row.revoked_at.is_some());
    assert_eq!(g2_row.revoked_by.as_deref(), Some("owner"));

    let sr_list = daemon
        .read_thread_read_grants(&sr, v1::ListThreadReadGrantsRequest { window: None })
        .await
        .expect("sr lists only its own grants");
    let sr_ids: Vec<&str> = sr_list
        .rows
        .iter()
        .map(|row| row.r#ref.as_ref().expect("ref").id.as_str())
        .collect();
    let mut expected_sr = vec![g1.as_str(), g2.as_str()];
    expected_sr.sort();
    assert_eq!(
        sr_ids, expected_sr,
        "agent sees both agent and principal grants naming it"
    );

    let ai_list = daemon
        .read_thread_read_grants(&ai, v1::ListThreadReadGrantsRequest { window: None })
        .await
        .expect("ai lists only its own grants");
    let ai_ids: Vec<&str> = ai_list
        .rows
        .iter()
        .map(|row| row.r#ref.as_ref().expect("ref").id.as_str())
        .collect();
    assert_eq!(ai_ids, vec![g3.as_str()]);

    let by_thread = daemon
        .read_thread_read_grants(
            &owner(),
            v1::ListThreadReadGrantsRequest {
                window: Some(v1::Window {
                    target: Some(v1::Target {
                        entity_id: Some(ids::THREAD_MAP_VIEW.to_owned()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("owner filters by thread");
    let mut expected_map = vec![g1.as_str(), g3.as_str()];
    expected_map.sort();
    let map_ids: Vec<&str> = by_thread
        .rows
        .iter()
        .map(|row| row.r#ref.as_ref().expect("ref").id.as_str())
        .collect();
    assert_eq!(map_ids, expected_map);

    let p1 = daemon
        .read_thread_read_grants(
            &owner(),
            v1::ListThreadReadGrantsRequest {
                window: Some(v1::Window {
                    page: Some(v1::PageRequest {
                        page_size: 2,
                        page_token: String::new(),
                    }),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("page 1");
    assert_eq!(p1.rows.len(), 2);
    let p1_info = p1.page.as_ref().expect("page info");
    assert!(p1_info.has_more);
    assert!(!p1_info.next_page_token.is_empty());

    let p2 = daemon
        .read_thread_read_grants(
            &owner(),
            v1::ListThreadReadGrantsRequest {
                window: Some(v1::Window {
                    page: Some(v1::PageRequest {
                        page_size: 2,
                        page_token: p1_info.next_page_token.clone(),
                    }),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("page 2");
    assert_eq!(p2.rows.len(), 1);
    assert!(!p2.page.as_ref().expect("page info").has_more);
    let combined: Vec<&str> = p1
        .rows
        .iter()
        .chain(p2.rows.iter())
        .map(|row| row.r#ref.as_ref().expect("ref").id.as_str())
        .collect();
    assert_eq!(combined, expected_all);

    // F439: an agent filtering its own grants on a foreign thread via `window.target.thread_id`
    // succeeds and still sees ONLY grants naming it (never AI_ROOT's grant on the same thread).
    let sr_foreign_thread = daemon
        .read_thread_read_grants(
            &sr,
            v1::ListThreadReadGrantsRequest {
                window: Some(v1::Window {
                    target: Some(v1::Target {
                        thread_id: Some(ids::THREAD_MAP_VIEW.to_owned()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("agent lists its own grants by window.target.thread_id");
    let sr_foreign_ids: Vec<&str> = sr_foreign_thread
        .rows
        .iter()
        .map(|row| row.r#ref.as_ref().expect("ref").id.as_str())
        .collect();
    assert_eq!(sr_foreign_ids, vec![g1.as_str()]);
    shutdown(daemon);
}

#[tokio::test]
async fn writer_backed_resumed_attempt_and_system_notices_redact_accurately() {
    use akort_daemon::harness::pool::TurnAttempt;
    use akort_daemon::harness::transcript::{
        Cursor as TranscriptCursor, Ordinals, Output, write_in_tx,
    };
    use v1::transcript_item::Body;

    let dir = TestDir::new("cross-read-f438-writer");
    let daemon = open_seeded(&dir, clock());
    let attempt = TurnAttempt {
        turn_id: "turn-writer-1".into(),
        intent_key: "att-live-1".into(),
        turn_generation: 1,
    };
    daemon
        .host(move |tx| {
            let mut ordinals = Ordinals::default();
            let (cursor, _) = write_in_tx(
                tx,
                &mut ordinals,
                ids::AGENT_EVENTS,
                &attempt,
                TranscriptCursor::default(),
                &[Output::Text(
                    "export TOKEN=akort-agent:tok-writer:012345".into(),
                )],
            )
            .expect("tick 1");
            // Two consecutive system notices land between ticks (closing the open segment).
            let next_ord = tx
                .rows::<v1::TranscriptItem>()
                .values()
                .filter(|r| r.thread_id == THREAD_EVENTS)
                .map(|r| r.ordinal)
                .max()
                .unwrap_or(0)
                + 1;
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "transcript-sys-1", 1)),
                thread_id: THREAD_EVENTS.into(),
                turn_id: String::new(),
                ordinal: next_ord,
                body: Some(Body::Text(v1::TextSegment {
                    author_id: "system".into(),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32),
                    text: "wake akort-agent:tok-sys:aaaa1111".into(),
                    ..Default::default()
                })),
                ..Default::default()
            });
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "transcript-sys-2", 1)),
                thread_id: THREAD_EVENTS.into(),
                turn_id: String::new(),
                ordinal: next_ord + 1,
                body: Some(Body::Text(v1::TextSegment {
                    author_id: "system".into(),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32),
                    text: "second-system-notice-intact".into(),
                    ..Default::default()
                })),
                ..Default::default()
            });
            // Tick 2 resumes the same attempt with a fresh Ordinals scan (as each tick does) so
            // the intervening system notices close tick 1's segment and tick 2 opens a new segment
            // for the bearer tail, then emits a tool and post-tool text.
            let mut ordinals_tick2 = Ordinals::default();
            let _ = write_in_tx(
                tx,
                &mut ordinals_tick2,
                ids::AGENT_EVENTS,
                &attempt,
                cursor,
                &[
                    Output::Text("6789abcdef resumed-tail".into()),
                    Output::Tool {
                        key: "cargo".into(),
                        summary: "cargo-test-summary".into(),
                    },
                    Output::Text("after-tool-intact".into()),
                ],
            )
            .expect("tick 2");
            Ok(())
        })
        .await
        .expect("host")
        .expect("seeded");

    let root = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;
    let whole = read(&daemon, &root, json!({ "thread_id": THREAD_EVENTS }))
        .await
        .expect("full page");
    let items = whole["items"].as_array().expect("items");
    assert_eq!(items.len(), 6);
    assert_eq!(items[0]["text"], "export TOKEN=[redacted]");
    assert_eq!(items[1]["text"], "wake [redacted]");
    assert_eq!(items[2]["text"], "second-system-notice-intact");
    assert_eq!(items[3]["text"], "[redacted] resumed-tail");
    assert_eq!(items[4]["text"], "cargo-test-summary");
    assert_eq!(items[5]["text"], "after-tool-intact");

    // Verify 1-row pages match full-page redaction for every single row (resumed attempt + system notices).
    for (idx, expected_item) in items.iter().enumerate() {
        let ordinal = expected_item["ordinal"].as_u64().expect("ordinal");
        let single = read(
            &daemon,
            &root,
            json!({ "thread_id": THREAD_EVENTS, "after_ordinal": ordinal - 1, "max_items": 1 }),
        )
        .await
        .expect("1-row page");
        assert_eq!(
            single["items"][0]["text"], expected_item["text"],
            "1-row page diverged at index {idx}"
        );
    }

    // F441: verify `read_transcript_page` returns typed redacted `v1::TranscriptItem` rows + coherent cursor.
    let typed = read_transcript_page(
        &daemon,
        &root,
        TranscriptTarget::Thread(THREAD_EVENTS.to_owned()),
        v1::TranscriptReadBounds {
            start: None,
            max_items: Some(4),
            max_tokens: None,
        },
    )
    .await
    .expect("typed page");
    assert_eq!(typed.thread_id, THREAD_EVENTS);
    assert_eq!(typed.rows.len(), 4);
    assert_eq!(typed.next_after_ordinal, Some(typed.rows[3].ordinal));
    assert!(!typed.at.environment_id.is_empty());
    assert!(!typed.at.stream_epoch.is_empty());
    assert!(typed.at.cursor > 0);
    for row in &typed.rows {
        let r = row.r#ref.as_ref().expect("ref preserved");
        assert_eq!(r.kind, "transcript");
        assert!(!r.id.is_empty());
    }
    let Some(Body::Text(seg0)) = &typed.rows[0].body else {
        panic!("expected text body");
    };
    assert_eq!(seg0.text, "export TOKEN=[redacted]");
    let Some(Body::Text(seg3)) = &typed.rows[3].body else {
        panic!("expected text body");
    };
    assert_eq!(seg3.text, "[redacted] resumed-tail");
    shutdown(daemon);
}
