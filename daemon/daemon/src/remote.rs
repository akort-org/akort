//! Federation decisions of the mission crate, plus the peer calls that need a daemon.

pub use crate::bound::remote::{LoopbackPeer, deliver_peer_message};
pub use akort_daemon_mission::remote::{
    CHECKPOINT_KIND, INFERENCE_SLOT_RESOURCE, PAIRING_CODE_TTL_MS, PeerError, ROUTE_KINDS,
    RemotePeer, SlotLease, SlotReservation, TRANSFER_ACK_KIND, ToolCall, ToolExecutor, ToolOutcome,
    TransferReceipt, mission_checkpoint, mission_owner_epoch,
};
pub use akort_daemon_runtime::mesh::peer_envelope::{
    complete_peer_message, peer_message_key, verify_peer_envelope, verify_peer_envelope_signature,
};
