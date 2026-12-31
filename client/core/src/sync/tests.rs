use std::sync::Arc;

use akort_mesh::canon::{self, DestinationBinding};

use super::*;
use crate::identity::{
    ChannelBinding, DeviceKeys, DeviceSigner, subscribe_request_digest, subscribe_scope_digest,
};
use crate::test_support::verify_proof;

const NOW: u64 = 5_000_000;

#[test]
fn collection_wire_round_trips_for_all_variants() {
    assert_eq!(Collection::ALL.len(), 21);
    for collection in Collection::ALL {
        assert_eq!(Collection::from_wire(collection.wire()), Some(collection));
    }
    assert_eq!(Collection::ScheduledTasks.wire(), "scheduled_tasks");
    assert_eq!(
        Collection::from_wire("scheduled_tasks"),
        Some(Collection::ScheduledTasks)
    );
    assert_eq!(Collection::Activity.wire(), "activity");
    assert_eq!(Collection::Projects.wire(), "projects");
    assert_eq!(
        Collection::from_wire("projects"),
        Some(Collection::Projects)
    );
    assert_eq!(Collection::PrThreads.wire(), "review_threads");
    assert_eq!(Collection::from_wire("pr_hunks"), Some(Collection::PrHunks));
    assert_eq!(Collection::from_wire("nope"), None);
}

fn signer() -> (DeviceSigner, Arc<DeviceKeys>) {
    let keys = Arc::new(DeviceKeys::generate().unwrap());
    (
        DeviceSigner::new(keys.clone(), "phone", "owner", "env-gateway"),
        keys,
    )
}

fn request(env: &str) -> v1::SubscribeRequest {
    v1::SubscribeRequest {
        interest_id: "environment".into(),
        generation: 3,
        target: Some(v1::Target {
            environment_id: env.into(),
            ..Default::default()
        }),
        collection: "missions".into(),
        filter: String::new(),
        after_cursor: Some(9),
        stream_epoch: Some("epoch-1".into()),
        read_proof: None,
        gateway_read_proof: None,
    }
}

fn challenge(device: &str, env: &str, nonce: u8) -> v1::ReadChallenge {
    v1::ReadChallenge {
        nonce: vec![nonce; 32],
        device_id: device.into(),
        destination_env_id: env.into(),
        expires_at: canon::timestamp_from_ms(NOW + 120_000).ok(),
    }
}

#[test]
fn remote_subscribe_gets_a_destination_proof_and_a_gateway_proof() {
    let (signer, keys) = signer();
    let mut req = request("env-peer");
    let binding = ChannelBinding::TlsExporter([7; 32]);
    signer
        .prove_subscribe(&mut req, &challenge("phone", "env-peer", 1), binding, NOW)
        .unwrap();
    let (dest, gateway) = (
        req.read_proof.as_ref().unwrap(),
        req.gateway_read_proof.as_ref().unwrap(),
    );
    assert!(verify_proof(dest, &keys) && verify_proof(gateway, &keys));
    assert_eq!(
        dest.channel_binding_hash,
        canon::h_cd(DestinationBinding::DestChallenge(&[1; 32]))
    );
    assert_eq!(dest.read_nonce, vec![1; 32]);
    assert_eq!(gateway.channel_binding_hash, binding.gateway_hash());
    assert_ne!(gateway.read_nonce, dest.read_nonce);
    for proof in [dest, gateway] {
        assert_eq!(proof.destination_env_id, "env-peer");
        assert_eq!(proof.method, canon::SYNC_EVENTS_METHOD);
        assert_eq!(proof.request_sha256, subscribe_request_digest(&req));
        assert_eq!(proof.subscription_id.as_deref(), Some("environment"));
        assert_eq!(proof.interest_scope_digest, subscribe_scope_digest(&req));
    }
}

#[test]
fn scope_digest_changes_with_target_or_filter() {
    let base = request("env-peer");
    let digest = subscribe_scope_digest(&base);
    let mut other_env = base.clone();
    other_env.target.as_mut().unwrap().environment_id = "env-other".into();
    let mut narrowed = base.clone();
    narrowed.target.as_mut().unwrap().mission_id = Some("m-1".into());
    let mut filtered = base.clone();
    filtered.filter = "state:running".into();
    let mut collection = base.clone();
    collection.collection = "agents".into();
    for changed in [other_env, narrowed, filtered, collection] {
        assert_ne!(subscribe_scope_digest(&changed), digest);
    }
    let mut cursor_only = base.clone();
    cursor_only.after_cursor = Some(10);
    assert_eq!(subscribe_scope_digest(&cursor_only), digest);
}

