// SPDX-License-Identifier: AGPL-3.0-only
//! Which files are sessions, which are agents, and which are left out.

use super::*;

const S: &str = "projects/p/s.jsonl";

#[test]
fn sessions_started_by_umcode_are_left_out_with_a_notice() {
    let source = Source::new("claude-managed");
    source.write(S, &[user("s", MANAGED), answer("s")]);
    source.write("projects/p/agent-old.jsonl", &agent("s", "old", &[]));
    let found = source.load(&[]);
    assert!(found.plan.threads.is_empty());
    assert_eq!(found.plan.markers.len(), 1);
    assert!(found.plan.markers[0].title.starts_with("2 sessions "));
    assert!(found.counted("umcode_managed_skipped", 2), "{}", found.log);

    let prose = "Why does <t3_context version=\"1\"> show up in my prompt?";
    source.write(
        "projects/p/prose.jsonl",
        &[user("prose", prose), answer("prose")],
    );
    let own = user("own", "My own work");
    let own = with(own, "cwd", json!("/synthetic/.t3/worktrees/p/w"));
    source.write("projects/p/own.jsonl", &[own, answer("own")]);
    source.write(
        "projects/p/weak.jsonl",
        &[
            user("weak", "<runtime_info>plain</runtime_info> My own work"),
            answer("weak"),
        ],
    );
    let found = source.load(&[]);
    let mut sessions = found.sessions();
    sessions.sort_unstable();
    assert_eq!(
        sessions,
        ["projects/p/prose.jsonl", "projects/p/weak.jsonl"]
    );
    assert!(found.titles().contains(&prose));
    assert!(found.counted("umcode_managed_skipped", 3), "{}", found.log);
    assert!(
        found.counted("umcode_ownership_unknown", 1),
        "{}",
        found.log
    );
}

#[test]
fn the_entrypoint_of_the_first_message_tells_who_launched_a_session() {
    let source = Source::new("claude-entrypoint");
    let launched = |id: &str, by: &str| with(user(id, "Review the plan"), "entrypoint", json!(by));
    for (id, by) in [("umcode", "t3-code"), ("own", "cli"), ("script", "sdk-cli")] {
        let path = format!("projects/p/{id}.jsonl");
        source.write(&path, &[launched(id, by), answer(id)]);
    }
    source.write(
        "projects/p/resumed.jsonl",
        &[
            launched("resumed", "cli"),
            answer("resumed"),
            launched("resumed", "t3-code"),
        ],
    );
    // An agent follows its session, whatever launched the process that wrote it.
    let child = agent("own", "child", &[]).into_iter();
    let child: Vec<Value> = child
        .map(|record| with(record, "entrypoint", json!("t3-code")))
        .collect();
    source.write("projects/p/agent-child.jsonl", &child);

    let found = source.load(&["projects/p/own.jsonl"]);
    let mut sessions = found.sessions();
    sessions.sort_unstable();
    assert_eq!(
        sessions,
        [
            "projects/p/own.jsonl",
            "projects/p/resumed.jsonl",
            "projects/p/script.jsonl"
        ]
    );
    assert_eq!(found.parents("projects/p/own.jsonl").len(), 1);
    assert!(found.counted("umcode_managed_skipped", 1), "{}", found.log);
}

