//! Shared helpers for the integration suites: keys, signed bodies and a WebSocket client.
#![allow(dead_code)]

use coordination_server::crypto;
use coordination_server::crypto::PushOp;
use coordination_server::tunnel::relay_signing_message;
use coordination_server::wire::{Platform, PrivacyMode, RelayFrame, WakeKind};
use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};

pub use coordination_server::testing::TEST_START_MS;

pub fn signing_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

pub fn pub_b64(key: &SigningKey) -> String {
    crypto::b64_encode(key.verifying_key().as_bytes())
}

pub fn node_id(key: &SigningKey) -> String {
    crypto::node_id_from_pub(key.verifying_key().as_bytes())
}

pub fn sign(key: &SigningKey, message: &str) -> String {
    crypto::b64_encode(&key.sign(message.as_bytes()).to_bytes())
}

pub fn mutation_json(
    op: PushOp,
    key: &SigningKey,
    environment_id: &str,
    push_token: &str,
    privacy_mode: PrivacyMode,
    issued_at_ms: u64,
) -> Value {
    let message = crypto::push_mutation_message(
        op,
        environment_id,
        Platform::Test,
        push_token,
        privacy_mode,
        issued_at_ms,
    );
    json!({
        "environment_id": environment_id,
        "platform": "test",
        "push_token": push_token,
        "privacy_mode": privacy_mode.as_str(),
        "sender_pub_b64": pub_b64(key),
        "issued_at_ms": issued_at_ms,
        "sig_b64": sign(key, &message),
    })
}

pub fn registration_json(
    key: &SigningKey,
    environment_id: &str,
    push_token: &str,
    privacy_mode: PrivacyMode,
    issued_at_ms: u64,
) -> Value {
    mutation_json(
        PushOp::Register,
        key,
        environment_id,
        push_token,
        privacy_mode,
        issued_at_ms,
    )
}

/// Returns the signed `X-Akort-Sig` value for a wakeup.
pub fn wakeup_sig(
    key: &SigningKey,
    environment_id: &str,
    kind: WakeKind,
    opaque_nonce: &str,
) -> String {
    sign(
        key,
        &crypto::wakeup_message(environment_id, kind, opaque_nonce),
    )
}

pub fn wakeup_json(environment_id: &str, kind: WakeKind, opaque_nonce: &str) -> Value {
    json!({
        "environment_id": environment_id,
        "wake_kind": kind.as_str(),
        "opaque_nonce": opaque_nonce,
    })
}

pub fn enroll_json(
    env: &SigningKey,
    operator: &SigningKey,
    nonce_b64: &str,
    issued_at_ms: u64,
) -> Value {
    let (ns, operator_pub) = (node_id(env), pub_b64(operator));
    let message = crypto::enroll_message_v2(&ns, &operator_pub, issued_at_ms, nonce_b64);
    json!({
        "env_pub_b64": pub_b64(env),
        "operator_pub_b64": operator_pub,
        "issued_at_ms": issued_at_ms,
        "nonce_b64": nonce_b64,
        "sig_b64": sign(env, &message),
    })
}

pub fn revocation_json(
    key: &SigningKey,
    ns: &str,
    environment_id: &str,
    device_id: &str,
    issued_at_ms: u64,
    nonce_b64: &str,
) -> Value {
    let message =
        crypto::revocation_message_v2(ns, environment_id, device_id, issued_at_ms, nonce_b64);
    json!({
        "environment_id": environment_id,
        "device_id": device_id,
        "operator_pub_b64": pub_b64(key),
        "issued_at_ms": issued_at_ms,
        "nonce_b64": nonce_b64,
        "signature_b64": sign(key, &message),
    })
}

pub fn data_frame(
    source: &str,
    dest: &str,
    session_id: &str,
    ciphertext: &[u8],
    timestamp_ms: u64,
) -> Value {
    json!({
        "type": "data",
        "source_id": source,
        "dest_id": dest,
        "session_id": session_id,
        "byte_len": ciphertext.len(),
        "timestamp_ms": timestamp_ms,
        "ciphertext_b64": crypto::b64_encode(ciphertext),
    })
}

