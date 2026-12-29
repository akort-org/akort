//! What the Settings boards show beyond the simulated host's start state. A real host is never touched.

use std::sync::Arc;

use akort_accounts::account_name::named_account;
use akort_client::shadow::atlas::{
    ACCOUNT_CODEX_TEAM, HARNESS_ANTIGRAVITY, HARNESS_CODEX, PROJECT_ATLAS,
};
use akort_client::{AkortStore, ClientError};

use super::capture_onboarding::PASTE_CODE_NAME;
use super::{DesktopSession, NamedSignInPhase};
use akort_ui_kit::project_palette::ProjectColor;

const ACCOUNT_NAME: &str = "Client work";
const FOLDERS: [(&str, &str); 2] = [
    ("mobile", "/Users/me/code/atlas-mobile"),
    ("infra", "/Users/me/code/atlas-infra"),
];

/// View state a board opens with; it ends with the page's visit.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum CaptureSettings {
    /// The account whose actions are open.
    AccountActions(String),
    /// Unsaved letters and color of the project's icon.
    ProjectLetters {
        letters: &'static str,
        color: ProjectColor,
    },
    /// The name already typed on Add account.
    AccountName(&'static str),
}

impl DesktopSession {
    pub(super) fn seed_settings_capture(&mut self, stem: &str) {
        if !matches!(
            stem,
            "settings-provider"
                | "settings-project"
                | "settings-add-account"
                | "settings-renew-paste-code"
                | "settings-add-account-held"
                | "settings-add-account-pending"
                | "settings-add-account-paste-code"
        ) {
            return;
        }
        let Some(shadow) = self.shadow.clone() else {
            tracing::warn!(
                stem,
                "this board is only filled in on the simulated host; the page opens as it is"
            );
            return;
        };
        match stem {
            "settings-provider" => {
                shadow.seed_account_homes(HARNESS_CODEX);
                self.read_from_host(stem, async |store| {
                    store.refresh_account_sources().await.map(|_| ())
                });
                self.capture_settings_state = Some(CaptureSettings::AccountActions(
                    ACCOUNT_CODEX_TEAM.to_owned(),
                ));
            }
            "settings-project" => {
                if !shadow.seed_project_folders(PROJECT_ATLAS, &FOLDERS) {
                    tracing::warn!(
                        stem,
                        "the demo has no such project; it has no folders to show"
                    );
                }
                self.read_from_host(stem, async |store| {
                    store.refresh_projects().await.map(|_| ())
                });
                self.capture_settings_state = Some(CaptureSettings::ProjectLetters {
                    letters: "A",
                    color: ProjectColor::Violet,
                });
            }
            "settings-renew-paste-code" => {
                shadow.seed_account_homes(HARNESS_ANTIGRAVITY);
                self.read_from_host(stem, async |store| store.refresh_account_sources().await);
                let provider = self.demo_provider(HARNESS_ANTIGRAVITY);
                let sources = self.account_sources_for_harness(&provider);
                let source_id = sources
                    .into_iter()
                    .find_map(|source| Some(source.r#ref.as_ref()?.id.clone()));
                match source_id {
                    Some(id) => self.capture_waiting_renewal(stem, provider, &id),
                    None => tracing::warn!(stem, "the demo has no account to renew"),
                }
            }
            "settings-add-account-held" => {
                self.capture_held_provider(stem);
                self.capture_settings_state = Some(CaptureSettings::AccountName(ACCOUNT_NAME));
            }
            "settings-add-account-pending" => {
                let provider = self.demo_provider(HARNESS_CODEX);
                self.capture_open_sign_in(provider, ACCOUNT_NAME, NamedSignInPhase::Open);
            }
            "settings-add-account-paste-code" => {
                self.capture_settings_state = Some(CaptureSettings::AccountName(PASTE_CODE_NAME));
                let provider = self.demo_provider(HARNESS_ANTIGRAVITY);
                self.capture_waiting_sign_in(stem, provider, PASTE_CODE_NAME);
            }
            _ => self.capture_settings_state = Some(CaptureSettings::AccountName(ACCOUNT_NAME)),
        }
    }

    /// Makes the simulated machine one that cannot use Antigravity.
    pub(super) fn capture_held_provider(&mut self, stem: &str) {
        let held = self.shadow.as_ref();
        if !held.is_some_and(|shadow| shadow.hold_provider(HARNESS_ANTIGRAVITY)) {
            tracing::warn!(
                stem,
                "the simulated host has no reason to hold this provider"
            );
            return;
        }
        self.read_from_host(stem, async |store| store.refresh_account_sources().await);
    }

    /// The board before this one may have left the simulated machine without Antigravity.
    pub(super) fn release_held_provider(&mut self, stem: &str) {
        let released = self.shadow.as_ref();
        if released.is_some_and(|shadow| shadow.release_provider()) {
            self.read_from_host(stem, async |store| store.refresh_account_sources().await);
        }
    }

    /// Shows a sign-in that is open and not finished; the host is not asked for one.
    fn capture_open_sign_in(
        &mut self,
        provider: Arc<str>,
        name: &'static str,
        phase: NamedSignInPhase,
    ) {
        let account = match named_account(&provider, name) {
            Ok(account) => account,
            Err(error) => {
                tracing::warn!(%provider, %error, "the capture has no sign-in to show");
                return;
            }
        };
        self.capture_settings_state = Some(CaptureSettings::AccountName(name));
        self.capture_named_sign_in(provider, account, phase);
    }

    /// `None` when the board stays without what the host was asked for.
    pub(super) fn read_from_host<T>(
        &mut self,
        stem: &str,
        read: impl AsyncFnOnce(&AkortStore) -> Result<T, ClientError>,
    ) -> Option<T> {
        if tokio::runtime::Handle::try_current().is_ok() {
            tracing::warn!(
                stem,
                "a board's data cannot be read from inside the runtime"
            );
            return None;
        }
        let store = self.store.clone();
        let read = self.rt.block_on(read(&store));
        self.snapshot = self.store.snapshot();
        read.inspect_err(|error| tracing::warn!(stem, %error, "the board's data was not read"))
            .ok()
    }
}
