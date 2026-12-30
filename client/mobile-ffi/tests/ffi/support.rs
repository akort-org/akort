//! The two calls an app makes for one tap.

use akort_mobile_ffi::{MobileError, MobileReceipt, MobileSession};

pub(super) trait QueueMessage {
    fn queue_message_fenced(
        &self,
        environment_id: String,
        thread_id: String,
        text: String,
        client_request_id: String,
    ) -> Result<MobileReceipt, MobileError>;
}

impl QueueMessage for MobileSession {
    fn queue_message_fenced(
        &self,
        environment_id: String,
        thread_id: String,
        text: String,
        client_request_id: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.queue_draft(
            environment_id.clone(),
            thread_id,
            text,
            client_request_id.clone(),
        )?;
        self.deliver_draft(environment_id, client_request_id)
    }
}
