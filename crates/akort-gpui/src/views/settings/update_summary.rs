//! What the Updates section says about each phase of an update.

use crate::v1;

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateBannerSummary {
    pub badge: String,
    pub headline: String,
    pub detail: String,
    pub progress_pct: Option<f32>,
    pub is_ready: bool,
    pub is_error: bool,
}

fn update_progress_pct(status: &v1::UpdateStatus) -> Option<f32> {
    let progress = status.progress.as_ref()?;
    if progress.total_bytes == 0 {
        return None;
    }
    let pct = (progress.downloaded_bytes as f64 / progress.total_bytes as f64 * 100.0)
        .clamp(0.0, 100.0) as f32;
    Some(pct)
}

pub fn update_banner_summary(status: Option<&v1::UpdateStatus>) -> UpdateBannerSummary {
    let Some(status) = status else {
        return UpdateBannerSummary {
            badge: "Status not loaded".to_owned(),
            headline: "Update status not loaded — click Refresh to read daemon policy".to_owned(),
            detail:
                "Daemon update policy, channel and drain grace are unknown until status is loaded."
                    .to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: false,
        };
    };
    let available_version = status
        .available
        .as_ref()
        .map(|c| c.version.clone())
        .filter(|v| !v.is_empty());
    let staged_version = status
        .staged
        .as_ref()
        .map(|c| c.version.clone())
        .filter(|v| !v.is_empty());
    let phase = status
        .phase
        .and_then(|raw| v1::UpdatePhase::try_from(raw).ok())
        .unwrap_or(v1::UpdatePhase::Idle);
    match phase {
        v1::UpdatePhase::Idle => UpdateBannerSummary {
            badge: "Up to date".to_owned(),
            headline: format!("Up to date · v{}", status.current_version),
            detail: "No update is currently staged.".to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: false,
        },
        v1::UpdatePhase::Checking => UpdateBannerSummary {
            badge: "Checking".to_owned(),
            headline: "Checking for updates".to_owned(),
            detail: "Contacting the release manifest.".to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: false,
        },
        v1::UpdatePhase::Available => {
            let version = available_version.clone().unwrap_or_default();
            UpdateBannerSummary {
                badge: "Update available".to_owned(),
                headline: if version.is_empty() {
                    "Update available".to_owned()
                } else {
                    format!("Update available · v{version}")
                },
                detail: "Stage the update to verify and download it before applying.".to_owned(),
                progress_pct: None,
                is_ready: false,
                is_error: false,
            }
        }
        v1::UpdatePhase::Staging => UpdateBannerSummary {
            badge: "Staging".to_owned(),
            headline: "Downloading and verifying update".to_owned(),
            detail: match status.progress.as_ref() {
                Some(progress) if progress.total_bytes > 0 => format!(
                    "Downloaded {} of {} bytes",
                    progress.downloaded_bytes, progress.total_bytes
                ),
                _ => "Preparing the staged artifact.".to_owned(),
            },
            progress_pct: update_progress_pct(status),
            is_ready: false,
            is_error: false,
        },
        v1::UpdatePhase::Staged => {
            let version = staged_version
                .clone()
                .or(available_version)
                .unwrap_or_default();
            UpdateBannerSummary {
                badge: "Update ready".to_owned(),
                headline: if version.is_empty() {
                    "Update ready".to_owned()
                } else {
                    format!("Update ready · v{version}")
                },
                detail: "Choose Desktop, Daemon (wait turns), or Hibernate & Apply.".to_owned(),
                progress_pct: update_progress_pct(status),
                is_ready: true,
                is_error: false,
            }
        }
        v1::UpdatePhase::Draining => UpdateBannerSummary {
            badge: "Draining".to_owned(),
            headline: "Draining active turns before applying update".to_owned(),
            detail: "New launches are held until the drain window completes.".to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: false,
        },
        v1::UpdatePhase::Applying => UpdateBannerSummary {
            badge: "Applying".to_owned(),
            headline: "Applying update".to_owned(),
            detail: "The host will restart and resume interrupted work.".to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: false,
        },
        v1::UpdatePhase::RolledBack => UpdateBannerSummary {
            badge: "Rolled back".to_owned(),
            headline: "Update rolled back".to_owned(),
            detail: "The previous version was restored after a failed activation.".to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: true,
        },
        v1::UpdatePhase::Failed => UpdateBannerSummary {
            badge: "Failed".to_owned(),
            headline: "Update failed".to_owned(),
            detail: status
                .last_error
                .clone()
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| "The last update attempt failed.".to_owned()),
            progress_pct: None,
            is_ready: false,
            is_error: true,
        },
    }
}
