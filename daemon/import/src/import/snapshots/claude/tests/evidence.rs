// SPDX-License-Identifier: AGPL-3.0-only
//! Which agent launched which, for every form of evidence.

use super::*;

const S: &str = "projects/p/s.jsonl";
const FOLDER: &str = "projects/p/s/subagents";

fn sidecar(tool_use: &str) -> Value {
    json!({
        "agentType": "Explore",
        "description": "<system-reminder>x</system-reminder>Look around",
        "toolUseId": tool_use,
    })
}

fn structured(id: &str, agent: &str) -> Value {
    let result = tool_result("s", id, "Finished");
    with(result, "toolUseResult", json!({"agentId": agent}))
}

/// Session `s`, whose agent `a` holds `in_a`, beside an agent `b`.
fn two_agents(label: &str, in_root: &[Value], in_a: &[Value]) -> Source {
    let source = Source::new(label);
    source.write(S, &session("s", in_root));
    source.write(&format!("{FOLDER}/agent-a.jsonl"), &agent("s", "a", in_a));
    source.write(&format!("{FOLDER}/agent-b.jsonl"), &agent("s", "b", &[]));
    source
}

/// The launch of `a` in the session, as a structured result.
fn launch_of_a() -> [Value; 2] {
    [tool_use("s", "t1", "Agent"), structured("t1", "a")]
}

#[test]
fn sidecars_give_parent_role_and_a_clean_title() {
    let in_root = [tool_use("s", "t1", "Agent")];
    // Any tool may launch an agent that a sidecar vouches for.
    let source = two_agents(
        "claude-sidecar",
        &in_root,
        &[tool_use("s", "t2", "Workflow")],
    );
    source.write(&format!("{FOLDER}/agent-a.meta.json"), &[sidecar("t1")]);
    source.write(&format!("{FOLDER}/agent-b.meta.json"), &[sidecar("t2")]);
    let found = source.load(&[S]);

    assert_eq!(found.sessions(), [S], "no agent is a thread");
    assert_eq!(found.parents(S), [("a", None), ("b", Some("a"))].into());
    assert!(
        !found.reports("claude_subagent_parent_unknown"),
        "{}",
        found.log
    );
    let thread = &found.plan.threads[0];
    assert_eq!(
        (thread.outline.agents.found, thread.outline.agents.kept),
        (2, 2)
    );
    assert!(
        thread.detail.starts_with("2 agents · claude"),
        "{}",
        thread.detail
    );
    for agent in &found.tree(S).agents {
        assert_eq!(agent.title, "Look around");
        assert_eq!(agent.role_key, "researcher");
        assert_eq!(agent.provider.as_deref(), Some("claude"));
        assert_eq!(agent.native_session_id, None, "the file names its parent");
        let texts: Vec<&str> = agent.turns.iter().map(|turn| turn.text.as_str()).collect();
        assert_eq!(texts[0], format!("Task of {}", agent.source_id));
        assert!(
            texts.last().unwrap().contains("Role: Explore."),
            "{texts:?}"
        );
    }
}

#[test]
fn a_nested_launch_without_a_sidecar_is_found_in_its_result() {
    let trailer =
        "It quoted this:\nagentId: a\nagentId: b (use SendMessage to continue)\n<usage>1</usage>";
    for (label, tool, result) in [
        ("claude-result", "Agent", structured("t2", "b")),
        ("claude-trailer", "Task", tool_result("s", "t2", trailer)),
    ] {
        let source = two_agents(label, &launch_of_a(), &[tool_use("s", "t2", tool), result]);
        let found = source.load(&[S]);
        assert_eq!(
            found.parents(S),
            [("a", None), ("b", Some("a"))].into(),
            "{label}"
        );
        assert!(!found.reports("claude_subagent_parent_unknown"), "{label}");
        assert_eq!(found.tree(S).agents[1].title, "Task of b");
    }
}

#[test]
fn text_that_only_mentions_an_agent_is_no_evidence() {
    for (label, launch, result) in [
        (
            "claude-other-tool",
            tool_use("s", "t2", "Bash"),
            structured("t2", "b"),
        ),
        (
            "claude-other-id",
            tool_use("s", "t2", "Agent"),
            tool_result("s", "t9", "agentId: b"),
        ),
        (
            "claude-prose",
            tool_use("s", "t2", "Agent"),
            tool_result("s", "t2", "It said agentId: b"),
        ),
        (
            "claude-quoted-trailer",
            tool_use("s", "t2", "Agent"),
            tool_result("s", "t2", "agentId: b (quoted)\nand then it went on"),
        ),
    ] {
        let source = two_agents(label, &launch_of_a(), &[launch, result]);
        let found = source.load(&[S]);
        assert_eq!(
            found.parents(S),
            [("a", None), ("b", None)].into(),
            "{label}"
        );
        assert!(
            found.counted("claude_subagent_parent_unknown", 1),
            "{label} {}",
            found.log
        );
    }
}

#[test]
fn an_agent_claimed_by_two_transcripts_belongs_to_the_session() {
    let mut in_root = launch_of_a().to_vec();
    in_root.extend([tool_use("s", "t2", "Agent"), structured("t2", "b")]);
    let in_a = [tool_use("s", "t3", "Agent"), structured("t3", "b")];
    let found = two_agents("claude-conflict", &in_root, &in_a).load(&[S]);
    assert_eq!(found.parents(S), [("a", None), ("b", None)].into());
    assert!(
        found.counted("claude_subagent_parent_unknown", 1),
        "{}",
        found.log
    );
}

