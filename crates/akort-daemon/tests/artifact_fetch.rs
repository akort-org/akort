// SPDX-License-Identifier: AGPL-3.0-only
//! Integration tests for `ArtifactService.FetchArtifact` streaming (`artifacts::fetch_artifact`).

mod common;

use std::sync::Arc;

use akort_daemon::fixture::ids;
use akort_daemon::mcp::{McpTokenAuthority, MintTokenSpec};
#[cfg(unix)]
use akort_daemon::plan_engine::verify::MANIFEST_MEDIA_TYPE;
use akort_daemon::storage::Tx;
use akort_daemon::{Actor, AkortDaemon, v1};
use akort_proto::MAX_ARTIFACT_CHUNK_BYTES;
use sha2::{Digest, Sha256};
use tokio_stream::StreamExt;
use tonic::Code;

use crate::common::*;

const MAX_TEST_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn seeded(name: &str) -> (TestDir, Arc<AkortDaemon>) {
    let dir = TestDir::new(name);
    let daemon = open_seeded(&dir, clock());
    (dir, daemon)
}

async fn host<R: Send + 'static>(
    daemon: &AkortDaemon,
    f: impl FnOnce(&mut Tx) -> R + Send + 'static,
) -> R {
    daemon
        .host(move |tx| Ok(f(tx)))
        .await
        .expect("host")
        .expect("host decide")
}

async fn mint_agent(daemon: &AkortDaemon, agent_id: &str, role: &str, mission: &str) -> Actor {
    let pin = daemon.read(|s| s.get::<v1::Pin>(agent_id).map(|p| p.generation));
    let pin = match pin {
        Some(pin_gen) => pin_gen,
        None => {
            let aid = agent_id.to_owned();
            host(daemon, move |tx| {
                tx.put(v1::Pin {
                    agent_id: aid,
                    generation: 1,
                    ..Default::default()
                });
            })
            .await;
            1
        }
    };
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(mission)
            .expect("mission")
            .owner_epoch
    });
    let minted = McpTokenAuthority::new()
        .expect("authority")
        .mint_agent_token(
            daemon,
            MintTokenSpec {
                agent_id: agent_id.into(),
                role_key: role.into(),
                mission_id: mission.into(),
                owner_epoch,
                pin_generation: pin,
            },
        )
        .await
        .expect("mint token");
    Actor::agent(minted.token_id, agent_id, role, mission, owner_epoch, pin)
}

async fn put_chunked_artifact(
    daemon: &AkortDaemon,
    id: &str,
    author_id: &str,
    media_type: &str,
    digest: String,
    size_bytes: u64,
    chunks: Vec<(u64, Vec<u8>)>,
) {
    let id = id.to_owned();
    let author_id = author_id.to_owned();
    let media_type = media_type.to_owned();
    host(daemon, move |tx| {
        tx.put(v1::Artifact {
            r#ref: Some(tx.make_ref("artifacts", &id, 1)),
            source_revision: "rev-1".into(),
            digest,
            media_type,
            size_bytes,
            author_id,
        });
        for (ordinal, data) in chunks {
            let chunk_id = format!("{id}/{ordinal}");
            let chunk_digest = sha256_hex(&data);
            tx.put(v1::Chunk {
                r#ref: Some(tx.make_ref("chunks", &chunk_id, 1)),
                ordinal,
                data,
                digest: chunk_digest,
            });
        }
    })
    .await;
}

async fn collect_chunks(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: v1::FetchArtifactRequest,
) -> Result<Vec<v1::ArtifactChunk>, tonic::Status> {
    let mut stream = daemon.read_artifact(actor, &request).await?;
    let mut out = Vec::new();
    while let Some(item) = stream.next().await {
        out.push(item?);
    }
    Ok(out)
}

fn fetch_req(artifact_id: &str) -> v1::FetchArtifactRequest {
    v1::FetchArtifactRequest {
        target: Some(local()),
        artifact_id: artifact_id.into(),
        expected_sha256: String::new(),
        offset: 0,
    }
}

