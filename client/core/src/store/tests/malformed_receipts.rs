//! A malformed receipt in the event stream is counted and changes no command.

use crate::store::StoreSnapshot;
use crate::v1;
use crate::v1::event::Change;

#[test]
fn a_streamed_receipt_without_a_known_phase_is_rejected_and_counted() {
    let mut view = StoreSnapshot::default();
    for (count, phase) in [(1, None), (2, Some(99))] {
        let receipt = v1::Receipt {
            client_request_id: "request-1".into(),
            phase,
            ..Default::default()
        };
        assert!(view.try_apply_change(Change::Receipt(receipt)).is_err());
        assert_eq!(view.rejected_malformed_events, count);
        assert!(view.receipts.is_empty());
    }
}