#[test]
fn root_sessions_in_umcode_folders_are_managed_while_children_follow_their_parent() {
    let source = Source::new("claude-umcode-folders");
    source.write("projects/p/real.jsonl", &session("real", &[]));
    let real_child: Vec<Value> = agent("real", "child", &[])
        .into_iter()
        .map(|rec| with(rec, "cwd", json!("/synthetic/.t3/worktrees/p/w")))
        .collect();
    source.write("projects/p/agent-child.jsonl", &real_child);
    let env_child = vec![
        of_agent("env-child", user("real", MANAGED)),
        of_agent("env-child", answer("real")),
    ];
    source.write("projects/p/agent-env-child.jsonl", &env_child);

    let bare_wt = with(
        user("bare-wt", "Bare wt"),
        "cwd",
        json!("/synthetic/.t3/worktrees"),
    );
    source.write("projects/p/bare-wt.jsonl", &[bare_wt, answer("bare-wt")]);
    let bare_sc = with(
        user("bare-sc", "Bare sc"),
        "cwd",
        json!("/synthetic/.t3/scratch/"),
    );
    source.write("projects/p/bare-sc.jsonl", &[bare_sc, answer("bare-sc")]);

    let wt = with(
        user("wt", "Wt root"),
        "cwd",
        json!("/synthetic/.t3/worktrees/p/w"),
    );
    source.write("projects/p/wt.jsonl", &[wt, answer("wt")]);
    let wt_child: Vec<Value> = agent("wt", "wt-child", &[])
        .into_iter()
        .map(|rec| with(rec, "cwd", json!("/synthetic/.t3/worktrees/p/w")))
        .collect();
    source.write("projects/p/agent-wt-child.jsonl", &wt_child);

    let sc = with(
        user("sc", "Scratch root"),
        "cwd",
        json!("/synthetic/.t3/scratch/2026-12-28-plain"),
    );
    source.write("projects/p/sc.jsonl", &[sc, answer("sc")]);
    let win = with(
        user("win", "Win scratch"),
        "cwd",
        json!("C:\\u\\.t3\\scratch\\2026-12-28-win"),
    );
    source.write("projects/p/win.jsonl", &[win, answer("win")]);

    let found = source.load(&["projects/p/real.jsonl"]);
    let mut sessions = found.sessions();
    sessions.sort_unstable();
    assert_eq!(
        sessions,
        [
            "projects/p/bare-sc.jsonl",
            "projects/p/bare-wt.jsonl",
            "projects/p/real.jsonl",
        ]
    );
    assert_eq!(
        found.parents("projects/p/real.jsonl"),
        [("child", None), ("env-child", None)].into()
    );
    assert!(found.counted("umcode_managed_skipped", 4), "{}", found.log);
}

#[test]
fn managed_sessions_and_agents_do_not_use_up_the_session_limit() {
    let source = Source::new("claude-many");
    source.write(S, &session("s", &[]));
    source.touch(S, 0);
    for n in 0..200 {
        let id = format!("m{n}");
        let path = format!("projects/p/{id}.jsonl");
        source.write(&path, &[user(&id, MANAGED), answer(&id)]);
        source.touch(&path, 10 + n);
    }
    let found = source.load(&[]);
    assert_eq!(found.sessions(), [S]);
    assert!(
        found.counted("umcode_managed_skipped", 200),
        "{}",
        found.log
    );
    assert!(!found.reports("session_over_limit"), "{}", found.log);
}

#[test]
fn an_envelope_longer_than_the_counted_start_hides_nothing() {
    let source = Source::new("claude-long");
    let filler = "x".repeat(100 * 1024);
    let long = format!("<system-reminder>{filler}</system-reminder>\nFix the build");
    source.write(
        "projects/p/long.jsonl",
        &[user("long", &long), answer("long")],
    );
    let managed = format!("<system-reminder>{filler}</system-reminder>\n{MANAGED}");
    source.write("projects/p/m.jsonl", &[user("m", &managed), answer("m")]);
    let found = source.load(&["projects/p/long.jsonl"]);
    assert_eq!(found.sessions(), ["projects/p/long.jsonl"]);
    assert_eq!(found.titles(), ["Fix the build"]);
    assert!(found.counted("umcode_managed_skipped", 1), "{}", found.log);
    let turns = &found.loaded["thread:projects/p/long.jsonl"];
    assert_eq!(turns.session.as_ref().unwrap().thread_id, "long");
}