#[tokio::test]
async fn fetch_streams_projection_chunks_respecting_chunk_cap_and_offset() {
    let (_dir, daemon) = seeded("art-fetch-chunks");
    let total_len = MAX_ARTIFACT_CHUNK_BYTES * 2 + 137;
    let payload: Vec<u8> = (0..total_len).map(|i| (i % 251) as u8).collect();
    let digest = sha256_hex(&payload);

    // Store as one oversized chunk + a tail chunk to ensure FetchArtifact re-chunks to <= 256 KiB.
    let split = MAX_ARTIFACT_CHUNK_BYTES + 4096;
    put_chunked_artifact(
        &daemon,
        "art-large",
        ids::AGENT_EVENTS,
        "application/octet-stream",
        format!("sha256:{digest}"),
        payload.len() as u64,
        vec![
            (0, payload[..split].to_vec()),
            (1, payload[split..].to_vec()),
        ],
    )
    .await;

    let chunks = collect_chunks(&daemon, &owner(), fetch_req("art-large"))
        .await
        .expect("fetch full");
    assert_eq!(chunks.len(), 3);
    let mut reassembled = Vec::new();
    let mut expected_offset = 0u64;
    for (idx, chunk) in chunks.iter().enumerate() {
        assert!(chunk.data.len() <= MAX_ARTIFACT_CHUNK_BYTES);
        assert_eq!(chunk.offset, expected_offset);
        assert_eq!(chunk.total_bytes, payload.len() as u64);
        assert_eq!(chunk.sha256, digest);
        assert_eq!(chunk.final_chunk, idx + 1 == chunks.len());
        expected_offset += chunk.data.len() as u64;
        reassembled.extend_from_slice(&chunk.data);
    }
    assert_eq!(reassembled, payload);

    // Resume from an interior offset; total_bytes and sha256 still describe the whole artifact.
    let resume_offset = (MAX_ARTIFACT_CHUNK_BYTES + 100) as u64;
    let resumed = collect_chunks(
        &daemon,
        &owner(),
        v1::FetchArtifactRequest {
            offset: resume_offset,
            ..fetch_req("art-large")
        },
    )
    .await
    .expect("fetch resumed");
    assert_eq!(resumed.len(), 2);
    assert_eq!(resumed[0].offset, resume_offset);
    assert!(!resumed[0].final_chunk);
    assert!(resumed[1].final_chunk);
    let mut tail = Vec::new();
    for chunk in &resumed {
        assert!(chunk.data.len() <= MAX_ARTIFACT_CHUNK_BYTES);
        assert_eq!(chunk.total_bytes, payload.len() as u64);
        assert_eq!(chunk.sha256, digest);
        tail.extend_from_slice(&chunk.data);
    }
    assert_eq!(tail, payload[resume_offset as usize..]);

    // Offset exactly at EOF yields a single empty final chunk.
    let eof = collect_chunks(
        &daemon,
        &owner(),
        v1::FetchArtifactRequest {
            offset: payload.len() as u64,
            ..fetch_req("art-large")
        },
    )
    .await
    .expect("fetch eof");
    assert_eq!(eof.len(), 1);
    assert_eq!(eof[0].offset, payload.len() as u64);
    assert!(eof[0].data.is_empty());
    assert!(eof[0].final_chunk);
    assert_eq!(eof[0].total_bytes, payload.len() as u64);
    assert_eq!(eof[0].sha256, digest);

    // Offset past EOF fails with OutOfRange.
    let err = collect_chunks(
        &daemon,
        &owner(),
        v1::FetchArtifactRequest {
            offset: payload.len() as u64 + 1,
            ..fetch_req("art-large")
        },
    )
    .await
    .expect_err("offset past eof");
    assert_eq!(err.code(), Code::OutOfRange);

    shutdown(daemon);
}

#[tokio::test]
async fn fetch_empty_artifact_emits_single_final_chunk() {
    let (_dir, daemon) = seeded("art-fetch-empty");
    let digest = sha256_hex(&[]);
    put_chunked_artifact(
        &daemon,
        "art-empty",
        "owner",
        "text/plain",
        digest.clone(),
        0,
        vec![(0, Vec::new())],
    )
    .await;

    let chunks = collect_chunks(&daemon, &owner(), fetch_req("art-empty"))
        .await
        .expect("fetch empty");
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].offset, 0);
    assert!(chunks[0].data.is_empty());
    assert!(chunks[0].final_chunk);
    assert_eq!(chunks[0].total_bytes, 0);
    assert_eq!(chunks[0].sha256, digest);
    shutdown(daemon);
}

#[tokio::test]
async fn fetch_verifies_expected_sha256_and_validates_request_fields() {
    let (_dir, daemon) = seeded("art-fetch-validate");
    let body = b"hello artifact".to_vec();
    let digest = sha256_hex(&body);
    put_chunked_artifact(
        &daemon,
        "art-ok",
        "owner",
        "text/plain",
        digest.clone(),
        body.len() as u64,
        vec![(0, body.clone())],
    )
    .await;

    let ok = collect_chunks(
        &daemon,
        &owner(),
        v1::FetchArtifactRequest {
            expected_sha256: digest.clone(),
            ..fetch_req("art-ok")
        },
    )
    .await
    .expect("matching sha256");
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0].data, body);

    let wrong_sha = "0".repeat(64);
    let err = collect_chunks(
        &daemon,
        &owner(),
        v1::FetchArtifactRequest {
            expected_sha256: wrong_sha,
            ..fetch_req("art-ok")
        },
    )
    .await
    .expect_err("mismatched sha256");
    assert_eq!(err.code(), Code::FailedPrecondition);

    for bad_sha in [
        "not-hex",
        "A".repeat(64).as_str(),
        &format!("sha256:{digest}"),
        "../../etc/passwd",
    ] {
        let err = collect_chunks(
            &daemon,
            &owner(),
            v1::FetchArtifactRequest {
                expected_sha256: bad_sha.into(),
                ..fetch_req("art-ok")
            },
        )
        .await
        .expect_err("malformed expected_sha256");
        assert_eq!(err.code(), Code::InvalidArgument, "{bad_sha}");
    }

    for bad_id in ["", "bad\0id", "bad\nid"] {
        let err = collect_chunks(&daemon, &owner(), fetch_req(bad_id))
            .await
            .expect_err("invalid artifact_id");
        assert_eq!(err.code(), Code::InvalidArgument, "{bad_id:?}");
    }

    let wrong_env = collect_chunks(
        &daemon,
        &owner(),
        v1::FetchArtifactRequest {
            target: Some(target("env-elsewhere")),
            ..fetch_req("art-ok")
        },
    )
    .await
    .expect_err("wrong env");
    assert_eq!(wrong_env.code(), Code::NotFound);

    shutdown(daemon);
}

