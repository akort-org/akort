// SPDX-License-Identifier: AGPL-3.0-only

//! `Debug` for the messages that carry a sign-in code or link, so no log can show one.

use std::fmt;

use crate::v1;

const REDACTED: &str = "[REDACTED]";

impl fmt::Debug for v1::ContinueAccountLoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContinueAccountLoginRequest")
            .field("target", &self.target)
            .field("client_request_id", &self.client_request_id)
            .field("code", &self.code.as_ref().map(|_| REDACTED))
            .finish()
    }
}

impl fmt::Debug for v1::ContinueAccountLoginResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let url = if self.sign_in_url.is_empty() {
            ""
        } else {
            REDACTED
        };
        let state = self.state.map(v1::AccountLoginState::try_from);
        f.debug_struct("ContinueAccountLoginResponse")
            .field("state", &state)
            .field("sign_in_url", &url)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_shows_that_there_is_a_code_but_not_the_code() {
        let request = v1::ContinueAccountLoginRequest {
            client_request_id: "req-1".into(),
            code: Some("4/sekret".into()),
            ..Default::default()
        };
        for shown in [format!("{request:?}"), format!("{request:#?}")] {
            assert!(!shown.contains("sekret"), "{shown}");
            assert!(
                shown.contains(REDACTED) && shown.contains("req-1"),
                "{shown}"
            );
        }
        let polled = format!("{:?}", v1::ContinueAccountLoginRequest::default());
        assert!(polled.contains("code: None"), "{polled}");
    }

    #[test]
    fn debug_shows_the_state_but_not_the_link() {
        let response = v1::ContinueAccountLoginResponse {
            state: Some(v1::AccountLoginState::AwaitingCode as i32),
            sign_in_url: "https://accounts.example/sekret".into(),
        };
        for shown in [format!("{response:?}"), format!("{response:#?}")] {
            assert!(!shown.contains("accounts.example"), "{shown}");
            assert!(
                shown.contains(REDACTED) && shown.contains("AwaitingCode"),
                "{shown}"
            );
        }
        let empty = format!("{:?}", v1::ContinueAccountLoginResponse::default());
        assert!(!empty.contains(REDACTED), "{empty}");
    }
}
