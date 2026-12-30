//! PR diffstat, hunk parsing, quote formatting and review guide fetching.

use super::*;

pub fn format_pr_diffstat(stat: &PrDiffstat) -> String {
    let unit = if stat.file_count == 1 {
        "file"
    } else {
        "files"
    };
    format!(
        "{} {unit} · +{} −{}",
        stat.file_count, stat.additions, stat.deletions
    )
}

pub fn summarize_pr_threads(threads: &[&v1::ReviewThread]) -> PrThreadsSummary {
    let resolved = threads.iter().filter(|t| t.resolved).count();
    let total = threads.len();
    PrThreadsSummary {
        total,
        open: total.saturating_sub(resolved),
        resolved,
    }
}

pub fn pr_header_status_badge(
    pr: Option<&v1::PullRequest>,
    checks: &[&v1::PrCheck],
    lane_gate: Option<&v1::LaneGate>,
) -> (String, PrBadgeTone) {
    if pr.is_none() {
        return ("No PR selected".to_owned(), PrBadgeTone::Neutral);
    }
    let summary = summarize_pr_checks(checks);
    if summary.failed > 0 {
        return (
            format!(
                "{} check{} failing",
                summary.failed,
                if summary.failed == 1 { "" } else { "s" }
            ),
            PrBadgeTone::Failed,
        );
    }
    if summary.running > 0 || summary.pending > 0 {
        return (
            format!("{}/{} checks · Running", summary.passed, summary.total),
            PrBadgeTone::Running,
        );
    }
    if summary.total > 0 {
        return (
            format!("{}/{} checks · Pass", summary.passed, summary.total),
            PrBadgeTone::Positive,
        );
    }
    if let Some(gate) = lane_gate {
        if gate.eligible && gate.blocker_count == 0 {
            return ("Lane gate · Ready".to_owned(), PrBadgeTone::Positive);
        }
        if gate.blocker_count > 0 {
            return (
                format!(
                    "Lane gate · {} blocker{}",
                    gate.blocker_count,
                    if gate.blocker_count == 1 { "" } else { "s" }
                ),
                PrBadgeTone::Failed,
            );
        }
    }
    ("No checks yet".to_owned(), PrBadgeTone::Neutral)
}

fn parse_unified_hunk_header_starts(line: &str) -> Option<(u32, u32)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let range_spec = &rest[..end];
    let mut parts = range_spec.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let old_start = old_part.split(',').next()?.parse::<u32>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<u32>().ok()?;
    Some((old_start, new_start))
}

pub fn parse_hunk_diff_lines(hunk: &v1::Hunk, body: &str) -> Vec<ParsedDiffLine> {
    let mut old_line = hunk.old_start.max(1);
    let mut new_line = hunk.new_start.max(1);
    let mut out = Vec::new();
    for raw in body.lines() {
        if raw.starts_with("@@ ") {
            if let Some((parsed_old, parsed_new)) = parse_unified_hunk_header_starts(raw) {
                old_line = parsed_old.max(1);
                new_line = parsed_new.max(1);
            }
            continue;
        }
        if raw.starts_with("+++") || raw.starts_with("---") {
            continue;
        }
        if let Some(code) = raw.strip_prefix('+') {
            out.push(ParsedDiffLine {
                old_line: None,
                new_line: Some(new_line),
                prefix: '+',
                code: code.to_owned(),
                kind: DiffKind::Added,
            });
            new_line = new_line.saturating_add(1);
        } else if let Some(code) = raw.strip_prefix('-') {
            out.push(ParsedDiffLine {
                old_line: Some(old_line),
                new_line: None,
                prefix: '-',
                code: code.to_owned(),
                kind: DiffKind::Removed,
            });
            old_line = old_line.saturating_add(1);
        } else if let Some(code) = raw.strip_prefix(' ') {
            out.push(ParsedDiffLine {
                old_line: Some(old_line),
                new_line: Some(new_line),
                prefix: ' ',
                code: code.to_owned(),
                kind: DiffKind::Context,
            });
            old_line = old_line.saturating_add(1);
            new_line = new_line.saturating_add(1);
        } else if raw.starts_with('\\') {
            out.push(ParsedDiffLine {
                old_line: None,
                new_line: None,
                prefix: ' ',
                code: raw.to_owned(),
                kind: DiffKind::Context,
            });
        } else {
            out.push(ParsedDiffLine {
                old_line: Some(old_line),
                new_line: Some(new_line),
                prefix: ' ',
                code: raw.to_owned(),
                kind: DiffKind::Context,
            });
            old_line = old_line.saturating_add(1);
            new_line = new_line.saturating_add(1);
        }
    }
    out
}