#[tokio::test]
async fn fetch_enforces_agent_and_mission_authorization() {
    let (_dir, daemon) = seeded("art-fetch-authz");
    let live_body = b"live mission secret".to_vec();
    let search_body = b"search mission secret".to_vec();
    let host_body = b"host unscoped secret".to_vec();

    put_chunked_artifact(
        &daemon,
        "art-live",
        ids::AGENT_EVENTS,
        "text/plain",
        sha256_hex(&live_body),
        live_body.len() as u64,
        vec![(0, live_body.clone())],
    )
    .await;
    put_chunked_artifact(
        &daemon,
        "art-search",
        "agent-sr-root",
        "text/plain",
        sha256_hex(&search_body),
        search_body.len() as u64,
        vec![(0, search_body.clone())],
    )
    .await;
    put_chunked_artifact(
        &daemon,
        "art-host-unscoped",
        "host",
        "text/plain",
        sha256_hex(&host_body),
        host_body.len() as u64,
        vec![(0, host_body.clone())],
    )
    .await;

    let live_agent = mint_agent(&daemon, ids::AGENT_EVENTS, "lead", ids::MISSION_LIVE).await;
    let search_agent =
        mint_agent(&daemon, "agent-sr-root", "coordinator", ids::MISSION_SEARCH).await;
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);

    // Owner and paired device can read artifacts.
    assert_eq!(
        collect_chunks(&daemon, &owner(), fetch_req("art-host-unscoped"))
            .await
            .expect("owner")[0]
            .data,
        host_body
    );
    assert_eq!(
        collect_chunks(&daemon, &phone, fetch_req("art-live"))
            .await
            .expect("device")[0]
            .data,
        live_body
    );

    // Same-mission agent can read its mission's artifact.
    assert_eq!(
        collect_chunks(&daemon, &live_agent, fetch_req("art-live"))
            .await
            .expect("same mission agent")[0]
            .data,
        live_body
    );

    // Cross-mission agent is denied.
    let cross = collect_chunks(&daemon, &search_agent, fetch_req("art-live"))
        .await
        .expect_err("cross-mission denied");
    assert_eq!(cross.code(), Code::PermissionDenied);

    // Agent cannot read unscoped host artifact.
    let unscoped = collect_chunks(&daemon, &live_agent, fetch_req("art-host-unscoped"))
        .await
        .expect_err("unscoped host denied for agent");
    assert_eq!(unscoped.code(), Code::PermissionDenied);

    // Cross-mission target.mission_id is denied even when naming own artifact.
    let cross_target = collect_chunks(
        &daemon,
        &live_agent,
        v1::FetchArtifactRequest {
            target: Some(mission(ids::MISSION_SEARCH)),
            ..fetch_req("art-live")
        },
    )
    .await
    .expect_err("cross-mission target denied");
    assert_eq!(cross_target.code(), Code::PermissionDenied);

    // Stale pin generation is denied.
    let stale_agent = Actor::agent(
        match &live_agent.kind {
            akort_daemon::authz::ActorKind::Agent { token_id, .. } => token_id.clone(),
            _ => unreachable!(),
        },
        ids::AGENT_EVENTS,
        "lead",
        ids::MISSION_LIVE,
        1,
        999,
    );
    let stale_err = collect_chunks(&daemon, &stale_agent, fetch_req("art-live"))
        .await
        .expect_err("stale pin denied");
    assert_eq!(stale_err.code(), Code::PermissionDenied);

    shutdown(daemon);
}