#[test]
fn a_title_comes_from_the_first_message_the_user_wrote() {
    let source = Source::new("claude-titles");
    let flagged = |flag: &str| with(user("s", flag), flag, json!(true));
    source.write(
        S,
        &[
            flagged("isMeta"),
            flagged("isCompactSummary"),
            flagged("isSidechain"),
            user("s", "<command-name>/clear</command-name>"),
            answer("s"),
            user("s", "[Request interrupted by user]"),
            user(
                "s",
                "<ide_opened_file>a.rs</ide_opened_file>Rename the crate",
            ),
        ],
    );
    let nameless = user("n", "<local-command-stdout></local-command-stdout>");
    source.write("projects/p/nameless.jsonl", &[nameless, answer("n")]);
    let found = source.load(&[]);
    let mut titles = found.titles();
    titles.sort_unstable();
    assert_eq!(titles, ["Rename the crate", "nameless"]);
}

#[test]
fn legacy_agents_beside_the_sessions_are_linked_by_session_id() {
    let source = Source::new("claude-legacy");
    source.write(S, &session("s", &[]));
    // Its name is not its id.
    source.write("projects/p/renamed.jsonl", &session("r", &[]));
    source.write("projects/q/other.jsonl", &session("other", &[]));
    source.write("projects/p/agent-a.jsonl", &agent("s", "a", &[]));
    source.write("projects/p/b.jsonl", &agent("r", "b", &[]));
    // The name decides, whatever the file says.
    source.write("projects/p/agent-c.jsonl", &session("s", &[]));
    source.write("projects/p/agent-far.jsonl", &agent("other", "far", &[]));
    source.write(
        "projects/p/agent-none.jsonl",
        &[json!({"role": "user", "content": "x"})],
    );
    let renamed = "projects/p/renamed.jsonl";
    let found = source.load(&[S, renamed]);
    let mut sessions = found.sessions();
    sessions.sort_unstable();
    assert_eq!(sessions, [renamed, S, "projects/q/other.jsonl"]);
    assert_eq!(found.parents(S), [("a", None), ("c", None)].into());
    assert_eq!(found.parents(renamed), [("b", None)].into());
    assert!(found.counted("claude_subagent_orphan", 2), "{}", found.log);
}

#[test]
fn a_project_folder_chosen_directly_has_its_agents() {
    let source = Source::new("claude-project");
    source.write("s.jsonl", &session("s", &[]));
    source.write(
        "s/subagents/workflows/w1/agent-a.jsonl",
        &agent("s", "a", &[]),
    );
    let found = source.load(&["s.jsonl"]);
    assert_eq!(found.sessions(), ["s.jsonl"]);
    assert_eq!(found.parents("s.jsonl"), [("a", None)].into());
}

#[test]
fn folders_without_their_session_and_folders_too_deep_are_only_counted() {
    let source = Source::new("claude-orphans");
    source.write(S, &session("s", &[]));
    source.write(
        "projects/p/s/subagents/1/2/3/agent-a.jsonl",
        &agent("s", "a", &[]),
    );
    source.write(
        "projects/p/s/subagents/1/2/3/4/agent-b.jsonl",
        &agent("s", "b", &[]),
    );
    source.write("projects/p/s/subagents/journal.jsonl", &session("s", &[]));
    for id in ["x", "y"] {
        let path = format!("projects/p/gone/subagents/agent-{id}.jsonl");
        source.write(&path, &agent("gone", id, &[]));
    }
    let found = source.load(&[S]);
    assert_eq!(found.sessions(), [S]);
    assert_eq!(found.parents(S), [("a", None)].into());
    assert!(found.counted("claude_subagent_orphan", 2), "{}", found.log);
    assert!(
        found.counted("claude_subagent_folder_too_deep", 1),
        "{}",
        found.log
    );
}

