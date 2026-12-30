use akort_proto::v1;
use prost::Message;

use crate::error::invalid;

/// Cap on inline `CompactPlanRequest.selection`; larger selections go through a staged `selection_ref`.
pub const MAX_COMPACT_SELECTION: usize = 4096;

/// The nodes of a staged `RunSelection`: length-delimited `NodeRevisionPrecondition` rows, at least one, each naming a node.
#[doc(hidden)]
pub fn decode_run_selection_bytes(
    mut bytes: &[u8],
) -> Result<Vec<v1::NodeRevisionPrecondition>, crate::error::Rejection> {
    let mut rows = Vec::new();
    while !bytes.is_empty() {
        let row = v1::NodeRevisionPrecondition::decode_length_delimited(&mut bytes)
            .map_err(|_| invalid())?;
        if row.node_id.is_empty() || row.node_id.contains(['\n', '\r']) {
            return Err(invalid());
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return Err(invalid());
    }
    Ok(rows)
}