#[cfg(unix)]
#[tokio::test]
async fn fetch_serves_canonical_disk_stores_and_blocks_traversal_and_symlinks() {
    let (dir, daemon) = seeded("art-fetch-disk");

    // 1. Verify manifest stored at $STATE_DIR/verify/manifests/sha256/<hex>
    let manifest_bytes = b"{\"attempt_id\":\"att-1\"}\n{\"passed\":true}\n".to_vec();
    let manifest_sha = sha256_hex(&manifest_bytes);
    let manifest_dir = dir.path().join("verify/manifests/sha256");
    std::fs::create_dir_all(&manifest_dir).expect("manifest dir");
    std::fs::write(manifest_dir.join(&manifest_sha), &manifest_bytes).expect("write manifest");

    host(&daemon, {
        let sha = manifest_sha.clone();
        let len = manifest_bytes.len() as u64;
        move |tx| {
            tx.put(v1::Artifact {
                r#ref: Some(tx.make_ref("artifacts", "att-1", 1)),
                source_revision: "deadbeef".into(),
                digest: format!("sha256:{sha}"),
                media_type: MANIFEST_MEDIA_TYPE.into(),
                size_bytes: len,
                author_id: ids::AGENT_EVENTS.into(),
            });
        }
    })
    .await;

    let chunks = collect_chunks(&daemon, &owner(), fetch_req("att-1"))
        .await
        .expect("fetch verify manifest");
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].data, manifest_bytes);
    assert_eq!(chunks[0].sha256, manifest_sha);

    // 2. Generic content-addressed blob at $STATE_DIR/artifacts/sha256/<hex>
    let blob_bytes = b"binary-png-bytes".to_vec();
    let blob_sha = sha256_hex(&blob_bytes);
    let blob_dir = dir.path().join("artifacts/sha256");
    std::fs::create_dir_all(&blob_dir).expect("blob dir");
    std::fs::write(blob_dir.join(&blob_sha), &blob_bytes).expect("write blob");

    host(&daemon, {
        let sha = blob_sha.clone();
        let len = blob_bytes.len() as u64;
        move |tx| {
            tx.put(v1::Artifact {
                r#ref: Some(tx.make_ref("artifacts", "art-blob-1", 1)),
                source_revision: "rev-1".into(),
                digest: sha,
                media_type: "image/png".into(),
                size_bytes: len,
                author_id: "owner".into(),
            });
        }
    })
    .await;

    let blob_chunks = collect_chunks(&daemon, &owner(), fetch_req("art-blob-1"))
        .await
        .expect("fetch generic blob");
    assert_eq!(blob_chunks.len(), 1);
    assert_eq!(blob_chunks[0].data, blob_bytes);
    assert_eq!(blob_chunks[0].sha256, blob_sha);

    // 3. Traversal payloads in artifact_id never touch the filesystem.
    for traversal in [
        "../../etc/passwd",
        "/etc/passwd",
        &format!("../verify/manifests/sha256/{manifest_sha}"),
        &format!("artifacts/sha256/{blob_sha}"),
    ] {
        let err = collect_chunks(&daemon, &owner(), fetch_req(traversal))
            .await
            .expect_err("traversal artifact_id");
        assert_eq!(err.code(), Code::NotFound, "{traversal}");
    }

    // 4. Symlink at content-addressed leaf is refused (never followed).
    let outside = TestDir::new("art-fetch-outside");
    let secret_file = outside.path().join("secret.txt");
    let secret_bytes = b"outside secret payload".to_vec();
    std::fs::write(&secret_file, &secret_bytes).expect("write outside");
    let sym_sha = sha256_hex(&secret_bytes);
    std::os::unix::fs::symlink(&secret_file, blob_dir.join(&sym_sha)).expect("symlink");
    host(&daemon, {
        let sha = sym_sha.clone();
        let len = secret_bytes.len() as u64;
        move |tx| {
            tx.put(v1::Artifact {
                r#ref: Some(tx.make_ref("artifacts", "art-symlink", 1)),
                source_revision: "rev-1".into(),
                digest: sha,
                media_type: "text/plain".into(),
                size_bytes: len,
                author_id: "owner".into(),
            });
        }
    })
    .await;
    let sym_err = collect_chunks(&daemon, &owner(), fetch_req("art-symlink"))
        .await
        .expect_err("symlink blob must be refused");
    assert!(
        matches!(sym_err.code(), Code::PermissionDenied | Code::DataLoss),
        "unexpected symlink error: {sym_err:?}"
    );

    // 5. Corrupted/tampered disk bytes fail with DataLoss.
    std::fs::write(blob_dir.join(&blob_sha), b"tampered-bytes!!").expect("tamper");
    let tamper_err = collect_chunks(&daemon, &owner(), fetch_req("art-blob-1"))
        .await
        .expect_err("tampered digest");
    assert_eq!(tamper_err.code(), Code::DataLoss);

    shutdown(daemon);
}

#[tokio::test]
async fn fetch_enforces_strict_total_byte_cap() {
    let (dir, daemon) = seeded("art-fetch-cap");
    let oversized_len = (MAX_TEST_ARTIFACT_BYTES + 1) as u64;

    // 1. Oversized metadata / projection chunks rejected with ResourceExhausted.
    put_chunked_artifact(
        &daemon,
        "art-too-big-chunks",
        "owner",
        "application/octet-stream",
        "0".repeat(64),
        oversized_len,
        vec![(0, vec![0u8; 64])],
    )
    .await;
    let err = collect_chunks(&daemon, &owner(), fetch_req("art-too-big-chunks"))
        .await
        .expect_err("oversized metadata");
    assert_eq!(err.code(), Code::ResourceExhausted);

    // 2. Oversized disk blob rejected even if metadata size_bytes is 0.
    let blob_dir = dir.path().join("artifacts/sha256");
    std::fs::create_dir_all(&blob_dir).expect("blob dir");
    let fake_sha = "a".repeat(64);
    let blob_path = blob_dir.join(&fake_sha);
    let file = std::fs::File::create(&blob_path).expect("create big file");
    file.set_len(oversized_len).expect("set_len");
    host(&daemon, {
        let sha = fake_sha.clone();
        move |tx| {
            tx.put(v1::Artifact {
                r#ref: Some(tx.make_ref("artifacts", "art-too-big-disk", 1)),
                source_revision: "rev-1".into(),
                digest: sha,
                media_type: "application/octet-stream".into(),
                size_bytes: 0,
                author_id: "owner".into(),
            });
        }
    })
    .await;
    let disk_err = collect_chunks(&daemon, &owner(), fetch_req("art-too-big-disk"))
        .await
        .expect_err("oversized disk file");
    assert_eq!(disk_err.code(), Code::ResourceExhausted);

    shutdown(daemon);
}