#[test]
fn a_chosen_file_that_is_managed_or_an_agent_is_refused() {
    let source = Source::new("claude-file");
    source.write(S, &session("s", &[]));
    source.write("projects/p/m.jsonl", &[user("m", MANAGED), answer("m")]);
    source.write("projects/p/agent-a.jsonl", &session("s", &[]));
    source.write("projects/p/side.jsonl", &agent("s", "side", &[]));
    source.write("projects/p/s/subagents/plain.jsonl", &session("s", &[]));
    for file in [
        "projects/p/m.jsonl",
        "projects/p/agent-a.jsonl",
        "projects/p/side.jsonl",
        "projects/p/s/subagents/plain.jsonl",
    ] {
        assert!(source.read(file, &[]).is_err(), "{file}");
    }
    let found = source.read(S, &["thread:s.jsonl".to_owned()]).unwrap();
    assert_eq!(found.sessions(), ["s.jsonl"]);
    let turns = &found.loaded["thread:s.jsonl"];
    assert!(turns.session.is_some() && turns.tree.is_none());
}

#[cfg(unix)]
#[test]
fn linked_folders_and_files_are_not_followed() {
    use std::os::unix::fs::symlink;

    let source = Source::new("claude-links");
    let outside = Source::new("claude-outside");
    outside.write("agent-x.jsonl", &agent("s", "x", &[]));
    source.write(S, &session("s", &[]));
    source.write("projects/p/t.jsonl", &session("t", &[]));
    source.write(
        "projects/p/t/subagents/agent-a.jsonl",
        &agent("t", "a", &[]),
    );
    let project = source.root.join("projects/p");
    fs::create_dir(project.join("s")).unwrap();
    symlink(&outside.root, project.join("s/subagents")).unwrap();
    symlink(&outside.root, project.join("t/subagents/more")).unwrap();
    let file = outside.root.join("agent-x.jsonl");
    symlink(&file, project.join("t/subagents/agent-x.jsonl")).unwrap();
    symlink(&file, project.join("linked.jsonl")).unwrap();
    let t = "projects/p/t.jsonl";
    let found = source.load(&[S, t]);
    assert_eq!(found.plan.threads.len(), 2);
    assert!(found.loaded[&format!("thread:{S}")].tree.is_none());
    assert_eq!(found.parents(t), [("a", None)].into());
}

#[test]
fn agent_folders_share_the_listing_budget_of_the_scan() {
    let source = Source::new("claude-budget");
    source.write(S, &session("s", &[]));
    for id in ["a", "b", "c"] {
        let path = format!("projects/p/s/subagents/agent-{id}.jsonl");
        source.write(&path, &agent("s", id, &[]));
    }
    // `projects`, `p`, the session and its folder, then two of its three agents.
    let mut budget = 6;
    let (scan, log) = logged(|| {
        let scan = super::super::scan(&source.root, true, &source.state.0, &mut budget);
        scan.expect("a scan")
    });
    assert_eq!(budget, 0);
    assert_eq!(scan.plan.threads[0].outline.agents.found, 2);
    assert!(log.contains("reason=\"session_listing_budget\""), "{log}");
}

#[test]
fn a_captured_runtime_note_between_code_fences_leaves_the_session_alone() {
    let note = "<runtime_info>In case you're asked: you are running in T3 Code through the Claude Code harness. No need to mention this otherwise.</runtime_info>";
    let blocks = |id: &str, texts: &[&str]| {
        let texts = texts
            .iter()
            .map(|text| json!({"type": "text", "text": text}));
        let mut record = user(id, "");
        record["message"]["content"] = texts.collect::<Vec<_>>().into();
        record
    };
    let source = Source::new("claude-note-blocks");
    let captured = ["Review this captured prompt:\n```xml", note, "```"];
    for (id, texts) in [
        ("own", captured.as_slice()),
        ("umcode", &["> Fix this", note]),
    ] {
        let path = format!("projects/p/{id}.jsonl");
        source.write(&path, &[blocks(id, texts), answer(id)]);
    }
    let found = source.load(&[]);
    assert_eq!(found.sessions(), ["projects/p/own.jsonl"]);
    assert!(found.counted("umcode_managed_skipped", 1), "{}", found.log);
}
