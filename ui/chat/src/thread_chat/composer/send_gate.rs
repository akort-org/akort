//! Whether Send is enabled, and what it says.

/// What decides whether Send is enabled, and what it says.
pub(super) struct SendGate {
    pub(super) blocked: Option<&'static str>,
    pub(super) retry: Option<&'static str>,
    pub(super) is_submitting: bool,
    pub(super) is_reading: bool,
    pub(super) is_uploading: bool,
    pub(super) has_failed: bool,
    pub(super) steers: bool,
    pub(super) has_attachments: bool,
    pub(super) draft_is_blank: bool,
}

impl SendGate {
    pub(super) fn resolve(&self) -> (bool, &'static str) {
        if let Some(reason) = self.blocked {
            (self.retry.is_some(), reason)
        } else if let Some(hint) = self.retry {
            (true, hint)
        } else if self.is_submitting {
            (false, "Sending message…")
        } else if self.is_reading {
            (false, "Reading attachments…")
        } else if self.is_uploading {
            (false, "Uploading attachments…")
        } else if self.has_failed {
            (false, "Retry or remove failed attachments before sending")
        } else if self.steers && self.has_attachments {
            (false, "Steer doesn't support attachments")
        } else if !self.draft_is_blank {
            (true, "Send message")
        } else if self.has_attachments {
            (true, "Send attachments")
        } else {
            (false, "Type a message to send")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SendGate;

    const READY: SendGate = SendGate {
        blocked: None,
        retry: None,
        is_submitting: false,
        is_reading: false,
        is_uploading: false,
        has_failed: false,
        steers: false,
        has_attachments: false,
        draft_is_blank: false,
    };

    #[test]
    fn send_says_what_it_waits_for() {
        let staged = SendGate {
            has_attachments: true,
            ..READY
        };
        let cases = [
            (READY, true, "Send message"),
            (
                SendGate {
                    draft_is_blank: true,
                    ..READY
                },
                false,
                "Type a message to send",
            ),
            (
                SendGate {
                    draft_is_blank: true,
                    ..staged
                },
                true,
                "Send attachments",
            ),
            (
                SendGate {
                    steers: true,
                    ..staged
                },
                false,
                "Steer doesn't support attachments",
            ),
            (
                SendGate {
                    steers: true,
                    ..READY
                },
                true,
                "Send message",
            ),
            (
                SendGate {
                    has_failed: true,
                    ..staged
                },
                false,
                "Retry or remove failed attachments before sending",
            ),
            (
                SendGate {
                    is_submitting: true,
                    ..READY
                },
                false,
                "Sending message…",
            ),
            (
                SendGate {
                    retry: Some("again"),
                    is_submitting: true,
                    ..READY
                },
                true,
                "again",
            ),
            (
                SendGate {
                    blocked: Some("no thread"),
                    ..READY
                },
                false,
                "no thread",
            ),
        ];
        for (gate, enabled, tooltip) in cases {
            assert_eq!(gate.resolve(), (enabled, tooltip));
        }
    }
}