pub fn default_hunk_quote_range(hunk: &v1::Hunk, lines: &[ParsedDiffLine]) -> (u32, u32) {
    let mut added_span: Option<(u32, u32)> = None;
    for line in lines {
        if line.kind == DiffKind::Added
            && let Some(ln) = line.new_line
        {
            match added_span {
                None => added_span = Some((ln, ln)),
                Some((start, end)) if ln == end.saturating_add(1) => {
                    added_span = Some((start, ln));
                }
                Some(_) => break,
            }
        } else if added_span.is_some() {
            break;
        }
    }
    if let Some(span) = added_span {
        return span;
    }
    if let Some(line) = lines.iter().find_map(|l| l.new_line.or(l.old_line)) {
        return (line, line);
    }
    if hunk.new_start > 0 {
        let end = hunk
            .new_start
            .saturating_add(hunk.new_lines.saturating_sub(1));
        return (hunk.new_start, end);
    }
    if hunk.old_start > 0 {
        let end = hunk
            .old_start
            .saturating_add(hunk.old_lines.saturating_sub(1));
        return (hunk.old_start, end);
    }
    (0, 0)
}

pub fn format_pr_code_quote(
    path: &str,
    start_line: u32,
    end_line: u32,
    head_sha: &str,
) -> Option<String> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let loc = if start_line == 0 {
        path.to_owned()
    } else if end_line > start_line {
        format!("{path}:{start_line}-{end_line}")
    } else {
        format!("{path}:{start_line}")
    };
    let head = head_sha.trim();
    if head.is_empty() {
        Some(format!("[quote {loc}]"))
    } else {
        Some(format!("[quote {loc} @ {head}]"))
    }
}

pub fn format_thread_quote(thread: &v1::ReviewThread, pr_head: &str) -> Option<String> {
    let quote = thread.quote.as_ref()?;
    let sha = if quote.sha.trim().is_empty() {
        pr_head
    } else {
        quote.sha.as_str()
    };
    format_pr_code_quote(&quote.path, quote.start_line, quote.end_line, sha)
}

pub(super) fn ensure_pr_guide_fetched(
    session: &DesktopSession,
    pr_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    let env_id = session.snapshot.environment_id.clone();
    let pr_head = session
        .snapshot
        .prs
        .get(pr_id)
        .map(|pr| pr.head_sha.clone())
        .unwrap_or_default();
    let has_guide = !session.snapshot.pr_guide(pr_id).is_empty();
    let is_stale = session.is_pr_guide_stale(pr_id);
    {
        let state = cx.default_global::<PrFetchState>();
        if !state.should_fetch_pr_guide(&env_id, pr_id, &pr_head, has_guide, is_stale)
            || !state.claim_pr_guide_fetch(&env_id, pr_id, &pr_head, is_stale)
        {
            return;
        }
    }
    let rpc = session.store.review_guide(pr_id);
    let handle = session.rt.spawn(rpc);
    let pr_key = pr_id.to_owned();
    cx.spawn(async move |this, cx| match handle.await {
        Ok(Ok(_)) => {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
        _ => {
            cx.update(|cx| {
                cx.default_global::<PrFetchState>()
                    .release_pr_guide_fetch(&env_id, &pr_key, &pr_head, is_stale);
            });
        }
    })
    .detach();
}
