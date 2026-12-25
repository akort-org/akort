//! New sign-ins to accounts that are there already, for a provider whose sign-in takes a pasted code.

use std::sync::Arc;

use akort_proto::account_name::NamedAccount;
use gpui::Context;

use super::paste_code::{Failure, Stage, takes_pasted_code};
use super::{DesktopSession, NamedSignIn, NamedSignInPhase, account_label};
use crate::providers::descriptor;

impl NamedSignIn {
    /// `text`, and for a renewal that nothing happened to the account.
    pub(super) fn with_account(&self, text: String) -> String {
        match self.renews {
            true => still_there(text, &self.account.label),
            false => text,
        }
    }

    pub(super) fn failure_text(&self, why: Failure, title: &str) -> String {
        self.with_account(why.text(title, self.renews))
    }

    pub(super) fn stage_phase(
        &self,
        stage: &Stage,
        title: impl FnOnce() -> String,
    ) -> NamedSignInPhase {
        match stage {
            Stage::Preparing | Stage::EndedEarly => NamedSignInPhase::Preparing,
            Stage::AwaitingCode(_) => NamedSignInPhase::AwaitingCode,
            Stage::Finishing => NamedSignInPhase::Finishing,
            Stage::Failed(why) => NamedSignInPhase::Failed {
                message: self.failure_text(*why, &title()),
            },
        }
    }
}

pub(super) fn still_there(text: String, name: &str) -> String {
    format!("{text} The account {name} is still here.")
}

/// What a renewal says when its account got the login of someone else and the host turned it off.
#[doc(hidden)]
pub fn turned_off(why: &str, name: &str) -> String {
    format!(
        "{why} The account {name} was turned off. Sign in again with the right person, then turn it on."
    )
}

impl DesktopSession {
    /// Signs in to the account `source_id` again and says whether it did; only a provider that takes a pasted code is renewed here.
    pub fn start_renewal(
        &mut self,
        provider: &str,
        source_id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if !takes_pasted_code(&self.snapshot, provider) {
            return false;
        }
        let key = descriptor(&self.snapshot, provider).map(|d| d.provider_key.as_str().into());
        let provider: Arc<str> = key.unwrap_or_else(|| provider.into());
        let account = self.renewed_account(source_id);
        let rpc = self
            .store
            .launch_local_account_login(source_id, &provider, None, None);
        self.start_sign_in(provider, account, true, rpc, cx);
        true
    }

    pub(super) fn renewed_account(&self, source_id: &str) -> NamedAccount {
        let source = self.snapshot.account_sources.get(source_id);
        NamedAccount {
            label: account_label(&self.snapshot, source_id.to_owned()),
            account_id: source_id.to_owned(),
            upstream_identity: source.map_or_else(String::new, |s| s.upstream_identity.clone()),
        }
    }

    /// In start order, one per account.
    pub fn renewals(&self) -> &[NamedSignIn] {
        &self.renewals
    }

    pub(super) fn renewal_of(&self, source_id: &str) -> Option<&NamedSignIn> {
        let mut renewals = self.renewals.iter();
        renewals.find(|renewal| renewal.account.account_id == source_id)
    }
}
