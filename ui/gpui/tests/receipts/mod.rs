//! The receipts that scripted hosts answer with.

use akort_client::v1;

/// `receipt` under the id of the request it answers, as a host sends it.
pub fn echoed(meta: Option<v1::CommandMeta>, receipt: v1::Receipt) -> v1::Receipt {
    v1::Receipt {
        client_request_id: meta.expect("a bound command").client_request_id,
        ..receipt
    }
}
