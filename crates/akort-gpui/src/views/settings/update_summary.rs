//! What the Updates section says about each phase of an update.

use super::format_utc_timestamp;
use crate::v1;

pub(super) const NOT_CHECKED: &str = "Not checked yet";
/// The host holds an update back until running agents stop.
pub(in crate::views) const WAITING_FOR_AGENTS: &str = "Waiting for agents";

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UpdateBannerSummary {
    pub badge: String,
    pub detail: String,
    pub progress_pct: Option<f32>,
    pub is_ready: bool,
    pub is_error: bool,
}

/// The phase the host reports; `None` when it reports none this app knows.
pub(super) fn update_phase(status: &v1::UpdateStatus) -> Option<v1::UpdatePhase> {
    status
        .phase
        .and_then(|raw| v1::UpdatePhase::try_from(raw).ok())
}

fn progress(status: &v1::UpdateStatus) -> Option<(f32, String)> {
    let progress = status.progress.as_ref().filter(|p| p.total_bytes > 0)?;
    let megabytes = |bytes: u64| bytes as f64 / 1_000_000.0;
    let pct = progress.downloaded_bytes as f64 / progress.total_bytes as f64 * 100.0;
    let text = format!(
        "{:.1} of {:.1} MB downloaded.",
        megabytes(progress.downloaded_bytes),
        megabytes(progress.total_bytes)
    );
    Some((pct.clamp(0.0, 100.0) as f32, text))
}

fn idle(status: &v1::UpdateStatus, last_error: Option<&str>) -> UpdateBannerSummary {
    let checked = status
        .last_checked_at
        .as_ref()
        .map(|at| format_utc_timestamp(at.seconds, at.nanos));
    let (badge, detail) = match (last_error, checked) {
        (Some(error), _) => ("Last try failed", error.to_owned()),
        (None, Some(at)) => ("Up to date", format!("Last checked {at}.")),
        (None, None) => (
            NOT_CHECKED,
            "Check now to look for a new version.".to_owned(),
        ),
    };
    UpdateBannerSummary {
        badge: badge.to_owned(),
        detail,
        is_error: last_error.is_some(),
        ..Default::default()
    }
}

pub fn update_banner_summary(status: Option<&v1::UpdateStatus>) -> UpdateBannerSummary {
    let say = |badge: &str, detail: String| UpdateBannerSummary {
        badge: badge.to_owned(),
        detail,
        ..Default::default()
    };
    let Some((status, phase)) = status.and_then(|s| Some((s, update_phase(s)?))) else {
        return say(
            "Status unknown",
            "Refresh to load the version and your update settings.".to_owned(),
        );
    };
    let last_error = status
        .last_error
        .as_deref()
        .map(str::trim)
        .filter(|error| !error.is_empty());
    let named = |candidate: Option<&v1::UpdateCandidate>| {
        candidate
            .map(|c| c.version.trim())
            .filter(|version| !version.is_empty())
            .map_or_else(|| "The update".to_owned(), |v| format!("Version {v}"))
    };
    match phase {
        v1::UpdatePhase::Idle => idle(status, last_error),
        v1::UpdatePhase::Checking => say("Checking", "Looking for a new version.".to_owned()),
        v1::UpdatePhase::Available => say(
            "Update available",
            format!(
                "{} can be downloaded. Nothing is installed until you say so.",
                named(status.available.as_ref())
            ),
        ),
        v1::UpdatePhase::Staging => {
            let (pct, detail) = progress(status).unzip();
            UpdateBannerSummary {
                progress_pct: pct,
                ..say(
                    "Downloading",
                    detail.unwrap_or_else(|| "Getting the update ready to download.".to_owned()),
                )
            }
        }
        v1::UpdatePhase::Staged => UpdateBannerSummary {
            is_ready: true,
            ..say(
                "Update ready",
                format!(
                    "{} is downloaded and verified. Restarting the app leaves your agents running.",
                    named(status.staged.as_ref().or(status.available.as_ref()))
                ),
            )
        },
        v1::UpdatePhase::Draining => say(
            WAITING_FOR_AGENTS,
            "The host updates as soon as running agents have finished or paused. New agents wait."
                .to_owned(),
        ),
        v1::UpdatePhase::Applying => say(
            "Installing",
            "Akort restarts and picks up interrupted work.".to_owned(),
        ),
        v1::UpdatePhase::RolledBack => UpdateBannerSummary {
            is_error: true,
            ..say(
                "Update undone",
                "The new version did not start, so the previous one was restored.".to_owned(),
            )
        },
        v1::UpdatePhase::Failed => UpdateBannerSummary {
            is_error: true,
            ..say(
                "Update failed",
                last_error.unwrap_or("The host did not say why.").to_owned(),
            )
        },
    }
}
