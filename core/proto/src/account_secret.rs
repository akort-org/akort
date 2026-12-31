// SPDX-License-Identifier: AGPL-3.0-only

//! `Debug` for `StoreAccountSecretRequest` so no log can show secret bytes.

use std::fmt;

use crate::v1;

const REDACTED: &str = "[REDACTED]";

impl fmt::Debug for v1::StoreAccountSecretRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = self.kind.map(v1::AccountSecretKind::try_from);
        f.debug_struct("StoreAccountSecretRequest")
            .field("provider_key", &self.provider_key)
            .field("source_id", &self.source_id)
            .field("kind", &kind)
            .field("secret", &REDACTED)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_secret_bytes() {
        let raw = b"sk-ant-sekret-98765";
        let request = v1::StoreAccountSecretRequest {
            provider_key: "claude".into(),
            source_id: "acct-1".into(),
            kind: Some(v1::AccountSecretKind::Client as i32),
            secret: raw.to_vec(),
        };
        let byte_list = format!("{raw:?}");
        let first_pair = format!("{}, {}", raw[0], raw[1]);
        for shown in [format!("{request:?}"), format!("{request:#?}")] {
            assert!(!shown.contains("sekret"), "{shown}");
            assert!(!shown.contains("sk-ant"), "{shown}");
            assert!(!shown.contains(&byte_list), "{shown}");
            assert!(!shown.contains(&first_pair), "{shown}");
            for byte in raw {
                assert!(!shown.contains(&byte.to_string()), "{shown}");
            }
            assert!(
                shown.contains(REDACTED)
                    && shown.contains("claude")
                    && shown.contains("acct-1")
                    && shown.contains("Client"),
                "{shown}"
            );
        }
    }
}