#[tokio::test]
async fn fetch_authorizes_distinct_same_mission_reader_via_artifact_link() {
    let (_dir, daemon) = seeded("art-fetch-linked");
    let linked_body = b"milestone evidence payload".to_vec();
    let digest = sha256_hex(&linked_body);

    // Artifact is authored by "host" (not by the reader), linked via a MISSION_LIVE transcript item.
    put_chunked_artifact(
        &daemon,
        "art-linked-live",
        "host",
        "text/plain",
        digest.clone(),
        linked_body.len() as u64,
        vec![(0, linked_body.clone())],
    )
    .await;
    host(&daemon, |tx| {
        let events_thread = tx
            .get::<v1::Agent>(ids::AGENT_EVENTS)
            .expect("events agent")
            .thread_id
            .clone();
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", "tx-link-art", 1)),
            thread_id: events_thread,
            turn_id: "turn-link".into(),
            ordinal: 99,
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                author_id: ids::AGENT_EVENTS.into(),
                text: "see artifact".into(),
                continuation_ref: Some(tx.make_ref("artifacts", "art-linked-live", 1)),
                ..Default::default()
            })),
            ..Default::default()
        });
    })
    .await;

    // Distinct same-mission agent (AGENT_CLIENT, neither author nor thread owner) is authorized via mission link.
    let distinct_same_mission =
        mint_agent(&daemon, ids::AGENT_CLIENT, "lead", ids::MISSION_LIVE).await;
    let chunks = collect_chunks(
        &daemon,
        &distinct_same_mission,
        fetch_req("art-linked-live"),
    )
    .await
    .expect("distinct same-mission agent sees linked artifact");
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].data, linked_body);
    assert_eq!(chunks[0].sha256, digest);

    // Cross-mission agent remains denied.
    let foreign_agent =
        mint_agent(&daemon, "agent-sr-root", "coordinator", ids::MISSION_SEARCH).await;
    let err = collect_chunks(&daemon, &foreign_agent, fetch_req("art-linked-live"))
        .await
        .expect_err("foreign mission denied on linked artifact");
    assert_eq!(err.code(), Code::PermissionDenied);

    shutdown(daemon);
}

#[tokio::test]
async fn fetch_rejects_over_cap_inline_chunks_even_when_metadata_size_is_small() {
    let (_dir, daemon) = seeded("art-fetch-inline-cap");
    let half = MAX_TEST_ARTIFACT_BYTES / 2;
    put_chunked_artifact(
        &daemon,
        "art-inline-overcap",
        "owner",
        "application/octet-stream",
        "0".repeat(64),
        64, // under-cap declared metadata size
        vec![(0, vec![1u8; half]), (1, vec![2u8; half + 1])],
    )
    .await;

    let err = collect_chunks(&daemon, &owner(), fetch_req("art-inline-overcap"))
        .await
        .expect_err("over-cap inline chunks must be rejected");
    assert_eq!(err.code(), Code::ResourceExhausted);

    shutdown(daemon);
}

#[cfg(unix)]
#[tokio::test]
async fn fetch_rejects_ancestor_symlink_in_artifact_store() {
    let (dir, daemon) = seeded("art-fetch-ancestor-sym");
    let outside = TestDir::new("art-fetch-ancestor-outside");
    let outside_sha_dir = outside.path().join("sha256");
    std::fs::create_dir_all(&outside_sha_dir).expect("outside sha256 dir");
    let payload = b"escaped via ancestor symlink".to_vec();
    let sha = sha256_hex(&payload);
    std::fs::write(outside_sha_dir.join(&sha), &payload).expect("write outside blob");

    // Symlink the `artifacts/sha256` ancestor directory to outside.
    std::fs::create_dir_all(dir.path().join("artifacts")).expect("artifacts dir");
    std::os::unix::fs::symlink(&outside_sha_dir, dir.path().join("artifacts/sha256"))
        .expect("ancestor symlink");

    host(&daemon, {
        let sha = sha.clone();
        let len = payload.len() as u64;
        move |tx| {
            tx.put(v1::Artifact {
                r#ref: Some(tx.make_ref("artifacts", "art-anc-sym", 1)),
                source_revision: "rev-1".into(),
                digest: sha,
                media_type: "text/plain".into(),
                size_bytes: len,
                author_id: "owner".into(),
            });
        }
    })
    .await;

    let err = collect_chunks(&daemon, &owner(), fetch_req("art-anc-sym"))
        .await
        .expect_err("ancestor symlink must be refused");
    assert_eq!(err.code(), Code::PermissionDenied);

    shutdown(daemon);
}

