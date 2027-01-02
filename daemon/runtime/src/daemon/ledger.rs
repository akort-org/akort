use akort_proto::v1;

use crate::staging;

/// A command field rewritten only in the stored copy of its request bytes.
pub(super) trait LedgerRedact {
    fn redact(&mut self);
}

impl LedgerRedact for Vec<u8> {
    fn redact(&mut self) {
        *self = staging::digest(self).into_bytes();
    }
}

impl LedgerRedact for v1::ConfigValue {
    fn redact(&mut self) {
        use v1::config_value::Value;
        if let Some(Value::Plain(value) | Value::SecretRef(value)) = &mut self.value {
            *value = staging::digest(value.as_bytes());
        }
    }
}

/// The one scrubber for secret-bearing wire strings; every `redact` impl for them routes here.
/// It drops the whole value: partial URL parsing kept leaking credentials through parser quirks.
pub(crate) mod ledger_scrub {
    pub const REDACTED: &str = "<redacted>";

    pub fn field(value: &mut String) {
        REDACTED.clone_into(value);
    }
}

impl LedgerRedact for String {
    fn redact(&mut self) {
        ledger_scrub::field(self);
    }
}

impl LedgerRedact for Option<String> {
    fn redact(&mut self) {
        if let Some(value) = self.as_mut() {
            ledger_scrub::field(value);
        }
    }
}

/// The typed words of an answer; an option or an approval has none.
impl LedgerRedact for Option<v1::RequestAnswer> {
    fn redact(&mut self) {
        use v1::request_answer::Answer;
        if let Some(Answer::CustomRef(typed)) = self.as_mut().and_then(|it| it.answer.as_mut()) {
            ledger_scrub::field(&mut typed.id);
        }
    }
}

impl LedgerRedact for Option<v1::UpdatePolicy> {
    fn redact(&mut self) {
        if let Some(policy) = self.as_mut() {
            policy.manifest_url.redact();
        }
    }
}

impl LedgerRedact for Option<v1::AccountSource> {
    fn redact(&mut self) {
        if let Some(source) = self.as_mut() {
            source.secret_ref.iter_mut().for_each(ledger_scrub::field);
            source.base_url.iter_mut().for_each(ledger_scrub::field);
            source
                .client_key_ref
                .iter_mut()
                .for_each(ledger_scrub::field);
        }
    }
}

impl LedgerRedact for Option<v1::LaneAttestation> {
    fn redact(&mut self) {
        let Some(attestation) = self.as_mut() else {
            return;
        };
        ledger_scrub::field(&mut attestation.diffstat);
        if let Some(evidence) = attestation.red_before_green.as_mut() {
            ledger_scrub::field(&mut evidence.test_command);
            ledger_scrub::field(&mut evidence.red_excerpt);
            ledger_scrub::field(&mut evidence.green_excerpt);
            evidence.test_ids.iter_mut().for_each(ledger_scrub::field);
        }
    }
}

impl LedgerRedact for Option<v1::attach_design_request::Source> {
    fn redact(&mut self) {
        if let Some(v1::attach_design_request::Source::ExternalRef(external)) = self {
            ledger_scrub::field(external);
        }
    }
}

impl LedgerRedact for Option<v1::McpServerConfig> {
    fn redact(&mut self) {
        use v1::mcp_server_config::Transport;
        match self.as_mut().and_then(|config| config.transport.as_mut()) {
            Some(Transport::Stdio(stdio)) => stdio
                .args
                .iter_mut()
                .chain(stdio.env.values_mut())
                .for_each(LedgerRedact::redact),
            Some(Transport::Http(http)) => http.headers.values_mut().for_each(LedgerRedact::redact),
            None => {}
        }
    }
}
