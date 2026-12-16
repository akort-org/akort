// SPDX-License-Identifier: AGPL-3.0-only

use akort_daemon::authz::cross_read::{
    MIN_TRANSCRIPT_READ_TOKENS, TranscriptTarget, read_transcript,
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