#[cfg(unix)]
#[tokio::test]
async fn fetch_resolves_verify_manifest_from_configured_manifest_root_with_containment() {
    let (_dir, daemon) = seeded("art-fetch-custom-verify");
    let custom_root = TestDir::new("art-fetch-verify-root");
    let sha_dir = custom_root.path().join("sha256");
    std::fs::create_dir_all(&sha_dir).expect("custom sha256 dir");

    let manifest_bytes = b"{\"attempt_id\":\"att-custom\"}\n{\"passed\":true}\n".to_vec();
    let manifest_sha = sha256_hex(&manifest_bytes);
    std::fs::write(sha_dir.join(&manifest_sha), &manifest_bytes).expect("write manifest");

    host(&daemon, {
        let sha = manifest_sha.clone();
        let len = manifest_bytes.len() as u64;
        move |tx| {
            tx.put(v1::Artifact {
                r#ref: Some(tx.make_ref("artifacts", "att-custom", 1)),
                source_revision: "cafebabe".into(),
                digest: format!("sha256:{sha}"),
                media_type: MANIFEST_MEDIA_TYPE.into(),
                size_bytes: len,
                author_id: ids::AGENT_EVENTS.into(),
            });
        }
    })
    .await;

    let verify_cfg = akort_daemon::plan_engine::verify::VerifyConfig {
        manifest_root: Some(custom_root.path().to_path_buf()),
        ..Default::default()
    };
    let mut stream = akort_daemon::artifacts::fetch_artifact_with_verify_config(
        &daemon,
        &owner(),
        &fetch_req("att-custom"),
        &verify_cfg,
    )
    .await
    .expect("fetch from custom verify manifest_root");
    let mut out = Vec::new();
    while let Some(item) = stream.next().await {
        out.push(item.expect("chunk"));
    }
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].data, manifest_bytes);
    assert_eq!(out[0].sha256, manifest_sha);

    // Symlinked custom manifest_root is refused fail-closed.
    let link_parent = TestDir::new("art-fetch-verify-link");
    let sym_root = link_parent.path().join("manifest-link");
    std::os::unix::fs::symlink(custom_root.path(), &sym_root).expect("symlink root");
    let sym_cfg = akort_daemon::plan_engine::verify::VerifyConfig {
        manifest_root: Some(sym_root),
        ..Default::default()
    };
    let sym_err = match akort_daemon::artifacts::fetch_artifact_with_verify_config(
        &daemon,
        &owner(),
        &fetch_req("att-custom"),
        &sym_cfg,
    )
    .await
    {
        Ok(_) => panic!("symlinked manifest_root must fail"),
        Err(status) => status,
    };
    assert_eq!(sym_err.code(), Code::PermissionDenied);

    // Ancestor symlink inside a custom manifest_root path is also refused without following.
    let nested_target = TestDir::new("art-fetch-verify-nested-target");
    let nested_real = nested_target.path().join("manifests");
    std::fs::create_dir_all(nested_real.join("sha256")).expect("nested sha256");
    std::fs::write(
        nested_real.join("sha256").join(&manifest_sha),
        &manifest_bytes,
    )
    .expect("write nested manifest");
    let anc_link = link_parent.path().join("anc-symlink");
    std::os::unix::fs::symlink(nested_target.path(), &anc_link).expect("ancestor symlink");
    let anc_cfg = akort_daemon::plan_engine::verify::VerifyConfig {
        manifest_root: Some(anc_link.join("manifests")),
        ..Default::default()
    };
    let anc_err = match akort_daemon::artifacts::fetch_artifact_with_verify_config(
        &daemon,
        &owner(),
        &fetch_req("att-custom"),
        &anc_cfg,
    )
    .await
    {
        Ok(_) => panic!("ancestor symlink in custom manifest_root must fail"),
        Err(status) => status,
    };
    assert_eq!(anc_err.code(), Code::PermissionDenied);

    shutdown(daemon);
}

fn design_json() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "name": "Map",
        "tokens": { "colors": { "brand": "#3366ff" } },
        "artboards": [{
            "id": "home", "name": "Home", "x": 0, "y": 0, "width": 400, "height": 800,
            "children": [{ "type": "rect", "id": "hero", "width": 100, "height": 50, "fill": "$brand" }]
        }]
    }))
    .expect("design json")
}

fn open_with_workspace(dir: &TestDir, repo: &std::path::Path) -> Arc<AkortDaemon> {
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    let resolver = akort_daemon::harness::workspace::WorkspaceResolver::new([(
        "atlas-app+atlas-api".to_owned(),
        repo.to_path_buf(),
    )])
    .expect("resolver");
    AkortDaemon::open(
        akort_daemon::DaemonConfig::new(&state_dir)
            .with_clock(clock())
            .with_atlas_seed()
            .with_workspaces(Arc::new(resolver)),
    )
    .expect("open daemon")
}

