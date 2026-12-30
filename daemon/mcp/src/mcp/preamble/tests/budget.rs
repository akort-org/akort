use super::super::*;
use super::*;
use crate::fixture::ids;

fn lines(range: std::ops::RangeInclusive<u64>, body: &str) -> Vec<(u64, String)> {
    range
        .map(|cursor| (cursor, format!("[{cursor}] {body}")))
        .collect()
}

fn cursors_at(critical: u64, normal: u64) -> DeltaCursorState {
    DeltaCursorState {
        critical_cursor_seq: critical,
        normal_cursor_seq: normal,
    }
}

fn assert_whole_entries(
    text: &str,
    entries: impl IntoIterator<Item = (u64, String)>,
    rendered: usize,
) {
    let entries: Vec<String> = entries.into_iter().map(|(_, line)| line).collect();
    let found = text
        .lines()
        .filter(|l| entries.iter().any(|e| e == l))
        .count();
    assert_eq!(found, rendered, "{text}");
    for line in text.lines() {
        let known = entries.iter().any(|e| e == line)
            || line.starts_with("[DELTA ")
            || line.starts_with("[OVERFLOW]");
        assert!(known, "clipped or foreign line {line:?} in {text:?}");
    }
}

#[test]
fn estimator_over_counts_non_ascii_digits_and_punctuation() {
    assert_eq!(estimate_tokens(""), 0);
    assert_eq!(estimate_tokens("日本語"), 9);
    assert_eq!(estimate_tokens(r#"{"a":1}"#), 7);
    assert!(estimate_tokens("hello world") >= "hello world".len() / 4);
}

#[test]
fn tiny_budget_never_advances_cursors_past_unserialized_events() {
    let critical = lines(
        11..=13,
        "critical lock revoked on src/map.rs by the owner lane",
    );
    let normal = lines(
        14..=16,
        "normal status update with some extra detail attached",
    );
    let tools = recommended_reread_tools(CanonicalRole::Lead);
    let start = cursors_at(10, 10);
    for max_tokens in 1..120 {
        let r = render_delta(&critical, &normal, &tools, max_tokens, start, 16);
        assert!(
            estimate_tokens(&r.text) <= max_tokens,
            "{max_tokens}: {}",
            r.text
        );
        assert_whole_entries(
            &r.text,
            critical.iter().chain(&normal).cloned(),
            r.rendered_crit + r.rendered_norm,
        );
        let expected_crit = if r.rendered_crit == critical.len() {
            16
        } else {
            critical
                .get(r.rendered_crit.wrapping_sub(1))
                .map_or(10, |e| e.0)
        };
        assert_eq!(r.next_critical, expected_crit, "{max_tokens}");
        if r.rendered_crit < critical.len() {
            assert_eq!(r.next_normal, 10, "normal must wait behind critical");
        } else if r.rendered_norm < normal.len() && r.deferred_norm > 0 {
            let expected = normal
                .get(r.rendered_norm.wrapping_sub(1))
                .map_or(10, |e| e.0);
            assert_eq!(r.next_normal, expected, "{max_tokens}");
        }
    }
}

#[test]
fn omitted_normal_events_stay_queued_and_are_re_offered() {
    let body = "x".repeat(200);
    let normal = lines(21..=23, &body);
    let tools = recommended_reread_tools(CanonicalRole::Lead);
    let r = render_delta(&[], &normal, &tools, 70, cursors_at(20, 20), 25);
    assert_eq!(r.rendered_norm, 0);
    assert_eq!(r.deferred_norm, 3);
    assert_eq!(
        r.text,
        "[OVERFLOW] 3 more events; read via akort.plan_manage/akort.subtree_read"
    );
    assert!(estimate_tokens(&r.text) <= 70);
    assert_eq!(r.next_normal, 20);

    let r = render_delta(&[], &normal, &tools, 3, cursors_at(20, 20), 25);
    assert_eq!(r.text, "");
    assert_eq!((r.next_critical, r.next_normal), (25, 20));

    let again = render_delta(&[], &normal, &tools, 70, cursors_at(25, r.next_normal), 25);
    assert_eq!(again.deferred_norm, 3);
    assert_eq!(again.next_normal, 20);
}

#[test]
fn critical_events_are_never_summarized_away() {
    let critical = lines(31..=32, &"y".repeat(200));
    let normal = lines(33..=33, "normal");
    let tools = recommended_reread_tools(CanonicalRole::Lead);
    let r = render_delta(&critical, &normal, &tools, 70, cursors_at(30, 30), 33);
    assert_eq!(r.rendered_crit, 0);
    assert_eq!((r.next_critical, r.next_normal), (30, 30));
    assert!(!r.text.contains("not shown"));
}

#[test]
fn worst_case_non_ascii_json_events_stay_under_the_cap() {
    let json = format!(
        r#"{{"k":"{}","n":[1,2,3,4,5,6,7,8,9]}}"#,
        "日本語".repeat(14)
    );
    let critical = lines(1..=40, &json);
    let normal = lines(41..=140, &json);
    let tools = recommended_reread_tools(CanonicalRole::Root);
    let r = render_delta(
        &critical,
        &normal,
        &tools,
        MAX_DELTA_PREAMBLE_TOKENS,
        cursors_at(0, 0),
        140,
    );
    assert!(estimate_tokens(&r.text) <= MAX_DELTA_PREAMBLE_TOKENS);
    assert!(r.text.chars().count() <= MAX_DELTA_PREAMBLE_TOKENS);
    assert!(r.rendered_crit > 0 && r.deferred_crit > 0);
    assert_whole_entries(
        &r.text,
        critical.iter().chain(&normal).cloned(),
        r.rendered_crit,
    );
}

#[tokio::test]
async fn tiny_budget_build_keeps_cursors_and_emits_zero_bytes() {
    let dir = TempDir::new("tiny-budget");
    let daemon = open_seeded(&dir);
    initialize_cursors_at_head(&daemon, "agent-w001")
        .await
        .expect("init cursors");
    let before = read_cursors(&daemon, "agent-w001").await.expect("cursors");
    for i in 0..3u64 {
        daemon
            .host(move |tx| {
                let mut node = tx
                    .get::<v1::PlanNode>(ids::NODE_MAP_VIEW)
                    .cloned()
                    .expect("node");
                node.revision += 1;
                node.title = Some(format!("tiny-{i}"));
                tx.put(node);
                Ok(())
            })
            .await
            .expect("host")
            .expect("emit normal event");
    }

    let tiny = DeltaPreambleBuilder::new().with_max_tokens(1);
    let res = tiny
        .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
        .await
        .expect("tiny build");
    assert!(res.is_clean());
    assert_eq!(res.as_str(), "");
    assert_eq!(
        res.pending_cursors().critical_cursor_seq,
        before.critical_cursor_seq
    );
    assert_eq!(
        res.pending_cursors().normal_cursor_seq,
        before.normal_cursor_seq
    );

    let expired = tiny
        .build(&daemon, "agent-w001", Some("stale-epoch-000"))
        .await
        .expect("tiny expired build");
    assert!(expired.is_clean(), "{expired:?}");
    assert_eq!(
        expired.pending_cursors().normal_cursor_seq,
        before.normal_cursor_seq
    );

    let small = DeltaPreambleBuilder::new().with_max_tokens(48);
    let expired = small
        .build(&daemon, "agent-w001", Some("stale-epoch-000"))
        .await
        .expect("small expired build");
    assert!(expired.is_snapshot_expired());
    assert!(expired.estimated_tokens() <= 48);
    assert!(expired.as_str().starts_with("[SNAPSHOT_EXPIRED] cut="));
    assert_eq!(expired.pending_cursors().normal_cursor_seq, daemon.head());

    daemon.shutdown();
}

#[test]
fn overflow_pointer_names_plan_manage_and_subtree_read() {
    let lead_tools = recommended_reread_tools(CanonicalRole::Lead);
    let pointer = format_overflow_pointer(0, 7, &lead_tools);
    assert_eq!(
        pointer,
        "[OVERFLOW] 7 more events; read via akort.plan_manage/akort.subtree_read"
    );
    assert!(format_overflow_pointer(1, 0, &[]).ends_with("read via akort.plan_manage"));
    for role in CanonicalRole::ALL {
        for tool in recommended_reread_tools(role) {
            assert!(
                McpTool::from_name(&tool).is_some(),
                "{tool} is not a catalog tool"
            );
        }
    }
}

#[test]
fn doc_hints_render_bounded_pointers_and_nothing_when_empty() {
    let base = build_role_instructions(CanonicalRole::Implementer);
    assert_eq!(
        render_doc_hints(&NoDocHints.matching_doc_ids("agent-w001", &["a.rs".into()])),
        ""
    );
    assert_eq!(base.with_doc_hints(&[]), base);

    let hints: Vec<DocHint> = (0..12)
        .map(|i| DocHint {
            id: format!("doc-{i:02}"),
            summary: format!("background summary number {i} for the matching owned path"),
            kind: if i == 7 {
                DocKind::Invariant
            } else {
                DocKind::Background
            },
        })
        .collect();
    let rendered = render_doc_hints(&hints);
    assert!(
        estimate_tokens(&rendered) <= MAX_DOC_HINT_TOKENS,
        "{rendered}"
    );
    assert!(
        rendered.starts_with("- [kind=invariant] doc-07 — "),
        "{rendered}"
    );
    assert!(!rendered.contains("doc-11"));
    let with_docs = base.with_doc_hints(&hints);
    with_docs.verify_bounds().expect("bounded");
    assert_eq!(with_docs.static_prefix(), base.static_prefix());
    assert!(
        with_docs
            .render()
            .contains("## Matching Docs\n- [kind=invariant] doc-07")
    );
}

#[tokio::test]
async fn advisories_reach_only_the_parent_lead_on_the_normal_stream() {
    use crate::mcp::advisories::{AdvisoryKind, AdvisoryTracker, AdvisoryTrigger};

    let dir = TempDir::new("advisory");
    let daemon = open_seeded(&dir);
    daemon
        .host(|tx| {
            for (id, parent, role) in [
                ("agent-adv-lead", ids::AGENT_COORDINATOR, "lead"),
                ("agent-adv-worker", "agent-adv-lead", "implementer"),
                ("agent-adv-root-child", ids::AGENT_COORDINATOR, "researcher"),
            ] {
                tx.internal()
                    .agents
                    .entry(id.into())
                    .or_default()
                    .mission_id = ids::MISSION_LIVE.into();
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", id, 1)),
                    parent_id: Some(parent.into()),
                    thread_id: format!("thread-{id}"),
                    role_key: role.into(),
                    state: Some(v1::AgentState::Running as i32),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed agents");
    for agent in ["agent-adv-lead", "agent-adv-worker", ids::AGENT_COORDINATOR] {
        initialize_cursors_at_head(&daemon, agent)
            .await
            .expect("init");
    }

    let trigger = |agent: &str, kind| AdvisoryTrigger {
        kind,
        agent_id: agent.into(),
        context_tokens: 151_000,
        input_tokens: 0,
        tool_calls: 31,
        elapsed: std::time::Duration::ZERO,
    };
    let tracker = AdvisoryTracker::new();
    let to = tracker
        .deliver(
            &daemon,
            &trigger("agent-adv-worker", AdvisoryKind::HighContext),
        )
        .await
        .expect("deliver");
    assert_eq!(to.as_deref(), Some("agent-adv-lead"));
    let to_root = tracker
        .deliver(
            &daemon,
            &trigger("agent-adv-root-child", AdvisoryKind::ResearchCheckin),
        )
        .await
        .expect("deliver");
    assert_eq!(to_root, None, "advisories never wake Root");

    let builder = DeltaPreambleBuilder::new();
    let lead = builder
        .build(&daemon, "agent-adv-lead", Some(daemon.stream_epoch()))
        .await
        .expect("lead preamble");
    let PreambleResult::Delta {
        ref text,
        critical_count,
        normal_count,
        ..
    } = lead
    else {
        panic!("expected delta, got {lead:?}");
    };
    assert_eq!((critical_count, normal_count), (0, 1));
    assert!(text.starts_with("[DELTA NORMAL]\n"), "{text}");
    assert!(
        text.contains("[Advisory] Advisory: agent-adv-worker reached 151k context (31 calls).")
    );
    assert!(
        text.contains(
            "favor spawning fresh narrow slices instead of growing one monolithic worker."
        )
    );

    for other in [ids::AGENT_COORDINATOR, "agent-adv-worker"] {
        let res = builder
            .build(&daemon, other, Some(daemon.stream_epoch()))
            .await
            .expect("build");
        assert!(res.is_clean(), "{other} must not see the advisory: {res:?}");
        assert_eq!(res.as_str().len(), 0);
    }
    daemon.shutdown();
}
