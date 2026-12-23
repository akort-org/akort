//! Wave 3C review submission.

use super::super::schema::REVIEW_MAX_ANCHORS;
use super::super::*;

fn parse_code_kind(raw: &str) -> Result<v1::CodeKind, McpError> {
    match raw {
        "production" => Ok(v1::CodeKind::Production),
        "test_harness" => Ok(v1::CodeKind::TestHarness),
        "tooling" => Ok(v1::CodeKind::Tooling),
        "local_cache_sidecar" => Ok(v1::CodeKind::LocalCacheSidecar),
        other => Err(McpError::InvalidArgument(format!(
            "unknown code_kind {other:?}"
        ))),
    }
}

/// Shared by blocking findings and follow-ups: `code_kind`, bounded non-empty `anchors`, `silent_false_pass`.
fn parse_triage_fields(
    code_kind: Option<String>,
    anchors: Option<Vec<String>>,
    silent_false_pass: Option<bool>,
) -> Result<(Option<i32>, Vec<String>, bool), McpError> {
    let code_kind = code_kind
        .as_deref()
        .map(parse_code_kind)
        .transpose()?
        .map(|kind| kind as i32);
    let anchors = anchors.unwrap_or_default();
    if anchors.len() > REVIEW_MAX_ANCHORS || anchors.iter().any(|anchor| anchor.trim().is_empty()) {
        return Err(McpError::InvalidArgument(format!(
            "anchors must be at most {REVIEW_MAX_ANCHORS} non-empty strings"
        )));
    }
    Ok((code_kind, anchors, silent_false_pass.unwrap_or(false)))
}

pub(in crate::mcp::tools) async fn dispatch_review_submit(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "node_id",
            "expected_revision",
            "reviewed_sha",
            "review_slot_id",
            "review_generation",
            "review_round",
            "verdict",
            "blocking_findings",
            "follow_ups",
            "batch_ref",
            "client_request_id",
        ],
    )?;
    let node_id = req_str(args, "node_id")?;
    let expected_revision = req_u64(args, "expected_revision")?;
    let reviewed_sha = req_str(args, "reviewed_sha")?.to_owned();
    let review_slot_id = req_str(args, "review_slot_id")?.to_owned();
    let review_generation = req_u64(args, "review_generation")?;
    let review_round = u32::try_from(req_u64(args, "review_round")?)
        .map_err(|_| McpError::InvalidArgument("review_round out of range".into()))?;
    let verdict = parse_verdict(req_str(args, "verdict")?)?;
    let batch_ref = opt_ref(args, "batch_ref")?;

    let blocking_findings: Vec<v1::FindingInput> = match args.get("blocking_findings") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => {
            let parsed: Vec<BlockingFindingInput> =
                serde_json::from_value(raw.clone()).map_err(|err| {
                    McpError::InvalidArgument(format!("invalid blocking_findings: {err}"))
                })?;
            parsed
                .into_iter()
                .map(|item| {
                    let severity = parse_severity(&item.severity)?;
                    if item.summary.trim().is_empty() || item.affected_node_id.is_empty() {
                        return Err(McpError::InvalidArgument(
                            "blocking finding requires non-empty summary and affected_node_id"
                                .into(),
                        ));
                    }
                    let (code_kind, anchors, silent_false_pass) =
                        parse_triage_fields(item.code_kind, item.anchors, item.silent_false_pass)?;
                    Ok(v1::FindingInput {
                        severity: Some(severity as i32),
                        summary: item.summary,
                        affected_node_id: item.affected_node_id,
                        evidence_ref: item.evidence_ref.map(JsonRef::into_proto),
                        anchors,
                        code_kind,
                        silent_false_pass,
                    })
                })
                .collect::<Result<Vec<_>, McpError>>()?
        }
    };

    let follow_ups: Vec<v1::FollowUp> = match args.get("follow_ups") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => {
            let parsed: Vec<FollowUpInput> = serde_json::from_value(raw.clone())
                .map_err(|err| McpError::InvalidArgument(format!("invalid follow_ups: {err}")))?;
            parsed
                .into_iter()
                .map(|item| {
                    let kind = parse_follow_up_kind(&item.kind)?;
                    if item.summary.trim().is_empty() || item.affected_node_id.is_empty() {
                        return Err(McpError::InvalidArgument(
                            "follow_up requires non-empty summary and affected_node_id".into(),
                        ));
                    }
                    let (code_kind, anchors, silent_false_pass) =
                        parse_triage_fields(item.code_kind, item.anchors, item.silent_false_pass)?;
                    Ok(v1::FollowUp {
                        kind: Some(kind as i32),
                        summary: item.summary,
                        affected_node_id: item.affected_node_id,
                        evidence_ref: item.evidence_ref.map(JsonRef::into_proto),
                        anchors,
                        code_kind,
                        silent_false_pass,
                    })
                })
                .collect::<Result<Vec<_>, McpError>>()?
        }
    };

    let target = default_target(daemon, actor, None, Some(node_id), None, None, None);
    let receipt = daemon
        .submit(
            actor,
            v1::ReviewSubmitRequest {
                meta: build_meta(request_id, actor, target, expected_revision),
                reviewed_sha,
                review_slot_id,
                review_generation,
                review_round,
                verdict: Some(v1::ReviewVerdict {
                    verdict: Some(verdict as i32),
                    blocking_findings,
                    follow_ups,
                    batch_ref,
                }),
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triage_fields_decode_and_reject_bad_input() {
        let (kind, anchors, silent) = parse_triage_fields(
            Some("local_cache_sidecar".into()),
            Some(vec!["a.rs:1".into()]),
            Some(true),
        )
        .expect("valid");
        assert_eq!(kind, Some(v1::CodeKind::LocalCacheSidecar as i32));
        assert_eq!(anchors, ["a.rs:1"]);
        assert!(silent);
        assert_eq!(
            parse_triage_fields(None, None, None).expect("defaults"),
            (None, vec![], false)
        );
        for bad in [
            parse_triage_fields(Some("prod".into()), None, None),
            parse_triage_fields(None, Some(vec!["x".into(); REVIEW_MAX_ANCHORS + 1]), None),
            parse_triage_fields(None, Some(vec![" ".into()]), None),
        ] {
            assert!(matches!(bad, Err(McpError::InvalidArgument(_))));
        }
        assert!(
            parse_triage_fields(None, Some(vec!["x".into(); REVIEW_MAX_ANCHORS]), None).is_ok()
        );
    }
}
