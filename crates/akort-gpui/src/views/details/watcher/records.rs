//! The mission's live watcher records and their recent runs. A record's `root_id` is its watcher agent.

use super::super::live::{self, Watchers};
use super::*;

pub(super) enum Records {
    /// Loading or failed: shown instead of the rows.
    Instead(AnyElement),
    /// Notices and rows; `any` tells whether this thread has a record.
    Loaded { parts: Vec<AnyElement>, any: bool },
}

/// `shown_agent`'s record comes first; other records of this thread follow under their own agent's name.
pub(super) fn records(
    session: &DesktopSession,
    shown_agent: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Records {
    let view = live::watch::<Watchers>(session, cx);
    let loaded = match live::ready(&view, cx) {
        Ok(loaded) => loaded,
        Err(instead) => return Records::Instead(instead),
    };
    let mut parts = live::notices(&view, bump, cx);
    let snapshot = &session.snapshot;
    let mut rows: Vec<&v1::Watcher> = loaded
        .watchers
        .rows
        .iter()
        .filter(|w| snapshot.agent_mission(&w.root_id).as_ref() == Some(&session.active_mission_id))
        .collect();
    let is_shown = |w: &v1::Watcher| Some(w.root_id.as_str()) == shown_agent;
    rows.sort_by_key(|w| !is_shown(w));
    if shown_agent.is_some() && !rows.iter().any(|w| is_shown(w)) {
        let (heading, body) = if loaded.watchers.cut.is_some() {
            (
                "Watcher record not found",
                "This watcher isn't among the records that were read.",
            )
        } else {
            (
                "No watcher runs yet",
                "This watcher isn't reporting its triggers or past runs.",
            )
        };
        parts.push(components::empty_state("radar", heading, body).into_any_element());
    }
    for watcher in &rows {
        let id = watcher.r#ref.as_ref().map_or("", |r| r.id.as_str());
        parts.push(record_card(session, watcher, bump).into_any_element());
        parts.push(
            runs_card(loaded.runs.get(id).map(|runs| runs.rows.as_slice()), bump)
                .into_any_element(),
        );
    }
    Records::Loaded {
        parts,
        any: !rows.is_empty(),
    }
}

pub(in crate::views::details) fn at_utc(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0).map_or_else(
        || "at an unreadable time".to_owned(),
        |at| at.format("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

fn record_card(session: &DesktopSession, watcher: &v1::Watcher, bump: f32) -> gpui::Div {
    let agent = session
        .agent(&watcher.root_id)
        .map(|agent| agent.title.trim())
        .filter(|title| !title.is_empty())
        .unwrap_or(&watcher.root_id);
    let rule = watcher
        .rule_ref
        .as_ref()
        .map(|rule| rule.id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or("not recorded");
    let last_run = watcher
        .last_run_at
        .as_ref()
        .map_or("never".to_owned(), |at| at_utc(at.seconds));
    let status = if watcher.enabled {
        badge("Enabled", components::Tone::Positive, bump)
    } else {
        badge("Disabled", components::Tone::Neutral, bump)
    };
    card()
        .child(section_header(format!("Watch rule of {agent}"), bump).child(status))
        .child(route_kv_row("Rule", rule, bump))
        .child(route_kv_row("Last run", &last_run, bump))
        .child(route_kv_row(
            "Generation",
            &watcher.generation.to_string(),
            bump,
        ))
}

fn runs_card(runs: Option<&[v1::WatcherRun]>, bump: f32) -> gpui::Div {
    let list = card().child(section_header("Recent runs", bump));
    let note = |text| components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, text);
    match runs {
        None => list.child(note("The runs of this watcher were not read.")),
        Some([]) => list.child(note("This watcher has no recorded runs.")),
        Some(runs) => runs.iter().fold(list, |list, run| {
            list.child(components::hairline_h())
                .child(run_row(run, bump))
        }),
    }
}

fn run_row(run: &v1::WatcherRun, bump: f32) -> gpui::Div {
    use v1::WatcherRunOutcome as Outcome;
    let small = theme::size::CHROME_SMALL + bump;
    let outcome = run.outcome.and_then(|raw| Outcome::try_from(raw).ok());
    let (label, tone) = match outcome {
        Some(Outcome::Running) => ("Running", components::Tone::Info),
        Some(Outcome::Quiet) => ("Quiet", components::Tone::Neutral),
        Some(Outcome::Notified) => ("Notified", components::Tone::Warn),
        Some(Outcome::Failed) => ("Failed", components::Tone::Danger),
        None => ("Outcome unknown", components::Tone::Neutral),
    };
    let started = run
        .started_at
        .as_ref()
        .map_or("Start not recorded".to_owned(), |at| at_utc(at.seconds));
    let took = duration(
        run.started_at
            .as_ref()
            .map(|at| at.seconds.saturating_mul(1_000) + i64::from(at.nanos) / 1_000_000),
        run.finished_at
            .as_ref()
            .map(|at| at.seconds.saturating_mul(1_000) + i64::from(at.nanos) / 1_000_000),
        outcome == Some(Outcome::Running),
    );
    let trigger = if run.trigger_key.is_empty() {
        "no trigger recorded".to_owned()
    } else {
        format!("trigger {}", run.trigger_key)
    };
    let result = run
        .result_ref
        .as_ref()
        .filter(|r| !r.id.is_empty())
        .map_or("no result recorded".to_owned(), |r| {
            format!("result {} {}", r.kind, r.id)
        });
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(status_row(
            components::mono(small, theme::INK, started),
            &took,
            "",
            badge(label, tone, bump),
            bump,
        ))
        .child(components::text(
            small,
            theme::TERTIARY,
            format!("{trigger} · {result}"),
        ))
}

fn duration(started_ms: Option<i64>, finished_ms: Option<i64>, running: bool) -> String {
    let took = started_ms
        .zip(finished_ms)
        .map(|(from, to)| to - from)
        .filter(|took| *took >= 0);
    match took {
        None if running && finished_ms.is_none() => "not finished".to_owned(),
        None => "duration not recorded".to_owned(),
        Some(0..1_000) => "took under 1s".to_owned(),
        Some(took @ 1_000..60_000) => format!("took {}s", took / 1_000),
        Some(took @ 60_000..3_600_000) => {
            format!("took {}m {}s", took / 60_000, took % 60_000 / 1_000)
        }
        Some(took) => format!("took {}h {}m", took / 3_600_000, took % 3_600_000 / 60_000),
    }
}

#[cfg(test)]
mod tests {
    use super::duration;

    #[test]
    fn a_duration_is_never_invented() {
        assert_eq!(duration(Some(5), None, true), "not finished");
        assert_eq!(duration(Some(5), None, false), "duration not recorded");
        assert_eq!(duration(None, Some(5), false), "duration not recorded");
        assert_eq!(duration(Some(9), Some(5), false), "duration not recorded");
        assert_eq!(duration(Some(5), Some(5), false), "took under 1s");
        assert_eq!(duration(Some(0), Some(83_000), false), "took 1m 23s");
        assert_eq!(duration(Some(0), Some(3_900_000), false), "took 1h 5m");
    }
}