#[test]
fn a_new_binding_or_request_never_reuses_an_earlier_proof() {
    let (signer, _) = signer();
    let prove = |req: &mut v1::SubscribeRequest, exporter: u8, nonce: u8| {
        signer
            .prove_subscribe(
                req,
                &challenge("phone", "env-peer", nonce),
                ChannelBinding::TlsExporter([exporter; 32]),
                NOW,
            )
            .unwrap();
    };
    let (mut first, mut after_reconnect) = (request("env-peer"), request("env-peer"));
    prove(&mut first, 1, 1);
    after_reconnect.generation += 1;
    prove(&mut after_reconnect, 2, 2);
    let (old, new) = (
        first.gateway_read_proof.unwrap(),
        after_reconnect.gateway_read_proof.unwrap(),
    );
    assert_ne!(old.channel_binding_hash, new.channel_binding_hash);
    assert_ne!(old.request_sha256, new.request_sha256);
    assert_ne!(old.device_ed25519_sig, new.device_ed25519_sig);
    assert_ne!(old.read_nonce, new.read_nonce);
}

#[test]
fn local_targets_take_no_proof_and_bad_challenges_leave_the_request_untouched() {
    let (signer, _) = signer();
    let binding = ChannelBinding::TlsExporter([7; 32]);
    for env in ["env-gateway", ""] {
        let mut local = request(env);
        assert!(signer.remote_destination(&local).is_none());
        assert!(
            signer
                .prove_subscribe(&mut local, &challenge("phone", env, 1), binding, NOW)
                .is_err()
        );
        assert!(local.read_proof.is_none() && local.gateway_read_proof.is_none());
    }
    let mut no_target = request("env-peer");
    no_target.target = None;
    assert!(signer.remote_destination(&no_target).is_none());

    let mut expired = challenge("phone", "env-peer", 1);
    expired.expires_at = canon::timestamp_from_ms(NOW).ok();
    let mut short = challenge("phone", "env-peer", 1);
    short.nonce.truncate(8);
    for bad in [
        challenge("other", "env-peer", 1),
        challenge("phone", "env-other", 1),
        expired,
        short,
    ] {
        let mut req = request("env-peer");
        assert!(matches!(
            signer.prove_subscribe(&mut req, &bad, binding, NOW),
            Err(ClientError::Unauthorized(_))
        ));
        assert!(req.read_proof.is_none() && req.gateway_read_proof.is_none());
    }
}

fn delta_frame(cursor: u64, event_id: &str) -> v1::DeltaFrame {
    v1::DeltaFrame {
        cursor,
        interest_id: "A".into(),
        generation: 1,
        event: Some(v1::Event {
            event_id: event_id.into(),
            client_request_id: None,
            change: None,
        }),
    }
}

fn valid_attachment(id: &str) -> v1::Attachment {
    v1::Attachment {
        id: id.into(),
        media_type: "image/png".into(),
        byte_size: 12,
        sha256: "a".repeat(64),
        name: "shot.png".into(),
        width: Some(10),
        height: Some(20),
        artifact: Some(v1::Ref {
            kind: "artifact".into(),
            id: format!("artifact-{id}"),
            revision: 1,
            environment_id: "env-a".into(),
        }),
    }
}

#[test]
fn a_reopened_interest_never_reuses_the_generation_of_the_closed_one() {
    let spec = InterestSpec {
        interest_id: "A".into(),
        collection: Collection::All,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    };
    let mut t = InterestTable::new("env-a");
    t.subscribe(spec.clone());
    let retired = t.generation("A").unwrap();
    t.close("A");
    t.subscribe(spec);
    assert!(!t.is_current("A", retired));
    assert!(t.generation("A").unwrap() > retired);
}

fn loading_at(cut: u64, budget: usize) -> InterestTable {
    let mut t = InterestTable::new("env-a").with_buffer_budget(budget);
    t.subscribe(InterestSpec {
        interest_id: "A".into(),
        collection: Collection::All,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    });
    t.on_ready(v1::SubscribeReady {
        interest_id: "A".into(),
        generation: 1,
        snapshot_cursor: cut,
        stream_epoch: "epoch-1".into(),
    });
    t
}

fn buffered(t: &InterestTable) -> (Vec<u64>, usize) {
    let Phase::Loading { buffer, bytes, .. } = &t.interests["A"].phase else {
        panic!("expected loading");
    };
    (buffer.keys().copied().collect(), *bytes)
}

fn resumed_after(frame: Option<v1::ClientFrame>) -> (u64, Option<u64>) {
    match frame.and_then(|frame| frame.frame) {
        Some(ClientFrameKind::Subscribe(s)) => (s.generation, s.after_cursor),
        other => panic!("expected subscribe, got {other:?}"),
    }
}

