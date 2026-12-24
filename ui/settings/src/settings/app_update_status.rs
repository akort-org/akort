//! The first row of Updates: the running version, what an update is doing and the next step.

use super::update_summary::update_phase;
use super::updates::{POLICY_SAVING, PolicyView};
use super::widgets::{col, notice, row};
use super::*;
use akort_ui_kit::components::Tone;

const NOTES_MAX_H: f32 = 160.0;

/// Something the user can do about an update; versions are the ones the host offers.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Refresh,
    Check,
    Download(String),
    RestartApp(String),
    UpdateHost(String),
    PauseAndUpdate(String),
    Cancel(Option<String>),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Steps {
    primary: Option<Step>,
    others: Vec<Step>,
}

fn version_of(candidate: Option<&v1::UpdateCandidate>) -> Option<String> {
    candidate
        .map(|c| c.version.trim().to_owned())
        .filter(|version| !version.is_empty())
}

fn steps(status: Option<&v1::UpdateStatus>) -> Steps {
    use v1::UpdatePhase as Phase;
    let Some((status, phase)) = status.and_then(|s| Some((s, update_phase(s)?))) else {
        return Steps {
            primary: Some(Step::Refresh),
            others: Vec::new(),
        };
    };
    let available = version_of(status.available.as_ref());
    let downloaded = version_of(status.staged.as_ref());
    let newer = available.clone().filter(|v| downloaded.as_ref() != Some(v));
    let current = downloaded.clone().or_else(|| available.clone());
    match phase {
        Phase::Checking => Steps::default(),
        Phase::Idle => Steps {
            primary: Some(Step::Check),
            others: Vec::new(),
        },
        Phase::RolledBack | Phase::Failed => match newer {
            Some(version) => Steps {
                primary: Some(Step::Download(version)),
                others: vec![Step::Check],
            },
            None => Steps {
                primary: Some(Step::Check),
                others: Vec::new(),
            },
        },
        Phase::Available => match newer {
            Some(version) => Steps {
                primary: Some(Step::Download(version.clone())),
                others: vec![Step::Check, Step::Cancel(Some(version))],
            },
            None => Steps {
                primary: Some(Step::Check),
                others: vec![Step::Cancel(current)],
            },
        },
        Phase::Staging => Steps {
            primary: None,
            others: vec![Step::Cancel(available.or(downloaded))],
        },
        Phase::Staged => match current {
            Some(version) => {
                let mut others = vec![
                    Step::UpdateHost(version.clone()),
                    Step::PauseAndUpdate(version.clone()),
                ];
                others.extend(newer.filter(|v| *v != version).map(Step::Download));
                others.extend([Step::Check, Step::Cancel(Some(version.clone()))]);
                Steps {
                    primary: Some(Step::RestartApp(version)),
                    others,
                }
            }
            None => Steps {
                primary: Some(Step::Check),
                others: vec![Step::Cancel(None)],
            },
        },
        Phase::Draining | Phase::Applying => Steps {
            primary: None,
            others: vec![Step::Cancel(current)],
        },
    }
}

impl Step {
    const fn id(&self) -> &'static str {
        match self {
            Self::Refresh => "settings-update-refresh",
            Self::Check => "settings-update-check",
            Self::Download(_) => "settings-update-stage",
            Self::RestartApp(_) => "settings-update-apply-desktop",
            Self::UpdateHost(_) => "settings-update-apply-daemon",
            Self::PauseAndUpdate(_) => "settings-update-apply-hibernate",
            Self::Cancel(_) => "settings-update-cancel",
        }
    }

    fn label(&self) -> SharedString {
        match self {
            Self::Refresh => "Refresh".into(),
            Self::Check => "Check now".into(),
            Self::Download(version) => format!("Download {version}").into(),
            Self::RestartApp(_) => "Restart app to update".into(),
            Self::UpdateHost(_) => "Update host when agents finish".into(),
            Self::PauseAndUpdate(_) => "Pause agents and update host now".into(),
            Self::Cancel(_) => "Cancel update".into(),
        }
    }

    /// Steps that use the update settings wait until a running change to them is saved.
    const fn uses_policy(&self) -> bool {
        !matches!(self, Self::Refresh | Self::Cancel(_))
    }

    /// What an install step replaces, and how it treats running agents.
    const fn install(&self) -> Option<(v1::UpdateApplyTarget, Option<v1::UpdateDrainMode>)> {
        use v1::{UpdateApplyTarget as Target, UpdateDrainMode as Mode};
        match self {
            Self::RestartApp(_) => Some((Target::DesktopOnly, None)),
            Self::UpdateHost(_) => Some((Target::Daemon, Some(Mode::WaitActiveTurns))),
            Self::PauseAndUpdate(_) => Some((Target::Daemon, Some(Mode::HibernateNow))),
            Self::Refresh | Self::Check | Self::Download(_) | Self::Cancel(_) => None,
        }
    }

    fn run(&self, grace: Option<u32>, s: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
        let install = self.install();
        match self {
            Self::Refresh => s.refresh_update_status(cx),
            Self::Check => s.check_for_update(None, cx),
            Self::Download(version) => s.stage_update(version, cx),
            Self::RestartApp(version)
            | Self::UpdateHost(version)
            | Self::PauseAndUpdate(version) => {
                let (target, mode) = install.unzip();
                let mode = mode.flatten();
                s.apply_update(version, target, mode, mode.and(grace), cx);
            }
            Self::Cancel(version) => s.cancel_update(version.clone(), cx),
        }
    }
}

