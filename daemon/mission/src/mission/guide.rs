use akort_proto::v1;

use super::pr_history::{lane_witness_at, merge_queue_state, pr_target};
use super::threads::truncate_utf8;
use crate::error::{invalid, revision_conflict};
use crate::ledger::{bump, revision};
use crate::state::{DaemonState, ref_id};
use crate::storage::{Accepted, Decision, Tx};

pub const MAX_GUIDE_ENTRIES: usize = 16;
pub const MAX_GUIDE_TITLE_BYTES: usize = 128;
pub const MAX_GUIDE_SUMMARY_BYTES: usize = 4096;
const GUIDE_NAME_BYTES: usize = 64;
const GUIDE_RISK_NAMES: usize = 8;
pub(super) const LANDING_INTENT_KINDS: &str = "('land_lane', 'retry_landing')";

/// Synthesises the review guide from the PR projection and its witness; no clock, no model call, so equal inputs give equal entries.
#[doc(hidden)]
pub fn generate_guide(tx: &mut Tx, request: &v1::GenerateGuideRequest) -> Decision {
    let pr = pr_target(tx, &request.meta)?;
    if request.head_sha.is_empty() {
        return Err(invalid());
    }
    if request.head_sha != pr.head_sha {
        return Err(revision_conflict(revision(&pr.r#ref))
            .with_winner(pr.r#ref.clone().unwrap_or_default()));
    }
    let witness = lane_witness_at(tx.sql, &pr.lane_id, &pr.head_sha)?;
    let entries = build_guide(tx.env, tx.state(), &pr, witness.as_ref());
    let pr_id = ref_id(&pr.r#ref);
    let keep: std::collections::BTreeSet<String> =
        entries.iter().map(|entry| ref_id(&entry.r#ref)).collect();
    let stale: Vec<String> = tx
        .rows::<v1::GuideEntry>()
        .iter()
        .filter(|(key, entry)| entry.pr_id == pr_id && !keep.contains(*key))
        .map(|(key, _)| key.clone())
        .collect();
    for key in stale {
        tx.remove::<v1::GuideEntry>(&key);
    }
    let count = entries.len() as u64;
    let first = entries.first().and_then(|entry| entry.r#ref.clone());
    for mut entry in entries {
        let key = ref_id(&entry.r#ref);
        if let Some(existing) = tx.get::<v1::GuideEntry>(&key) {
            let existing_rev = revision(&existing.r#ref);
            if let Some(r) = entry.r#ref.as_mut() {
                r.revision = existing_rev;
            }
            if *existing == entry {
                continue;
            }
            bump(&mut entry.r#ref);
        }
        tx.put(entry);
    }
    let result = first.map(|mut r| {
        r.revision = tx
            .get::<v1::GuideEntry>(&r.id)
            .map_or(r.revision, |e| revision(&e.r#ref));
        r
    });
    Ok(Accepted::completed(count, result))
}

fn short_sha(sha: &str) -> &str {
    truncate_utf8(sha, 7)
}

fn check_state_name(raw: Option<i32>) -> &'static str {
    raw.and_then(|v| v1::CheckStatus::try_from(v).ok())
        .map_or("UNKNOWN", |status| status.as_str_name())
}

/// Joins `lines` until `budget` bytes are used, then reports how many were left out.
fn capped_lines(lines: Vec<String>, budget: usize) -> String {
    let total = lines.len();
    let mut out = String::new();
    let mut shown = 0;
    for line in &lines {
        let reserve = 24;
        if out.len() + line.len() + 1 + reserve > budget {
            break;
        }
        if shown > 0 {
            out.push('\n');
        }
        out.push_str(line);
        shown += 1;
    }
    if shown < total {
        if shown > 0 {
            out.push('\n');
        }
        out.push_str(&format!("+{} more", total - shown));
    }
    out
}

fn named_list(names: &[String]) -> String {
    let shown: Vec<&str> = names
        .iter()
        .take(GUIDE_RISK_NAMES)
        .map(|name| truncate_utf8(name, GUIDE_NAME_BYTES))
        .collect();
    let mut text = shown.join(", ");
    if names.len() > GUIDE_RISK_NAMES {
        text.push_str(&format!(", +{} more", names.len() - GUIDE_RISK_NAMES));
    }
    text
}

pub fn build_guide(
    env: &str,
    state: &DaemonState,
    pr: &v1::PullRequest,
    witness: Option<&crate::storage::LaneCompletionWitness>,
) -> Vec<v1::GuideEntry> {
    let pr_id = ref_id(&pr.r#ref);
    let head = short_sha(&pr.head_sha).to_owned();
    let checks: Vec<&v1::PrCheck> = state
        .rows::<v1::PrCheck>()
        .values()
        .filter(|check| check.pr_id == pr_id)
        .collect();
    let threads: Vec<&v1::ReviewThread> = state
        .rows::<v1::ReviewThread>()
        .values()
        .filter(|thread| thread.pr_id == pr_id)
        .collect();
    let status_of = |check: &v1::PrCheck| {
        check
            .status
            .and_then(|raw| v1::CheckStatus::try_from(raw).ok())
    };
    let names = |keep: &dyn Fn(&v1::PrCheck) -> bool| -> Vec<String> {
        checks
            .iter()
            .filter(|check| keep(check))
            .map(|check| check.name.clone())
            .collect()
    };
    let failing = names(&|check| {
        matches!(
            status_of(check),
            Some(v1::CheckStatus::Failure | v1::CheckStatus::Cancelled)
        )
    });
    let pending = names(&|check| {
        matches!(
            status_of(check),
            None | Some(v1::CheckStatus::Pending | v1::CheckStatus::Running)
        )
    });
    let stale = names(&|check| check.head_sha != pr.head_sha);
    let passing = checks
        .iter()
        .filter(|check| {
            matches!(
                status_of(check),
                Some(v1::CheckStatus::Success | v1::CheckStatus::Skipped)
            ) && check.head_sha == pr.head_sha
        })
        .count();
    let open: Vec<String> = threads
        .iter()
        .filter(|thread| !thread.resolved)
        .map(|thread| ref_id(&thread.r#ref))
        .collect();

    let mut risks = Vec::new();
    if !failing.is_empty() {
        risks.push(format!("failing checks: {}", named_list(&failing)));
    }
    if !open.is_empty() {
        risks.push(format!(
            "unresolved review threads: {} ({})",
            open.len(),
            named_list(&open)
        ));
    }
    if !pending.is_empty() {
        risks.push(format!("checks not finished: {}", named_list(&pending)));
    }
    if !stale.is_empty() {
        risks.push(format!(
            "checks reported at another head: {}",
            named_list(&stale)
        ));
    }
    if pr.approved_head_sha.as_deref() != Some(pr.head_sha.as_str()) {
        risks.push(format!("head {head} is not approved"));
    }
    if witness.is_none() {
        risks.push(format!("no red-before-green witness at {head}"));
    }
    let risk_text = if risks.is_empty() {
        "no open risks".to_owned()
    } else {
        risks
            .iter()
            .enumerate()
            .map(|(rank, risk)| format!("{}. {risk}", rank + 1))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let overview = format!(
        "{}#{} lane {}: queue {}, {} of {} checks passing, {} unresolved threads, {}",
        pr.repo_id,
        pr.number,
        pr.lane_id,
        merge_queue_state(pr).map_or("UNKNOWN", |s| s.as_str_name()),
        passing,
        checks.len(),
        open.len(),
        if pr.approved_head_sha.as_deref() == Some(pr.head_sha.as_str()) {
            "approved"
        } else {
            "not approved"
        },
    );
    let check_lines = checks
        .iter()
        .map(|check| {
            format!(
                "{}: {} @{}",
                truncate_utf8(&check.name, GUIDE_NAME_BYTES),
                check_state_name(check.status),
                short_sha(&check.head_sha)
            )
        })
        .collect();

    let mut sections: Vec<(&str, String, Option<v1::RedBeforeGreen>)> = vec![
        ("Overview", overview, None),
        ("Risk ranking", risk_text, None),
        (
            "Check status",
            if checks.is_empty() {
                "no checks reported".to_owned()
            } else {
                capped_lines(check_lines, MAX_GUIDE_SUMMARY_BYTES)
            },
            None,
        ),
    ];
    if !threads.is_empty() {
        let mut ordered: Vec<&&v1::ReviewThread> = threads.iter().collect();
        ordered.sort_by_key(|thread| thread.resolved);
        let lines = ordered
            .iter()
            .map(|thread| {
                format!(
                    "{}: {} ({} comments)",
                    truncate_utf8(&ref_id(&thread.r#ref), GUIDE_NAME_BYTES),
                    if thread.resolved { "resolved" } else { "open" },
                    thread.comment_count
                )
            })
            .collect();
        sections.push((
            "Review threads",
            capped_lines(lines, MAX_GUIDE_SUMMARY_BYTES),
            None,
        ));
    }
    if let Some(w) = witness {
        let mut body = format!(
            "{}\nred at {} exit {}, green at {} exit {}\ntests passed {} failed {}",
            truncate_utf8(&w.test_command, 512),
            short_sha(&w.red_at_sha),
            w.red_exit_code,
            short_sha(&w.green_at_sha),
            w.green_exit_code,
            w.tests_passed,
            w.tests_failed,
        );
        if !w.diffstat.trim().is_empty() {
            body.push_str("\nchanged areas:\n");
            body.push_str(truncate_utf8(&w.diffstat, 2048));
        }
        sections.push((
            "Red before green",
            body,
            Some(v1::RedBeforeGreen {
                test_command: w.test_command.clone(),
                test_ids: w.test_ids.clone(),
                red_at_sha: w.red_at_sha.clone(),
                red_exit_code: w.red_exit_code as i32,
                red_output_digest: w.red_output_digest.clone(),
                red_excerpt: w.red_excerpt.clone(),
                green_at_sha: w.green_at_sha.clone(),
                green_exit_code: w.green_exit_code as i32,
                green_output_digest: w.green_output_digest.clone(),
                green_excerpt: w.green_excerpt.clone(),
            }),
        ));
    }
    sections.truncate(MAX_GUIDE_ENTRIES);
    sections
        .into_iter()
        .enumerate()
        .map(
            |(ordinal, (title, body, red_before_green))| v1::GuideEntry {
                r#ref: Some(v1::Ref {
                    kind: "guides".to_owned(),
                    id: format!("guide-{pr_id}-{ordinal:04}"),
                    revision: 1,
                    environment_id: env.to_owned(),
                }),
                pr_id: pr_id.clone(),
                ordinal: ordinal as u64,
                title: truncate_utf8(title, MAX_GUIDE_TITLE_BYTES).to_owned(),
                summary: truncate_utf8(&format!("head {head}\n{body}"), MAX_GUIDE_SUMMARY_BYTES)
                    .to_owned(),
                quote: None,
                red_before_green,
            },
        )
        .collect()
}