pub fn signal_frame(
    source: &str,
    dest: &str,
    session_id: &str,
    kind: &str,
    ciphertext: &[u8],
    timestamp_ms: u64,
) -> Value {
    json!({
        "type": "signal",
        "source_id": source,
        "dest_id": dest,
        "session_id": session_id,
        "timestamp_ms": timestamp_ms,
        "kind": kind,
        "ciphertext_b64": crypto::b64_encode(ciphertext),
    })
}

/// `X-Akort-Node-Sig` value for a `data`/`signal` frame JSON, built by the production v2 helper.
pub fn relay_sig(key: &SigningKey, frame: &Value) -> String {
    let parsed: RelayFrame = serde_json::from_value(frame.clone()).unwrap();
    let ciphertext = crypto::b64_decode(parsed.ciphertext_b64()).unwrap();
    sign(key, &relay_signing_message(&parsed, &ciphertext))
}

pub trait WsConn:
    futures_util::Stream<Item = Result<awc::ws::Frame, awc::error::WsProtocolError>>
    + futures_util::Sink<awc::ws::Message, Error = awc::error::WsProtocolError>
    + Unpin
{
}

impl<T> WsConn for T where
    T: futures_util::Stream<Item = Result<awc::ws::Frame, awc::error::WsProtocolError>>
        + futures_util::Sink<awc::ws::Message, Error = awc::error::WsProtocolError>
        + Unpin
{
}

/// Next text frame as JSON; pings and pongs are skipped.
pub async fn next_frame<C: WsConn>(conn: &mut C) -> Value {
    loop {
        match conn.next().await.unwrap().unwrap() {
            awc::ws::Frame::Text(bytes) => return serde_json::from_slice(&bytes).unwrap(),
            awc::ws::Frame::Ping(_) | awc::ws::Frame::Pong(_) => {}
            other => panic!("unexpected frame {other:?}"),
        }
    }
}

/// Next relayed `data`/`signal` frame without acking it: `(seq, frame minus seq)`.
pub async fn next_unacked<C: WsConn>(conn: &mut C) -> (u64, Value) {
    let mut frame = next_frame(conn).await;
    let seq = frame
        .as_object_mut()
        .and_then(|o| o.remove("seq"))
        .and_then(|s| s.as_u64())
        .unwrap_or_else(|| panic!("relayed frame without seq: {frame}"));
    (seq, frame)
}

pub async fn ack<C: WsConn>(conn: &mut C, seq: u64) {
    send_json(conn, &json!({ "type": "ack", "seq": seq })).await;
}

/// Next relayed frame, acked; returns it without the server-added `seq`.
pub async fn next_relayed<C: WsConn>(conn: &mut C) -> Value {
    let (seq, frame) = next_unacked(conn).await;
    ack(conn, seq).await;
    frame
}

pub async fn next_close<C: WsConn>(conn: &mut C) -> Option<u16> {
    loop {
        match conn.next().await? {
            Ok(awc::ws::Frame::Close(reason)) => return reason.map(|r| u16::from(r.code)),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
}

pub async fn send_json<C: WsConn>(conn: &mut C, value: &Value) {
    conn.send(awc::ws::Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

/// Completes challenge → hello → welcome; returns the connection and the welcome frame.
pub async fn connect(
    srv: &mut actix_test::TestServer,
    key: &SigningKey,
    environment_id: &str,
) -> (impl WsConn + use<>, Value) {
    let mut conn = srv.ws_at("/v1/tunnel").await.unwrap();
    let challenge = next_frame(&mut conn).await;
    assert_eq!(challenge["type"], "challenge");
    let nonce = challenge["nonce_b64"].as_str().unwrap();
    let message = crypto::tunnel_hello_message(nonce, environment_id);
    send_json(
        &mut conn,
        &json!({
            "type": "hello",
            "node_pub_b64": pub_b64(key),
            "environment_id": environment_id,
            "sig_b64": sign(key, &message),
        }),
    )
    .await;
    let welcome = next_frame(&mut conn).await;
    assert_eq!(welcome["type"], "welcome");
    (conn, welcome)
}