fn step_button(
    step: Step,
    primary: bool,
    policy: &PolicyView,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let (id, label) = (step.id(), step.label());
    let grace = policy.current.as_ref().map(|p| p.drain_grace_secs);
    let button = if policy.edit.pending && step.uses_policy() {
        components::disabled_cta(id, label, POLICY_SAVING)
    } else {
        let button = match &step {
            _ if primary => components::primary_button(id, label),
            Step::Cancel(_) => components::danger_button(id, label),
            _ => components::secondary_button(id, label),
        };
        button.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            step.run(grace, s, cx);
        }))
    };
    button.debug_selector(move || id.to_owned())
}

fn render_steps(
    steps: Steps,
    policy: &PolicyView,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    if steps == Steps::default() {
        return None;
    }
    let primary = steps.primary.map(|step| {
        div()
            .flex_none()
            .debug_selector(|| "settings-update-primary".to_owned())
            .child(step_button(step, true, policy, cx))
    });
    let others: Vec<_> = steps
        .others
        .into_iter()
        .map(|step| step_button(step, false, policy, cx))
        .collect();
    Some(
        row()
            .flex_wrap()
            .gap(px(8.0))
            .children(primary)
            .children(others),
    )
}

/// The host does not announce progress, so a running or doubtful update can be read again.
fn needs_reread(phase: Option<v1::UpdatePhase>, edit: &UpdatePolicyEdit) -> bool {
    use v1::UpdatePhase as Phase;
    let busy = matches!(
        phase,
        Some(Phase::Checking | Phase::Staging | Phase::Draining | Phase::Applying)
    );
    busy || (phase.is_some() && edit.error.is_some())
}

fn release_notes(status: Option<&v1::UpdateStatus>) -> Option<(String, String)> {
    let status = status?;
    let candidate = status.available.as_ref().or(status.staged.as_ref())?;
    let notes = candidate.changelog.trim();
    (!notes.is_empty()).then(|| {
        (
            format!("What is new in {}", candidate.version),
            notes.to_owned(),
        )
    })
}

