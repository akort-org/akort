//! Design-pin steer payload formatting, target resolution, dispatch and bounded artifact collection.

use akort_client::ClientError;
use gpui::{App, Context};
use tokio_stream::StreamExt;

use super::model::{Bounds, LayerKind};
use crate::v1;
use akort_ui_session::session::{AgentTarget, DesktopSession, Followed, Retry};

const DEFAULT_PIN_NOTE: &str = "Inspect pinned area";

#[derive(Debug, Clone, PartialEq)]
pub struct DesignPin {
    pub node_id: String,
    pub artifact_id: String,
    pub artifact_revision: u64,
    pub content_digest: String,
    pub artboard_id: String,
    pub layer_id: Option<String>,
    pub layer_kind: Option<LayerKind>,
    pub x: f64,
    pub y: f64,
    pub layer_bounds: Option<Bounds>,
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinDispatchMode {
    SteerActiveTurn,
    QueueMessage,
}

fn format_number(v: f64) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    format!("{v}")
}

fn format_point(x: f64, y: f64) -> String {
    format!("({}, {})", format_number(x), format_number(y))
}

fn format_bounds(bounds: Bounds) -> String {
    format!(
        "({}, {}, {}, {})",
        format_number(bounds.x),
        format_number(bounds.y),
        format_number(bounds.width),
        format_number(bounds.height)
    )
}

pub fn format_pin_steer_payload(pin: &DesignPin) -> String {
    let mut lines = Vec::new();
    lines.push("[design-pin]".to_owned());
    lines.push(format!("node={}", pin.node_id));
    lines.push(format!("artifact={}", pin.artifact_id));
    lines.push(format!("rev={}", pin.artifact_revision));
    lines.push(format!("digest={}", pin.content_digest));
    lines.push(format!("artboard={}", pin.artboard_id));
    if let Some(layer_id) = &pin.layer_id {
        let kind = pin
            .layer_kind
            .map(|kind| kind.label().to_ascii_lowercase())
            .unwrap_or_else(|| "layer".to_owned());
        lines.push(format!("layer={layer_id} ({kind})"));
    }
    lines.push(format!("point={}", format_point(pin.x, pin.y)));
    if let Some(bounds) = pin.layer_bounds {
        lines.push(format!("bounds={}", format_bounds(bounds)));
    }
    let note = pin.note.trim();
    lines.push(if note.is_empty() {
        DEFAULT_PIN_NOTE.to_owned()
    } else {
        note.to_owned()
    });
    lines.join("\n")
}

pub fn resolve_pin_agent_target(session: &DesktopSession, node_id: &str) -> Option<AgentTarget> {
    let owner = session
        .snapshot
        .plan_nodes
        .get(node_id)
        .map(|node| node.owner.as_str())
        .filter(|owner| !owner.is_empty())
        .and_then(|owner| session.resolve_agent_target(owner));
    owner
        .or_else(|| {
            session
                .composer_target_agent_id()
                .and_then(|agent_id| session.resolve_agent_target(&agent_id))
        })
        .or_else(|| {
            session
                .coordinator_agent_id()
                .and_then(|agent_id| session.resolve_agent_target(&agent_id))
        })
}

/// Sends the pin to the owning agent; `on_done` learns whether the backend accepted it.
pub fn dispatch_pin_steer(
    session: &mut DesktopSession,
    pin: &DesignPin,
    cx: &mut Context<DesktopSession>,
    on_done: impl FnOnce(&mut DesktopSession, Result<(), String>, &mut Context<DesktopSession>)
    + 'static,
) -> Result<PinDispatchMode, &'static str> {
    follow_pin(session, pin, |_| {}, cx, on_done).map(|(mode, _)| mode)
}

/// Like [`dispatch_pin_steer`], with the retry and the callback of a note that gets no answer.
pub(super) fn follow_pin(
    session: &DesktopSession,
    pin: &DesignPin,
    on_waiting: impl Fn(&mut App) + Clone + 'static,
    cx: &mut Context<DesktopSession>,
    on_done: impl FnOnce(&mut DesktopSession, Result<(), String>, &mut Context<DesktopSession>)
    + 'static,
) -> Result<(PinDispatchMode, Retry), &'static str> {
    let Some(target) = resolve_pin_agent_target(session, &pin.node_id) else {
        return Err("no agent target for design pin");
    };
    let payload = format_pin_steer_payload(pin);
    let (mode, steer) = match session.current_turn(&target.thread_id) {
        Some(turn) => {
            let method = if session.composer_steer_native {
                v1::SteerMethod::SendNow
            } else {
                v1::SteerMethod::SafeRestart
            };
            (PinDispatchMode::SteerActiveTurn, Some((turn, method)))
        }
        None => (PinDispatchMode::QueueMessage, None),
    };
    let request = Followed::message(&target, payload, steer);
    let retry = session.follow_request("send design note", request, on_waiting, cx, on_done);
    Ok((mode, retry))
}