#[test]
fn agents_that_claim_each_other_are_not_lost() {
    let in_a = [tool_use("s", "t2", "Agent"), structured("t2", "b")];
    let source = two_agents("claude-cycle", &[], &in_a);
    let in_b = [tool_use("s", "t1", "Agent"), structured("t1", "a")];
    source.write(&format!("{FOLDER}/agent-b.jsonl"), &agent("s", "b", &in_b));
    let in_c = [tool_use("s", "t4", "Agent"), structured("t4", "d")];
    source.write(&format!("{FOLDER}/agent-c.jsonl"), &agent("s", "c", &in_c));
    source.write(&format!("{FOLDER}/agent-d.jsonl"), &agent("s", "d", &[]));
    let found = source.load(&[S]);
    let expected = [("a", None), ("b", None), ("c", None), ("d", Some("c"))];
    assert_eq!(found.parents(S), expected.into());
    assert!(
        found.counted("claude_subagent_parent_unknown", 3),
        "{}",
        found.log
    );
    assert!(!found.reports("claude_subagent_orphan"), "{}", found.log);
}

#[test]
fn a_single_agent_needs_no_evidence() {
    let source = Source::new("claude-single");
    source.write(S, &session("s", &[]));
    source.write(&format!("{FOLDER}/agent-a.jsonl"), &agent("s", "a", &[]));
    let found = source.load(&[S]);
    assert_eq!(found.parents(S), [("a", None)].into());
    assert!(
        !found.reports("claude_subagent_parent_unknown"),
        "{}",
        found.log
    );
}

#[test]
fn an_unreadable_sidecar_is_counted_and_replaced_by_the_file() {
    let source = Source::new("claude-bad-sidecar");
    source.write(S, &session("s", &[]));
    source.write(&format!("{FOLDER}/agent-a.jsonl"), &agent("s", "a", &[]));
    fs::write(source.root.join(FOLDER).join("agent-a.meta.json"), "{").unwrap();
    let found = source.load(&[S]);
    assert_eq!(found.tree(S).agents[0].title, "Task of a");
    assert!(
        found.counted("claude_subagent_sidecar_unread", 1),
        "{}",
        found.log
    );
}

#[cfg(unix)]
#[test]
fn a_child_file_that_changed_after_the_scan_is_not_loaded() {
    use crate::import::source::hooks;

    let other_id = agent("s", "x", &[]);
    let other_session = agent("elsewhere", "b", &[]);
    for (label, records) in [("claude-id", other_id), ("claude-claim", other_session)] {
        let source = two_agents(label, &launch_of_a(), &[]);
        let path = source.root.join(FOLDER).join("agent-b.jsonl");
        let lines: String = records.iter().map(|record| format!("{record}\n")).collect();
        hooks::on_before_open(move || fs::write(path, lines).unwrap());
        let found = source.load(&[S]);
        assert_eq!(found.parents(S), [("a", None)].into(), "{label}");
        assert!(found.counted("subagent_file_changed", 1), "{}", found.log);
        let turns = &found.loaded[&format!("thread:{S}")];
        assert_eq!(turns.session, None, "the commit refuses it as drifted");
    }

    let source = two_agents("claude-gone", &launch_of_a(), &[]);
    let path = source.root.join(FOLDER).join("agent-b.jsonl");
    hooks::on_before_open(move || fs::remove_file(path).unwrap());
    let found = source.load(&[S]);
    assert_eq!(found.parents(S), [("a", None)].into());
    assert!(found.counted("subagent_file_missing", 1), "{}", found.log);
    assert!(found.loaded[&format!("thread:{S}")].session.is_some());
}

#[test]
fn only_the_newest_file_of_an_agent_is_evidence() {
    let source = two_agents(
        "claude-old-copy",
        &launch_of_a(),
        &[tool_use("s", "t2", "Agent")],
    );
    let old = format!("{FOLDER}/old/agent-b.jsonl");
    source.write(&old, &agent("s", "b", &[]));
    source.write(&format!("{FOLDER}/old/agent-b.meta.json"), &[sidecar("t2")]);
    source.touch(&old, 1);
    source.touch(&format!("{FOLDER}/agent-b.jsonl"), 2);
    let found = source.load(&[S]);
    assert_eq!(found.parents(S), [("a", None), ("b", None)].into());
    assert!(
        found.counted("claude_session_superseded", 1),
        "{}",
        found.log
    );
}

#[test]
fn an_agent_file_of_another_session_is_left_out() {
    let source = two_agents("claude-foreign", &launch_of_a(), &[]);
    source.write(
        &format!("{FOLDER}/agent-c.jsonl"),
        &agent("other", "c", &[]),
    );
    let found = source.load(&[S]);
    assert_eq!(found.parents(S), [("a", None), ("b", None)].into());
    assert!(
        found.counted("claude_subagent_session_differs", 1),
        "{}",
        found.log
    );
    assert_eq!(found.sessions(), ["projects/p/s.jsonl"]);
}
