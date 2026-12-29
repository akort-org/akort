//! Sign-ins that a capture shows on the simulated host.

use std::sync::Arc;

use akort_accounts::account_name::{NamedAccount, named_account};
use akort_client::{ClientError, continue_account_login_request};

use super::paste_code::{SignInLink, Stage};
use super::{Attempt, DesktopSession, NamedSignInPhase, Opened};
use crate::v1;

impl DesktopSession {
    /// Shows a capture a sign-in that stands at `phase`; the host is not asked for one.
    pub(crate) fn capture_named_sign_in(
        &mut self,
        provider: Arc<str>,
        account: NamedAccount,
        phase: NamedSignInPhase,
    ) {
        self.put_sign_in(provider, account, false, Attempt::Shown(phase));
    }

    /// Starts a sign-in on the simulated host, which then waits for its pasted code.
    pub(in crate::session) fn capture_waiting_sign_in(
        &mut self,
        stem: &str,
        provider: Arc<str>,
        name: &str,
    ) {
        let account = match named_account(&provider, name) {
            Ok(account) => account,
            Err(error) => {
                tracing::warn!(%provider, %error, "the capture has no sign-in to show");
                return;
            }
        };
        self.capture_waiting(stem, provider, account, false);
    }

    /// Like [`Self::capture_waiting_sign_in`], to an account the simulated host has.
    pub(in crate::session) fn capture_waiting_renewal(
        &mut self,
        stem: &str,
        provider: Arc<str>,
        source_id: &str,
    ) {
        let account = self.renewed_account(source_id);
        self.capture_waiting(stem, provider, account, true);
    }

    fn capture_waiting(
        &mut self,
        stem: &str,
        provider: Arc<str>,
        account: NamedAccount,
        renews: bool,
    ) {
        let waiting = self.read_from_host(stem, async |store| {
            let launched = match renews {
                true => {
                    store.launch_local_account_login(&account.account_id, &provider, None, None)
                }
                false => store.launch_named_account_login(&provider, &account.label),
            };
            let request_id = launched.await?.client_request_id;
            let target = v1::Target {
                environment_id: store.scope().environment_id.clone(),
                ..Default::default()
            };
            let request = continue_account_login_request(target, request_id.clone(), None)?;
            let told = store.client().continue_account_login(request).await?;
            let link = SignInLink::parse(told.sign_in_url);
            let link = link.ok_or_else(|| ClientError::NotFound("a sign-in page".into()))?;
            Ok((request_id, link))
        });
        let Some((request_id, link)) = waiting else {
            return;
        };
        let attempt_id = self.put_sign_in(provider, account, renews, Attempt::Starting);
        let mut opened = Opened::new(attempt_id, request_id);
        opened.stage = Some(Stage::AwaitingCode(link));
        opened.for_board = true;
        let mut shown = self.sign_ins_mut();
        if let Some(sign_in) = shown.find(|sign_in| sign_in.attempt_id == attempt_id) {
            sign_in.attempt = Attempt::Open(opened);
        }
    }

    pub(in crate::session) fn drop_captured_sign_ins(&mut self) {
        self.keep_sign_ins(|sign_in| match &sign_in.attempt {
            Attempt::Shown(_) => false,
            Attempt::Open(opened) => !opened.for_board,
            Attempt::Starting | Attempt::Refused(_) => true,
        });
    }
}