pub async fn collect_artifact_bytes(
    mut stream: akort_client::ArtifactStream,
    max_bytes: usize,
) -> Result<Vec<u8>, akort_client::ClientError> {
    let mut buf = Vec::new();
    let mut declared_total: Option<u64> = None;
    let mut saw_final = false;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let total = chunk.total_bytes;
        if total > max_bytes as u64 {
            return Err(ClientError::InvalidArgument(format!(
                "artifact is {total} bytes; cap is {max_bytes}"
            )));
        }
        match declared_total {
            None => declared_total = Some(total),
            Some(previous) if previous != total => {
                return Err(ClientError::IncompatibleProtocol(format!(
                    "artifact total_bytes changed from {previous} to {total}"
                )));
            }
            Some(_) => {}
        }
        let expected_offset = buf.len() as u64;
        if chunk.offset != expected_offset {
            return Err(ClientError::IncompatibleProtocol(format!(
                "artifact chunk offset {} but {expected_offset} bytes received",
                chunk.offset
            )));
        }
        let next_len = expected_offset
            .checked_add(chunk.data.len() as u64)
            .ok_or_else(|| {
                ClientError::IncompatibleProtocol("artifact size overflow".to_owned())
            })?;
        if next_len > max_bytes as u64 || next_len > total {
            return Err(ClientError::IncompatibleProtocol(format!(
                "artifact bytes {next_len} exceed declared {total} (cap {max_bytes})"
            )));
        }
        buf.extend_from_slice(&chunk.data);
        if chunk.final_chunk {
            if next_len != total {
                return Err(ClientError::IncompatibleProtocol(format!(
                    "final artifact chunk at {next_len} of {total} bytes"
                )));
            }
            saw_final = true;
            break;
        }
    }
    if !saw_final {
        return Err(ClientError::IncompatibleProtocol(
            "artifact stream ended without final_chunk".to_owned(),
        ));
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use akort_client::shadow::atlas::{
        AGENT_COORDINATOR, AGENT_MAP_VIEW, AGENT_QUALITY, ENV_LOCAL, NODE_MAP_VIEW,
    };
    use akort_client::{AkortStore, BackendMode, DeviceScope, connect, v1};
    use gpui::{AppContext as _, TestAppContext};

    use super::*;
    use akort_ui_session::session::{DesktopSession, bootstrap_store};

    fn sample_pin() -> DesignPin {
        DesignPin {
            node_id: "node-map-view".to_owned(),
            artifact_id: "art-1".to_owned(),
            artifact_revision: 3,
            content_digest: "abc123".to_owned(),
            artboard_id: "board-1".to_owned(),
            layer_id: Some("title".to_owned()),
            layer_kind: Some(LayerKind::Text),
            x: 12.5,
            y: -0.0,
            layer_bounds: Some(Bounds {
                x: 10.0,
                y: 20.0,
                width: 100.0,
                height: 24.0,
            }),
            note: "  Fix the title weight  ".to_owned(),
        }
    }

    #[test]
    fn pin_payload_is_deterministic_and_structured() {
        let pin = sample_pin();
        let payload = format_pin_steer_payload(&pin);
        assert_eq!(
            payload,
            "[design-pin]\nnode=node-map-view\nartifact=art-1\nrev=3\ndigest=abc123\nartboard=board-1\nlayer=title (text)\npoint=(12.5, 0)\nbounds=(10, 20, 100, 24)\nFix the title weight"
        );
        assert_eq!(format_pin_steer_payload(&pin), payload);

        let minimal = DesignPin {
            layer_id: None,
            layer_kind: None,
            layer_bounds: None,
            note: "   ".to_owned(),
            ..pin
        };
        let minimal_payload = format_pin_steer_payload(&minimal);
        assert!(!minimal_payload.contains("layer="));
        assert!(!minimal_payload.contains("bounds="));
        assert!(
            minimal_payload.ends_with("\nInspect pinned area"),
            "{minimal_payload}"
        );
    }

    fn chunk(
        offset: u64,
        data: &[u8],
        total: u64,
        final_chunk: bool,
    ) -> Result<v1::ArtifactChunk, ClientError> {
        Ok(v1::ArtifactChunk {
            offset,
            data: data.to_vec(),
            final_chunk,
            total_bytes: total,
            sha256: "a".repeat(64),
        })
    }

    fn stream(chunks: Vec<Result<v1::ArtifactChunk, ClientError>>) -> akort_client::ArtifactStream {
        Box::pin(tokio_stream::iter(chunks))
    }

    #[tokio::test]
    async fn collect_artifact_bytes_accepts_streamed_bytes_under_cap() {
        let bytes = b"hello world".to_vec();
        let total = bytes.len() as u64;
        let result = collect_artifact_bytes(
            stream(vec![
                chunk(0, &bytes[..5], total, false),
                chunk(5, &bytes[5..], total, true),
            ]),
            64,
        )
        .await
        .expect("collected");
        assert_eq!(result, bytes);

        let empty = collect_artifact_bytes(stream(vec![chunk(0, b"", 0, true)]), 64)
            .await
            .expect("empty artifact");
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn collect_artifact_bytes_rejects_over_cap_and_truncation() {
        let bytes = b"hello world".to_vec();
        let total = bytes.len() as u64;
        let over_declared =
            collect_artifact_bytes(stream(vec![chunk(0, &bytes, total, true)]), 4).await;
        assert!(matches!(
            over_declared,
            Err(ClientError::InvalidArgument(_))
        ));

        let truncated =
            collect_artifact_bytes(stream(vec![chunk(0, &bytes[..5], total, false)]), 64).await;
        assert!(matches!(
            truncated,
            Err(ClientError::IncompatibleProtocol(_))
        ));

        let changed_total = collect_artifact_bytes(
            stream(vec![
                chunk(0, &bytes[..5], total, false),
                chunk(5, &bytes[5..], total + 1, true),
            ]),
            64,
        )
        .await;
        assert!(matches!(
            changed_total,
            Err(ClientError::IncompatibleProtocol(_))
        ));

        let wrong_offset = collect_artifact_bytes(
            stream(vec![
                chunk(0, &bytes[..5], total, false),
                chunk(6, &bytes[5..], total, true),
            ]),
            64,
        )
        .await;
        assert!(matches!(
            wrong_offset,
            Err(ClientError::IncompatibleProtocol(_))
        ));

        let overflow =
            collect_artifact_bytes(stream(vec![chunk(0, &bytes[..5], 3, true)]), 64).await;
        assert!(matches!(
            overflow,
            Err(ClientError::IncompatibleProtocol(_))
        ));

        let peer_error = collect_artifact_bytes(
            stream(vec![Err(ClientError::Transport("reset".to_owned()))]),
            64,
        )
        .await;
        assert!(matches!(peer_error, Err(ClientError::Transport(_))));
    }

    #[gpui::test]
    fn pin_target_resolution_and_dispatch_against_shadow(cx: &mut TestAppContext) {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow)
                .await
                .expect("shadow backend connects");
            let store = AkortStore::new(
                connected.client,
                DeviceScope {
                    environment_id: ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            )
        });

        session.read_with(cx, |s, _| {
            let owner_target =
                resolve_pin_agent_target(s, NODE_MAP_VIEW).expect("owner target resolves");
            assert_eq!(owner_target.agent_id, AGENT_MAP_VIEW);
            assert!(!owner_target.thread_id.is_empty());
        });
        session.update(cx, |s, _| {
            s.selected_agent_id = Some(AGENT_QUALITY.to_owned())
        });
        session.read_with(cx, |s, _| {
            assert_eq!(
                resolve_pin_agent_target(s, "unknown-node").map(|t| t.agent_id),
                Some(AGENT_QUALITY.to_owned())
            );
        });
        session.update(cx, |s, _| s.selected_agent_id = None);
        session.read_with(cx, |s, _| {
            assert_eq!(
                resolve_pin_agent_target(s, "unknown-node").map(|t| t.agent_id),
                Some(AGENT_COORDINATOR.to_owned())
            );
        });

        // Force no active turn for the owner so the pin queues instead of steering.
        session.update(cx, |s, _| {
            s.snapshot = Arc::new(akort_client::StoreSnapshot {
                transcript: Arc::new(Default::default()),
                ..(*s.snapshot).clone()
            });
        });
        let pin = DesignPin {
            node_id: NODE_MAP_VIEW.to_owned(),
            ..sample_pin()
        };
        let mode = session.update(cx, |s, cx| dispatch_pin_steer(s, &pin, cx, |_, _, _| {}));
        assert_eq!(mode, Ok(PinDispatchMode::QueueMessage));

        // The coordinator has an active turn in the shadow transcript, so steer lands inline.
        let live = store.snapshot();
        session.update(cx, |s, _| {
            s.selected_agent_id = Some(AGENT_COORDINATOR.to_owned());
            s.snapshot = live;
        });
        session.read_with(cx, |s, _| {
            assert!(s.current_turn("thread-coordinator").is_some());
        });
        let coordinator_pin = DesignPin {
            node_id: "unknown-node".to_owned(),
            ..sample_pin()
        };
        let mode = session.update(cx, |s, cx| {
            dispatch_pin_steer(s, &coordinator_pin, cx, |_, _, _| {})
        });
        assert_eq!(mode, Ok(PinDispatchMode::SteerActiveTurn));

        // With no resolvable agent, dispatch rejects instead of dropping the pin.
        session.update(cx, |s, _| {
            s.selected_agent_id = None;
            s.snapshot = Arc::new(akort_client::StoreSnapshot {
                agents: Arc::new(Default::default()),
                missions: Arc::new(Default::default()),
                plan_nodes: Arc::new(Default::default()),
                ..(*s.snapshot).clone()
            });
        });
        session.read_with(cx, |s, _| {
            assert!(resolve_pin_agent_target(s, "unused").is_none());
        });
        store.close();
    }
}