/// Installs the load, applies what it kept and returns the cursor and number of events.
fn install(t: &mut InterestTable) -> (u64, usize) {
    let Some(SyncAction::Apply { cursor, events, .. }) = t.snapshot_installed("A", 1) else {
        panic!("the load is still current");
    };
    t.applied("A", 1, cursor);
    (cursor, events.len())
}

#[test]
fn on_delta_overflows_on_an_oversized_frame_without_inserting_it() {
    let mut t = loading_at(1, 16);
    let oversized = delta_frame(2, &"x".repeat(200));
    assert!(oversized.encoded_len() > 16);
    assert!(t.on_delta(oversized).is_empty(), "the load goes on");
    assert_eq!(buffered(&t), (vec![], 0));
    assert_eq!(install(&mut t), (1, 0));
    assert_eq!(resumed_after(t.resume_after_overflow("A", 1)), (2, Some(1)));

    let mut t = loading_at(1, 1024);
    let small = delta_frame(2, "evt-2");
    let small_len = small.encoded_len();
    assert!(t.on_delta(small).is_empty());
    assert_eq!(buffered(&t), (vec![2], small_len));
    assert_eq!(install(&mut t), (2, 1));
    assert!(
        t.resume_after_overflow("A", 1).is_none(),
        "nothing was dropped"
    );
}

#[test]
fn an_overflowed_load_ends_at_its_last_buffered_cursor() {
    let mut t = loading_at(1, 64);
    t.on_delta(delta_frame(2, "evt-2"));
    t.on_delta(delta_frame(3, "evt-3"));
    t.on_delta(delta_frame(4, &"x".repeat(200)));
    let kept = buffered(&t);
    assert_eq!(kept.0, [2, 3]);
    t.on_delta(delta_frame(5, "evt-5"));
    assert_eq!(
        buffered(&t),
        kept,
        "a small delta after the hole is dropped"
    );
    t.on_caught_up(v1::CaughtUpFrame {
        interest_id: "A".into(),
        generation: 1,
        cursor: 9,
    });
    let gap = v1::GapFrame {
        interest_id: "A".into(),
        generation: 1,
        from_cursor: 9,
        to_cursor: 20,
        reason: "overflow".into(),
    };
    assert!(t.on_gap(gap).is_empty(), "the resume replays the gap too");

    assert_eq!(install(&mut t), (3, 2));
    let status = &t.statuses()[0];
    assert!(!status.caught_up, "changes up to 9 are still missing");
    assert!(
        t.on_delta(delta_frame(10, "evt-10")).is_empty(),
        "applying it would skip the hole"
    );
    assert_eq!(resumed_after(t.resume_after_overflow("A", 1)), (2, Some(3)));
    assert!(t.committed("A", 1, 3).is_none(), "generation 1 is retired");

    let again = t.reconnect().pop();
    assert_eq!(
        resumed_after(again),
        (3, Some(3)),
        "an unanswered resume survives a reconnect"
    );
}

/// Answers a gap in the current generation and returns the `after_cursor` it reopens with.
fn reopened_after(t: &mut InterestTable, reason: &str) -> Option<u64> {
    let generation = t.generation("A").unwrap();
    let mut actions = t.on_gap(v1::GapFrame {
        interest_id: "A".into(),
        generation,
        from_cursor: 1,
        to_cursor: 100,
        reason: reason.into(),
    });
    let Some(SyncAction::Send(frame)) = actions.pop() else {
        panic!("a gap reopens the interest");
    };
    let (next, after) = resumed_after(Some(*frame));
    assert_eq!(next, generation + 1);
    after
}

/// Brings the resumed generation live at `from` and applies one delta at `to`, unless they are equal.
fn advance(t: &mut InterestTable, from: u64, to: u64) {
    let generation = t.generation("A").unwrap();
    let ready = v1::SubscribeReady {
        interest_id: "A".into(),
        generation,
        snapshot_cursor: from,
        stream_epoch: "epoch-1".into(),
    };
    assert!(t.on_ready(ready).is_empty(), "a resume loads nothing");
    let actions = t.on_delta(v1::DeltaFrame {
        generation,
        ..delta_frame(to, "evt")
    });
    assert_eq!(actions.len(), usize::from(to > from));
    if to > from {
        t.applied("A", generation, to);
    }
}

#[test]
fn a_lagging_host_is_resumed_only_while_that_makes_progress() {
    let mut t = loading_at(1, 1024);
    install(&mut t);
    assert_eq!(reopened_after(&mut t, "overflow"), Some(1));
    for to in 2..6 {
        advance(&mut t, to - 1, to);
        assert_eq!(reopened_after(&mut t, "overflow"), Some(to));
    }
    advance(&mut t, 5, 5);
    assert_eq!(reopened_after(&mut t, "overflow"), None, "no progress");
    assert!(t.statuses()[0].applied_cursor.is_none());
}

