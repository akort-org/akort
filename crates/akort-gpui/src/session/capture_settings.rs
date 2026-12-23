//! What the Settings boards show beyond the simulated host's start state. A real host is never touched.

use akort_client::shadow::atlas::{ACCOUNT_CODEX_TEAM, HARNESS_CODEX, PROJECT_ATLAS};
use akort_client::{AkortStore, ClientError};

use super::DesktopSession;
use crate::project_palette::ProjectColor;
use crate::views::routing;

const ACCOUNT_NAME: &str = "Client work";
const FOLDERS: [(&str, &str); 2] = [
    ("mobile", "/Users/me/code/atlas-mobile"),
    ("infra", "/Users/me/code/atlas-infra"),
];

/// View state a board opens with; it ends with the page's visit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CaptureSettings {
    /// The account whose actions are open.
    AccountActions(String),
    /// Unsaved letters and color of the project's icon.
    ProjectLetters {
        letters: &'static str,
        color: ProjectColor,
    },
}

impl DesktopSession {
    pub(super) fn seed_settings_capture(&mut self, stem: &str) {
        if !matches!(
            stem,
            "settings-provider"
                | "settings-project"
                | "settings-add-account"
                | "settings-add-account-pending"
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
            "settings-add-account-pending" => {
                routing::capture_open_sign_in(self.entity_id, HARNESS_CODEX, ACCOUNT_NAME);
            }
            _ => routing::prefill_account_name(self.entity_id, ACCOUNT_NAME),
        }
    }

    fn read_from_host(
        &mut self,
        stem: &str,
        read: impl AsyncFnOnce(&AkortStore) -> Result<(), ClientError>,
    ) {
        if tokio::runtime::Handle::try_current().is_ok() {
            tracing::warn!(
                stem,
                "a board's data cannot be read from inside the runtime"
            );
            return;
        }
        let store = self.store.clone();
        if let Err(error) = self.rt.block_on(read(&store)) {
            tracing::warn!(stem, %error, "the board's data was not read");
        }
        self.snapshot = self.store.snapshot();
    }
}
