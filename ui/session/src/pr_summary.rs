//! What a pull request changes, how its checks stand and what its review guide says.

use crate::v1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrDiffstat {
    pub file_count: usize,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrChecksSummary {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub running: usize,
    pub pending: usize,
    pub skipped: usize,
    pub cancelled: usize,
    pub failed_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedBeforeGreenEvidenceView {
    pub source_title: String,
    pub test_command: String,
    pub test_ids: Vec<String>,
    pub red_at_sha: String,
    pub red_exit_code: i32,
    pub red_output_digest: String,
    pub red_excerpt: String,
    pub green_at_sha: String,
    pub green_exit_code: i32,
    pub green_output_digest: String,
    pub green_excerpt: String,
    pub verified: bool,
    pub matches_pr_head: bool,
    pub tests_passed: Option<u64>,
    pub tests_failed: Option<u64>,
    pub diffstat: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarrativeSectionView {
    pub title: String,
    pub summary: String,
    pub quote_location: Option<String>,
    pub has_witness: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrReviewNarrativeView {
    pub pr_id: String,
    pub head_sha: String,
    pub stale: bool,
    pub sections: Vec<NarrativeSectionView>,
    pub witnesses: Vec<RedBeforeGreenEvidenceView>,
}

pub fn compute_pr_diffstat(changes: &[&v1::ChangedFile]) -> PrDiffstat {
    let mut additions = 0u64;
    let mut deletions = 0u64;
    for file in changes {
        additions = additions.saturating_add(file.additions);
        deletions = deletions.saturating_add(file.deletions);
    }
    PrDiffstat {
        file_count: changes.len(),
        additions,
        deletions,
    }
}

pub fn summarize_pr_checks(checks: &[&v1::PrCheck]) -> PrChecksSummary {
    let mut summary = PrChecksSummary {
        total: checks.len(),
        ..Default::default()
    };
    for check in checks {
        match check.status.and_then(|s| v1::CheckStatus::try_from(s).ok()) {
            Some(v1::CheckStatus::Success) => summary.passed += 1,
            Some(v1::CheckStatus::Failure) => {
                summary.failed += 1;
                if !check.name.is_empty() {
                    summary.failed_names.push(check.name.clone());
                }
            }
            Some(v1::CheckStatus::Running) => summary.running += 1,
            Some(v1::CheckStatus::Pending) | None => summary.pending += 1,
            Some(v1::CheckStatus::Skipped) => summary.skipped += 1,
            Some(v1::CheckStatus::Cancelled) => summary.cancelled += 1,
        }
    }
    summary
}

fn witness_matches_pr_head(green_at_sha: &str, pr_head_sha: &str) -> bool {
    let green = green_at_sha.trim();
    let head = pr_head_sha.trim();
    if green.is_empty() || head.is_empty() {
        return false;
    }
    green == head
        || (green.len() >= 7 && head.starts_with(green))
        || (head.len() >= 7 && green.starts_with(head))
}

fn project_witness(
    source_title: String,
    witness: &v1::RedBeforeGreen,
    pr_head_sha: &str,
) -> RedBeforeGreenEvidenceView {
    RedBeforeGreenEvidenceView {
        source_title,
        test_command: witness.test_command.clone(),
        test_ids: witness.test_ids.clone(),
        red_at_sha: witness.red_at_sha.clone(),
        red_exit_code: witness.red_exit_code,
        red_output_digest: witness.red_output_digest.clone(),
        red_excerpt: witness.red_excerpt.clone(),
        green_at_sha: witness.green_at_sha.clone(),
        green_exit_code: witness.green_exit_code,
        green_output_digest: witness.green_output_digest.clone(),
        green_excerpt: witness.green_excerpt.clone(),
        verified: witness.red_exit_code != 0
            && witness.green_exit_code == 0
            && !witness.test_command.trim().is_empty()
            && !witness.red_at_sha.trim().is_empty()
            && !witness.green_at_sha.trim().is_empty(),
        matches_pr_head: witness_matches_pr_head(&witness.green_at_sha, pr_head_sha),
        tests_passed: None,
        tests_failed: None,
        diffstat: None,
    }
}

#[doc(hidden)]
pub fn quote_location(quote: &v1::CodeQuote) -> Option<String> {
    let path = quote.path.trim();
    if path.is_empty() {
        return None;
    }
    if quote.start_line == 0 {
        return Some(path.to_owned());
    }
    if quote.end_line > quote.start_line {
        Some(format!("{path}:{}-{}", quote.start_line, quote.end_line))
    } else {
        Some(format!("{path}:{}", quote.start_line))
    }
}

pub fn project_pr_review_narrative(
    snapshot: &akort_client::StoreSnapshot,
    pr: Option<&v1::PullRequest>,
    pr_id: &str,
    attestation: Option<&v1::LaneAttestation>,
) -> PrReviewNarrativeView {
    let pr_head_sha = pr.map(|p| p.head_sha.as_str()).unwrap_or("");
    let mut sections = Vec::new();
    let mut witnesses = Vec::new();

    for entry in snapshot.pr_guide(pr_id) {
        sections.push(NarrativeSectionView {
            title: entry.title.clone(),
            summary: entry.summary.clone(),
            quote_location: entry.quote.as_ref().and_then(quote_location),
            has_witness: entry.red_before_green.is_some(),
        });
        if let Some(witness) = entry.red_before_green.as_ref() {
            witnesses.push(project_witness(entry.title.clone(), witness, pr_head_sha));
        }
    }

    if let Some(attestation) = attestation {
        let stats = Some((attestation.tests_passed, attestation.tests_failed));
        let diffstat =
            (!attestation.diffstat.trim().is_empty()).then(|| attestation.diffstat.clone());
        if let Some(witness) = attestation.red_before_green.as_ref() {
            let matching_idx = witnesses.iter().position(|w| {
                w.test_command == witness.test_command
                    && w.red_at_sha == witness.red_at_sha
                    && w.green_at_sha == witness.green_at_sha
            });
            if let Some(idx) = matching_idx {
                witnesses[idx].tests_passed = stats.map(|(passed, _)| passed);
                witnesses[idx].tests_failed = stats.map(|(_, failed)| failed);
                witnesses[idx].diffstat = diffstat.clone();
            } else {
                let mut projected =
                    project_witness("Lane attestation".to_owned(), witness, pr_head_sha);
                projected.tests_passed = stats.map(|(passed, _)| passed);
                projected.tests_failed = stats.map(|(_, failed)| failed);
                projected.diffstat = diffstat.clone();
                witnesses.push(projected);
            }
        }
    }

    PrReviewNarrativeView {
        pr_id: pr_id.to_owned(),
        head_sha: pr_head_sha.to_owned(),
        stale: snapshot.is_pr_guide_stale(pr_id),
        sections,
        witnesses,
    }
}