#[test]
fn the_journal_resumes_after_a_lag_but_never_across_connections() {
    let mut t = loading_at(1, 1024);
    install(&mut t);
    t.interests.get_mut("A").unwrap().spec.collection = Collection::Activity;
    assert_eq!(reopened_after(&mut t, "overflow"), Some(1));
    assert_eq!(resumed_after(t.reconnect().pop()), (3, None));
}

#[test]
fn a_gap_the_log_may_not_cover_loads_again() {
    for reason in ["replay_unavailable", "replay_unscoped", "", "something new"] {
        let mut t = loading_at(1, 1024);
        assert_eq!(reopened_after(&mut t, reason), None, "loading: {reason}");
        let mut t = loading_at(1, 1024);
        install(&mut t);
        assert_eq!(reopened_after(&mut t, reason), None, "live: {reason}");
    }
}

#[test]
fn a_lag_during_a_load_keeps_the_load_and_what_it_buffered() {
    for (deltas, last) in [(vec![], 1), (vec![2, 3], 3)] {
        let mut t = loading_at(1, 1024);
        for cursor in &deltas {
            t.on_delta(delta_frame(*cursor, "evt"));
        }
        let lag = v1::GapFrame {
            interest_id: "A".into(),
            generation: 1,
            from_cursor: last,
            to_cursor: 90,
            reason: "overflow".into(),
        };
        assert!(t.on_gap(lag).is_empty(), "the load goes on");
        assert_eq!(install(&mut t), (last, deltas.len()));
        assert_eq!(
            resumed_after(t.resume_after_overflow("A", 1)),
            (2, Some(last))
        );
    }
}

#[test]
fn transcript_attachment_decoder_enforces_wave_4_caps() {
    assert_eq!(MAX_ATTACHMENTS_PER_ITEM, 16);
    assert_eq!(MAX_ATTACHMENT_METADATA_BYTES, 1_024);
    assert_eq!(MAX_TRANSCRIPT_ATTACHMENTS_BYTES, 16_384);
    assert_eq!(MAX_ATTACHMENT_ROW_BYTES, 1_536);

    let max_attachments: Vec<v1::Attachment> = (0..MAX_ATTACHMENTS_PER_ITEM)
        .map(|i| valid_attachment(&format!("att-{i}")))
        .collect();
    assert!(validate_transcript_attachments(&max_attachments).is_ok());
    let item = v1::TranscriptItem {
        attachments: max_attachments.clone(),
        ..Default::default()
    };
    assert_eq!(
        decode_transcript_attachments(&item).unwrap().len(),
        MAX_ATTACHMENTS_PER_ITEM
    );

    let mut too_many = max_attachments.clone();
    too_many.push(valid_attachment("att-16"));
    assert!(matches!(
        validate_transcript_attachments(&too_many),
        Err(ClientError::InvalidArgument(_))
    ));

    let mut max_spec = valid_attachment("att-max");
    let minimal_len = max_spec.encoded_len();
    max_spec.name = "n".repeat(MAX_ATTACHMENT_METADATA_BYTES - minimal_len);
    while max_spec.encoded_len() < MAX_ATTACHMENT_METADATA_BYTES {
        max_spec.name.push('n');
    }
    assert_eq!(max_spec.encoded_len(), MAX_ATTACHMENT_METADATA_BYTES);
    assert!(estimate_attachment_bytes(&max_spec) <= MAX_ATTACHMENT_ROW_BYTES);
    assert!(validate_transcript_attachments(std::slice::from_ref(&max_spec)).is_ok());

    let encoded = max_spec.encode_to_vec();
    assert_eq!(decode_attachment_proto(&encoded).unwrap(), max_spec);

    let oversized_wire = vec![0u8; MAX_ATTACHMENT_METADATA_BYTES + 1];
    assert!(matches!(
        decode_attachment_proto(&oversized_wire),
        Err(ClientError::InvalidArgument(message)) if message.contains("1025")
    ));

    let oversized_metadata = v1::Attachment {
        name: "n".repeat(MAX_ATTACHMENT_METADATA_BYTES),
        ..valid_attachment("att-big")
    };
    assert!(matches!(
        validate_transcript_attachments(std::slice::from_ref(&oversized_metadata)),
        Err(ClientError::InvalidArgument(_))
    ));

    let mut bad_sha = valid_attachment("att-sha");
    bad_sha.sha256 = "not-hex".into();
    assert!(matches!(
        validate_transcript_attachments(std::slice::from_ref(&bad_sha)),
        Err(ClientError::InvalidArgument(_))
    ));

    let duplicate = vec![valid_attachment("dup"), valid_attachment("dup")];
    assert!(matches!(
        validate_transcript_attachments(&duplicate),
        Err(ClientError::InvalidArgument(_))
    ));
}
