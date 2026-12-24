use std::collections::BTreeSet;

use akort_proto::v1;
use prost::Message;

use crate::error::invalid;

/// Cap on inline `CompactPlanRequest.selection`; larger selections go through a staged `selection_ref`.
pub const MAX_COMPACT_SELECTION: usize = 4096;

fn try_decode_preconditions(bytes: &[u8]) -> Option<Vec<v1::NodeRevisionPrecondition>> {
    let mut slice = bytes;
    let mut rows = Vec::new();
    while !slice.is_empty() {
        let row = v1::NodeRevisionPrecondition::decode_length_delimited(&mut slice).ok()?;
        if row.node_id.is_empty() || row.node_id.contains('\n') || row.node_id.contains('\r') {
            return None;
        }
        rows.push(row);
    }
    (!rows.is_empty()).then_some(rows)
}

#[doc(hidden)]
pub fn decode_run_selection_bytes(
    bytes: &[u8],
) -> Result<(BTreeSet<String>, Option<Vec<v1::NodeRevisionPrecondition>>), crate::error::Rejection>
{
    if let Some(preconditions) = try_decode_preconditions(bytes) {
        let ids = preconditions
            .iter()
            .map(|item| item.node_id.clone())
            .collect();
        return Ok((ids, Some(preconditions)));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    let ids = text
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect();
    Ok((ids, None))
}