pub(super) fn render_status(
    session: &DesktopSession,
    policy: &PolicyView,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let status = session.update_status();
    let phase = status.and_then(update_phase);
    let summary = update_banner_summary(status);
    let current = status
        .map(|s| s.current_version.trim())
        .filter(|version| !version.is_empty())
        .map_or_else(|| "Akort".to_owned(), |version| format!("Akort {version}"));
    let tone = match phase {
        _ if summary.is_error => Tone::Danger,
        _ if summary.is_ready => Tone::Accent,
        None => Tone::Neutral,
        Some(v1::UpdatePhase::Idle) if summary.badge == update_summary::NOT_CHECKED => {
            Tone::Neutral
        }
        Some(v1::UpdatePhase::Idle) => Tone::Positive,
        Some(_) => Tone::Info,
    };
    let reread = needs_reread(phase, &policy.edit).then(|| {
        components::icon_button("settings-update-reread", "rotate-cw", false)
            .debug_selector(|| "settings-update-reread".to_owned())
            .tooltip(components::text_tooltip("Refresh update status"))
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.refresh_update_status(cx)))
    });
    let badge = summary.badge.clone();
    let head = row()
        .gap(px(10.0))
        .child(components::title(theme::size::NODE_TITLE + bump, current))
        .child(
            components::state_pill(summary.badge, tone.fg(), tone.fill())
                .debug_selector(move || format!("settings-update-status:{badge}")),
        )
        .child(div().flex_1())
        .children(reread);
    let small = theme::size::CHROME_SMALL + bump;
    let detail = summary.detail.trim().to_owned();
    let mut block = col().gap(px(12.0)).px(px(16.0)).py(px(14.0)).child(
        col().gap(px(4.0)).child(head).children(
            (!detail.is_empty())
                .then(|| components::metadata(small, detail.clone()).line_height(px(17.0))),
        ),
    );
    if let Some(pct) = summary.progress_pct {
        block = block.child(
            row()
                .debug_selector(|| "settings-update-progress".to_owned())
                .gap(px(10.0))
                .child(
                    div()
                        .flex_1()
                        .child(components::progress_bar(pct / 100.0, theme::ACCENT)),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    format!("{pct:.0}%"),
                )),
        );
    }
    if let Some((title, notes)) = release_notes(status) {
        block = block.child(
            col()
                .gap(px(4.0))
                .debug_selector(|| "settings-update-notes".to_owned())
                .child(components::text(small, theme::BODY, title))
                .child(
                    div()
                        .id("settings-update-notes-text")
                        .max_h(px(NOTES_MAX_H))
                        .overflow_y_scroll()
                        .child(components::metadata(small, notes).line_height(px(17.0))),
                ),
        );
    }
    let last_error = status
        .and_then(|s| s.last_error.as_deref())
        .map(str::trim)
        .filter(|error| !error.is_empty() && *error != detail);
    block
        .children(last_error.map(|error| notice(Tone::Danger, error.to_owned(), bump)))
        .children(
            policy
                .edit
                .error
                .clone()
                .map(|error| notice(Tone::Danger, error, bump)),
        )
        .children(render_steps(steps(status), policy, cx))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(phase: v1::UpdatePhase, available: &str, staged: &str) -> v1::UpdateStatus {
        let candidate = |version: &str| {
            (!version.is_empty()).then(|| v1::UpdateCandidate {
                version: version.to_owned(),
                ..Default::default()
            })
        };
        v1::UpdateStatus {
            phase: Some(phase as i32),
            available: candidate(available),
            staged: candidate(staged),
            ..Default::default()
        }
    }

    #[test]
    fn a_newer_version_can_be_downloaded_next_to_a_ready_one() {
        let steps = steps(Some(&status(v1::UpdatePhase::Staged, "2.1.0", "2.0.0")));
        assert_eq!(steps.primary, Some(Step::RestartApp("2.0.0".to_owned())));
        assert!(steps.others.contains(&Step::Download("2.1.0".to_owned())));
        assert!(
            steps
                .others
                .contains(&Step::Cancel(Some("2.0.0".to_owned())))
        );
    }

    #[test]
    fn cancelling_a_download_names_the_version_being_downloaded() {
        let steps = steps(Some(&status(v1::UpdatePhase::Staging, "2.1.0", "2.0.0")));
        assert_eq!(steps.primary, None);
        assert_eq!(steps.others, [Step::Cancel(Some("2.1.0".to_owned()))]);
    }

    #[test]
    fn only_the_host_steps_touch_the_host() {
        use v1::{UpdateApplyTarget as Target, UpdateDrainMode as Mode};
        let version = || "2.0.0".to_owned();
        assert_eq!(
            Step::RestartApp(version()).install(),
            Some((Target::DesktopOnly, None))
        );
        assert_eq!(
            Step::UpdateHost(version()).install(),
            Some((Target::Daemon, Some(Mode::WaitActiveTurns)))
        );
        assert_eq!(
            Step::PauseAndUpdate(version()).install(),
            Some((Target::Daemon, Some(Mode::HibernateNow)))
        );
    }

    #[test]
    fn a_status_without_a_known_phase_counts_as_unknown() {
        let mut unknown = status(v1::UpdatePhase::Idle, "", "");
        unknown.phase = None;
        assert_eq!(steps(Some(&unknown)), steps(None));
        assert_eq!(steps(None).primary, Some(Step::Refresh));
    }
}