async fn attach_and_read_gate(
    daemon: &AkortDaemon,
    node_id: &str,
    source: v1::attach_design_request::Source,
    digest: &str,
) -> v1::DesignArtifact {
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "atlas-app",
            v1::PlanNode {
                id: node_id.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                requires_pr: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("add node");
    let attached = daemon
        .submit(
            &owner(),
            v1::AttachDesignRequest {
                meta: meta(node(node_id), 0),
                source: Some(source),
                content_digest: digest.into(),
            },
        )
        .await
        .expect("attach");
    assert_accepted(&attached);
    let gate_target =
        akort_daemon::design::gate::canonical_design_gate_target(&node(node_id)).expect("target");
    daemon
        .read_design_gate(&owner(), gate_target)
        .await
        .expect("design gate")
        .artifact
        .expect("gate artifact")
}

fn design_fetch(artifact: &v1::DesignArtifact, mission: Option<&str>) -> v1::FetchArtifactRequest {
    v1::FetchArtifactRequest {
        target: Some(v1::Target {
            mission_id: mission.map(str::to_owned),
            ..local()
        }),
        artifact_id: artifact.r#ref.as_ref().expect("ref").id.clone(),
        expected_sha256: artifact.content_digest.clone(),
        offset: 0,
    }
}

fn joined(chunks: &[v1::ArtifactChunk]) -> Vec<u8> {
    chunks.iter().flat_map(|c| c.data.iter().copied()).collect()
}

#[tokio::test]
async fn native_design_artifact_ref_fetches_its_attached_snapshot() {
    let dir = TestDir::new("art-fetch-design");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("design")).expect("design dir");
    let bytes = design_json();
    let rel = "design/map.akort.design.json";
    std::fs::write(repo.join(rel), &bytes).expect("design file");
    let digest = sha256_hex(&bytes);
    let daemon = open_with_workspace(&dir, &repo);

    let artifact = attach_and_read_gate(
        &daemon,
        "f715-native",
        v1::attach_design_request::Source::Path(rel.into()),
        &digest,
    )
    .await;
    assert_eq!(artifact.content_digest, digest);

    let owner_chunks = collect_chunks(&daemon, &owner(), design_fetch(&artifact, None))
        .await
        .expect("owner fetch");
    assert_eq!(joined(&owner_chunks), bytes);
    assert_eq!(owner_chunks.last().expect("final").sha256, digest);

    let live_agent = mint_agent(&daemon, ids::AGENT_EVENTS, "lead", ids::MISSION_LIVE).await;
    let agent_chunks = collect_chunks(
        &daemon,
        &live_agent,
        design_fetch(&artifact, Some(ids::MISSION_LIVE)),
    )
    .await
    .expect("same-mission agent fetch");
    assert_eq!(joined(&agent_chunks), bytes);

    let search_agent =
        mint_agent(&daemon, "agent-sr-root", "coordinator", ids::MISSION_SEARCH).await;
    for mission in [None, Some(ids::MISSION_SEARCH), Some(ids::MISSION_LIVE)] {
        let denied = collect_chunks(&daemon, &search_agent, design_fetch(&artifact, mission))
            .await
            .expect_err("cross-mission agent");
        assert_eq!(denied.code(), Code::PermissionDenied, "mission {mission:?}");
    }

    let mut wrong = design_fetch(&artifact, None);
    wrong.expected_sha256 = sha256_hex(b"other");
    let mismatch = collect_chunks(&daemon, &owner(), wrong)
        .await
        .expect_err("expected_sha256 mismatch");
    assert_eq!(mismatch.code(), Code::FailedPrecondition);

    // Editing the workspace after attach never changes what the ref serves.
    std::fs::write(repo.join(rel), b"{\"edited\":true}").expect("edit workspace");
    let snapshot = collect_chunks(&daemon, &owner(), design_fetch(&artifact, None))
        .await
        .expect("snapshot survives workspace edit");
    assert_eq!(joined(&snapshot), bytes);

    let blob = dir.path().join("state/artifacts/sha256").join(&digest);
    std::fs::write(&blob, b"tampered").expect("tamper blob");
    let tampered = collect_chunks(&daemon, &owner(), design_fetch(&artifact, None))
        .await
        .expect_err("tampered blob");
    assert_eq!(tampered.code(), Code::DataLoss);
    daemon.shutdown();
}

#[tokio::test]
async fn native_design_artifact_survives_restart() {
    let dir = TestDir::new("art-fetch-design-restart");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("design")).expect("design dir");
    let bytes = design_json();
    let rel = "design/map.akort.design.json";
    std::fs::write(repo.join(rel), &bytes).expect("design file");
    let digest = sha256_hex(&bytes);
    let daemon = open_with_workspace(&dir, &repo);
    let artifact = attach_and_read_gate(
        &daemon,
        "f715-restart",
        v1::attach_design_request::Source::Path(rel.into()),
        &digest,
    )
    .await;
    daemon.shutdown();
    drop(daemon);

    let reopened = open_with_workspace(&dir, &repo);
    let chunks = collect_chunks(&reopened, &owner(), design_fetch(&artifact, None))
        .await
        .expect("fetch after restart");
    assert_eq!(joined(&chunks), bytes);
    reopened.shutdown();
}

#[tokio::test]
async fn external_design_ref_never_resolves_to_fetchable_bytes() {
    let (_dir, daemon) = seeded("art-fetch-design-external");
    let digest = sha256_hex(b"figma file");
    let artifact = attach_and_read_gate(
        &daemon,
        "f715-external",
        v1::attach_design_request::Source::ExternalRef("figma://file/abc".into()),
        &digest,
    )
    .await;
    assert!(matches!(
        artifact.source,
        Some(v1::design_artifact::Source::ExternalRef(_))
    ));
    let missing = collect_chunks(&daemon, &owner(), design_fetch(&artifact, None))
        .await
        .expect_err("external ref");
    assert_eq!(missing.code(), Code::NotFound);
    daemon.shutdown();
}

async fn read_gate_artifact(daemon: &AkortDaemon, node_id: &str) -> v1::DesignArtifact {
    let gate_target =
        akort_daemon::design::gate::canonical_design_gate_target(&node(node_id)).expect("target");
    daemon
        .read_design_gate(&owner(), gate_target)
        .await
        .expect("design gate")
        .artifact
        .expect("gate artifact")
}

fn reviewed(daemon: &AkortDaemon, node_id: &str) -> u64 {
    daemon.read(|s| {
        s.get::<v1::PlanNode>(node_id)
            .map(|n| n.structural_revision)
            .expect("node")
    })
}

