//! Device revocation: the `Device` row and its mesh key row change in one transaction.

use akort_proto::v1;

use crate::error::not_found;
use crate::ledger::bump;
use crate::storage::{Accepted, Decision, Tx};

pub fn revoke_device(tx: &mut Tx, request: &v1::RevokeDeviceRequest) -> Decision {
    let mut device = tx
        .get::<v1::Device>(&request.device_id)
        .cloned()
        .ok_or_else(not_found)?;
    device.revoked = true;
    super::revoke_device_key(tx, &request.device_id)?;
    let rev = bump(&mut device.r#ref);
    let result = device.r#ref.clone();
    tx.put(device);
    Ok(Accepted::completed(rev, result))
}
