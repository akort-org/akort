//! The steps that the inspector's board shows; the simulated host starts without one that needs a design.

use akort_client::shadow::atlas::{NODE_LOCATION_STREAM, NODE_MAP_VIEW};

use super::{DesktopSession, ReceiptOutcome, classify_receipt};

const STEM: &str = "w2-inspector";
const UI_FILES: [(&str, &str); 2] = [
    (NODE_LOCATION_STREAM, "src/courier/StatusCard.tsx"),
    (NODE_MAP_VIEW, "src/map/MapView.tsx"),
];
const MAP_DESIGN: &str = "https://www.figma.com/design/atlas/Courier-map";
const MAP_DESIGN_SHA256: &str = "3f6b0c5e8a1d47929b0e6c4d2f7a8135c9e0b4d6f1a273859e4c0d7b6a5f2e18";

impl DesktopSession {
    /// Location stream waits for a design and Map view for a review. A real host is never written to.
    #[doc(hidden)]
    pub fn seed_design_capture(&mut self) {
        let Some(shadow) = self.shadow.clone() else {
            tracing::warn!(
                stem = STEM,
                "this board is only filled in on the simulated host; the page opens as it is"
            );
            return;
        };
        if !shadow.seed_step_files(&UI_FILES) {
            tracing::warn!(stem = STEM, "the demo plan lacks the steps of this board");
            return;
        }
        let receipt = self.read_from_host(STEM, async |store| {
            store
                .attach_design_external(NODE_MAP_VIEW, MAP_DESIGN, MAP_DESIGN_SHA256)
                .await
        });
        let Some(receipt) = receipt else {
            return;
        };
        match classify_receipt("capture design", &receipt) {
            ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {}
            ReceiptOutcome::Rejected(reason) | ReceiptOutcome::Failed(reason) => {
                tracing::warn!(stem = STEM, %reason, "the board's design was not attached");
            }
        }
    }
}