async fn decide(daemon: &AkortDaemon, node_id: &str, approve: bool, rev: u64, digest: &str) {
    let meta = meta(node(node_id), reviewed(daemon, node_id));
    let receipt = if approve {
        daemon
            .submit(
                &owner(),
                v1::ApproveDesignRequest {
                    meta,
                    artifact_revision: rev,
                    content_digest: digest.into(),
                },
            )
            .await
    } else {
        daemon
            .submit(
                &owner(),
                v1::ReviseDesignRequest {
                    meta,
                    artifact_revision: rev,
                    feedback: "rework".into(),
                },
            )
            .await
    };
    assert_accepted(&receipt.expect("decide"));
}

async fn assert_fetches(daemon: &AkortDaemon, node_id: &str, rev: u64, bytes: &[u8]) {
    let artifact = read_gate_artifact(daemon, node_id).await;
    assert_eq!(
        artifact.r#ref.as_ref().map(|r| r.id.clone()),
        Some(format!("{node_id}@{rev}"))
    );
    let chunks = collect_chunks(daemon, &owner(), design_fetch(&artifact, None))
        .await
        .unwrap_or_else(|status| panic!("fetch {node_id}@{rev}: {status:?}"));
    assert_eq!(joined(&chunks), bytes);
}

#[tokio::test]
async fn carried_design_revisions_fetch_the_attached_snapshot() {
    let dir = TestDir::new("art-fetch-design-carry");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("design")).expect("design dir");
    let bytes = design_json();
    let rel = "design/map.akort.design.json";
    std::fs::write(repo.join(rel), &bytes).expect("design file");
    let digest = sha256_hex(&bytes);
    let daemon = open_with_workspace(&dir, &repo);
    let source = || v1::attach_design_request::Source::Path(rel.into());

    // Attach(1) -> Approve(1, in place) -> Revise(2) -> Approve(3).
    attach_and_read_gate(&daemon, "f715-approve", source(), &digest).await;
    decide(&daemon, "f715-approve", true, 1, &digest).await;
    assert_fetches(&daemon, "f715-approve", 1, &bytes).await;
    decide(&daemon, "f715-approve", false, 1, &digest).await;
    assert_fetches(&daemon, "f715-approve", 2, &bytes).await;
    decide(&daemon, "f715-approve", true, 2, &digest).await;
    assert_fetches(&daemon, "f715-approve", 3, &bytes).await;

    // Attach(1) -> Revise(1, in place) -> Approve(2).
    attach_and_read_gate(&daemon, "f715-revise", source(), &digest).await;
    decide(&daemon, "f715-revise", false, 1, &digest).await;
    decide(&daemon, "f715-revise", true, 1, &digest).await;
    assert_fetches(&daemon, "f715-revise", 2, &bytes).await;

    // Attach(1) -> Waive(2) -> Revise(3) revokes the waiver and carries the native artifact.
    attach_and_read_gate(&daemon, "f715-waive", source(), &digest).await;
    let waived = daemon
        .submit(
            &owner(),
            v1::WaiveDesignGateRequest {
                meta: meta(node("f715-waive"), reviewed(&daemon, "f715-waive")),
                reason: "hotfix".into(),
            },
        )
        .await
        .expect("waive");
    assert_accepted(&waived);
    decide(&daemon, "f715-waive", false, 2, &digest).await;
    assert_fetches(&daemon, "f715-waive", 3, &bytes).await;

    // Carried rows point at the immutable snapshot, across workspace edits and restart.
    std::fs::write(repo.join(rel), b"{\"edited\":true}").expect("edit workspace");
    daemon.shutdown();
    drop(daemon);
    let reopened = open_with_workspace(&dir, &repo);
    assert_fetches(&reopened, "f715-approve", 3, &bytes).await;
    assert_fetches(&reopened, "f715-revise", 2, &bytes).await;
    assert_fetches(&reopened, "f715-waive", 3, &bytes).await;
    reopened.shutdown();
}

#[tokio::test]
async fn design_artifact_authz_ignores_node_ids_that_collide_with_principals() {
    let dir = TestDir::new("art-fetch-design-collide");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("design")).expect("design dir");
    let bytes = design_json();
    let rel = "design/map.akort.design.json";
    std::fs::write(repo.join(rel), &bytes).expect("design file");
    let digest = sha256_hex(&bytes);
    let daemon = open_with_workspace(&dir, &repo);
    let search_agent_id = "agent-sr-root";

    let live_agent = mint_agent(&daemon, ids::AGENT_EVENTS, "lead", ids::MISSION_LIVE).await;
    let search_agent =
        mint_agent(&daemon, search_agent_id, "coordinator", ids::MISSION_SEARCH).await;
    for node_id in [search_agent_id, "owner", "host"] {
        let artifact = attach_and_read_gate(
            &daemon,
            node_id,
            v1::attach_design_request::Source::Path(rel.into()),
            &digest,
        )
        .await;
        for reader in [&owner(), &live_agent] {
            let chunks = collect_chunks(&daemon, reader, design_fetch(&artifact, None))
                .await
                .unwrap_or_else(|status| panic!("{node_id}: {status:?}"));
            assert_eq!(joined(&chunks), bytes, "{node_id}");
        }
        let denied = collect_chunks(&daemon, &search_agent, design_fetch(&artifact, None))
            .await
            .expect_err("Mission B agent must not read Mission A's design");
        assert_eq!(denied.code(), Code::PermissionDenied, "{node_id}");
    }
    daemon.shutdown();
}
