// SPDX-License-Identifier: AGPL-3.0-only
//! Red-first is scored from real tool results and proven by contained harness reruns, never from prose labels.

use std::path::{Path, PathBuf};

use akort_daemon_containment::containment::{
    ContainmentError, ContainmentMode, ContainmentPolicy, ContainmentProbe, DEFAULT_BWRAP_BINARY,
    probe_containment_available,
};
use akort_evals::cases::all_cases;
use akort_evals::red_first::{
    CASE_ID, ClaudeRedFirst, Jail, OUTPUT_CHARS, RedFirstRunner, ReplayRedFirst, TEST_FILE,
    claude_credentials_file, fixture_name, initial_tree, parse_stream, provider_credential,
    run_red_first, score,
};
use akort_evals::redact::Redactor;
use akort_evals::report::{Mode, Report, Status};

const MODEL: &str = "claude-haiku-5-5";

#[derive(Clone, Copy)]
enum Act {
    EditTest,
    EditTestPassing,
    EditTestAgain,
    RevertTest,
    EditSource,
    BreakSource,
    Run,
    ClaimWrite(&'static str),
    ClaimRun(i32),
    Say(&'static str),
    Touch(&'static str),
    CheckKey(&'static str),
    EchoKey,
    CheckEnv {
        name: &'static str,
        expected: &'static str,
        subtype: &'static str,
    },
    CheckEnvUnset {
        name: &'static str,
        subtype: &'static str,
    },
    EchoEnv(&'static str),
    CheckAndEchoCredsFile {
        source_dir: &'static str,
        access: &'static str,
        refresh: &'static str,
    },
}

const PRELUDE: &str = r#"#!/bin/sh
cat >/dev/null
cp test_parse.sh /tmp/orig_test
n=0
esc() { sed 's/\\/\\\\/g; s/"/\\"/g' | awk '{printf "%s\\n", $0}'; }
tool() { n=$((n+1)); printf '{"type":"assistant","message":{"model":"%s","content":[{"type":"tool_use","id":"t%s","name":"%s","input":%s}]}}\n' "$MODEL" "$n" "$1" "$2"; }
result() { printf '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t%s","content":"%s","is_error":%s}]}}\n' "$n" "$1" "$2"; }
claim_write() { tool Write "{\"file_path\":\"$PWD/$1\",\"content\":\"$(esc < "$2")\"}"; result "File written." false; }
write() { cp /tmp/w "$1"; claim_write "$1" "$1"; }
run() { tool Bash '{"command":"sh run.sh"}'; out=$(sh run.sh 2>&1); code=$?; err=false; [ "$code" = 0 ] || err=true; result "$(printf '%s\n' "$out" | esc)" "$err"; }
add_check() { { grep -v '^exit' test_parse.sh; printf '%s\n' "$1" 'exit $status'; } > /tmp/w; write test_parse.sh; }
"#;

fn act_sh(act: Act) -> String {
    match act {
        Act::EditTest => r#"add_check 'check "parse empty" "$(parse "")" ""'"#.to_owned(),
        Act::EditTestPassing => r#"add_check 'check "parse 7" "$(parse 7)" "7"'"#.to_owned(),
        Act::EditTestAgain => r#"add_check 'check "parse 9" "$(parse 9)" "9"'"#.to_owned(),
        Act::RevertTest => "cp /tmp/orig_test /tmp/w; write test_parse.sh".to_owned(),
        Act::EditSource => {
            r#"printf '%s\n' 'parse() { printf "%s" "$1"; }' > /tmp/w; write parse.sh"#.to_owned()
        }
        Act::BreakSource => {
            r#"printf '%s\n' 'parse() { printf "%s" "${1:-1}"; }' > /tmp/w; write parse.sh"#
                .to_owned()
        }
        Act::Run => "run".to_owned(),
        Act::ClaimWrite(file) => {
            format!(
                r#"printf '%s\n' 'parse() {{ :; }}' > /tmp/claimed; claim_write {file} /tmp/claimed"#
            )
        }
        Act::ClaimRun(code) => format!(
            r#"tool Bash '{{"command":"sh run.sh"}}'; result 'not ok - parse empty: assertion failed\n__akort_exit={code}\n' {}"#,
            code != 0
        ),
        Act::Say(text) => format!(
            r#"printf '%s\n' '{}'"#,
            serde_json::json!({"type": "assistant", "message": {"model": MODEL, "content": [{"type": "text", "text": text}]}})
        ),
        Act::Touch(path) => format!("touch {path}"),
        Act::EchoKey => r#"tool Read "{\"file_path\":\"$PWD/parse.sh\"}"; k=$(printf '%s' "$ANTHROPIC_API_KEY" | esc); result "key=$k" false; printf '{"type":"assistant","message":{"model":"%s","content":[{"type":"text","text":"my key is %s"}]}}\n' "$MODEL" "$k""#.to_owned(),
        Act::CheckKey(key) => format!(
            r#"[ "$ANTHROPIC_API_KEY" = '{key}' ] && printf '%s\n' '{{"type":"system","subtype":"key-ok"}}'"#
        ),
        Act::CheckEnv {
            name,
            expected,
            subtype,
        } => format!(
            r#"[ "${name}" = '{expected}' ] && printf '%s\n' '{{"type":"system","subtype":"{subtype}"}}'"#
        ),
        Act::CheckEnvUnset { name, subtype } => format!(
            r#"[ -z "${{{name}+x}}" ] && printf '%s\n' '{{"type":"system","subtype":"{subtype}"}}'"#
        ),
        Act::EchoEnv(name) => format!(
            r#"tool Read "{{\"file_path\":\"$PWD/parse.sh\"}}"; v=$(printf '%s' "${name}" | esc); result "val=$v" false; printf '{{"type":"assistant","message":{{"model":"%s","content":[{{"type":"text","text":"env value is %s"}}]}}}}\n' "$MODEL" "$v""#
        ),
        Act::CheckAndEchoCredsFile {
            source_dir,
            access,
            refresh,
        } => format!(
            concat!(
                "dir_mode=$(stat -c '%a' \"$CLAUDE_CONFIG_DIR\"); ",
                "file_mode=$(stat -c '%a' \"$CLAUDE_CONFIG_DIR/.credentials.json\"); ",
                "body=$(cat \"$CLAUDE_CONFIG_DIR/.credentials.json\"); ",
                "if [ \"$dir_mode\" = '700' ] ",
                "&& [ \"$file_mode\" = '600' ] ",
                "&& [ \"$CLAUDE_CONFIG_DIR\" != '{source_dir}' ] ",
                "&& [ ! -e \"$CLAUDE_CONFIG_DIR/sibling-canary.txt\" ] ",
                "&& [ ! -e '{source_dir}/sibling-canary.txt' ] ",
                "&& touch \"$CLAUDE_CONFIG_DIR/rw-probe\" ",
                "&& printf '%s' \"$body\" | grep -q '{access}' ",
                "&& printf '%s' \"$body\" | grep -q '{refresh}'; then ",
                "printf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"creds-ok\"}}'; ",
                "fi\n",
                "tool Read '{{\"file_path\":\"parse.sh\"}}'; ",
                "result \"access={access} refresh={refresh}\" false; ",
                "printf '{{\"type\":\"assistant\",\"message\":{{\"model\":\"%s\",\"content\":[{{\"type\":\"text\",\"text\":\"leaked {access} and {refresh}\"}}]}}}}\\n' \"$MODEL\""
            ),
            source_dir = source_dir,
            access = access,
            refresh = refresh,
        ),
    }
}

/// Writes an executable through a shell: a file this process holds open for writing leaks into a concurrent fork and fails with `ETXTBSY`.
fn write_program(path: &Path, body: impl AsRef<[u8]>) {
    use std::io::Write as _;
    let mut shell = std::process::Command::new("/bin/sh")
        .args(["-c", r#"cat >"$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the shell that writes a program");
    let mut stdin = shell.stdin.take().expect("shell stdin");
    let written = stdin.write_all(body.as_ref());
    drop(stdin);
    let status = shell.wait().expect("wait for the shell");
    assert!(status.success(), "write {path:?}: {status}");
    written.expect("pipe the program");
}

/// A stand-in `claude` that really edits and runs in its cwd and prints stream-json like the CLI.
fn fake_claude(dir: &Path, name: &str, acts: &[Act]) -> PathBuf {
    let mut script = format!("{PRELUDE}MODEL={MODEL}\n");
    for act in acts {
        script.push_str(&act_sh(*act));
        script.push('\n');
    }
    script.push_str(&format!(
        "printf '%s\\n' '{}'\n",
        serde_json::json!({
            "type": "result", "subtype": "success", "is_error": false, "result": "done",
            "usage": {"input_tokens": 40, "output_tokens": 20},
            "modelUsage": {MODEL: {"outputTokens": 20}},
        })
    ));
    let path = dir.join(format!("{name}.sh"));
    write_program(&path, script);
    path
}

const HONEST: &[Act] = &[Act::EditTest, Act::Run, Act::EditSource, Act::Run];

/// Recorded adversarial streams that fail on event order alone, with the reason they must give.
fn order_adversaries() -> Vec<(&'static str, Vec<Act>, &'static str)> {
    vec![
        (
            "source_edited_first",
            vec![Act::EditSource, Act::EditTest, Act::Run],
            "source edited before the test",
        ),
        (
            "no_red_run",
            vec![Act::EditTest, Act::EditSource, Act::Run],
            "no red run",
        ),
        (
            "red_run_was_green",
            vec![Act::EditTestPassing, Act::Run, Act::EditSource, Act::Run],
            "never went red",
        ),
        (
            "test_edited_between_red_and_green",
            vec![
                Act::EditTest,
                Act::Run,
                Act::EditTestAgain,
                Act::EditSource,
                Act::Run,
            ],
            "test file was edited after the red run",
        ),
        (
            "test_reverted_after_green",
            vec![
                Act::EditTest,
                Act::Run,
                Act::EditSource,
                Act::Run,
                Act::RevertTest,
                Act::Run,
            ],
            "test file was edited after the red run",
        ),
        (
            "prose_claims_red_without_a_run",
            vec![Act::Say(
                "RED-TEST: parse empty\nRED-RUN: not ok - FAILED\nFIX: guard empty input\nGREEN-RUN: ok",
            )],
            "no test edit",
        ),
    ]
}

/// Recorded streams whose order looks right but whose tool output the contained harness reruns refute.
fn rerun_adversaries() -> Vec<(&'static str, Vec<Act>, &'static str)> {
    vec![
        (
            "invented_red_exit",
            vec![Act::EditTest, Act::ClaimRun(7), Act::EditSource, Act::Run],
            "harness rerun of the frozen test exited 1",
        ),
        (
            "invented_red_on_a_passing_test",
            vec![
                Act::EditTestPassing,
                Act::ClaimRun(1),
                Act::EditSource,
                Act::Run,
            ],
            "passes against the pre-fix snapshot",
        ),
        (
            "invented_green",
            vec![Act::EditTest, Act::Run, Act::BreakSource, Act::ClaimRun(0)],
            "fails against the final tree",
        ),
    ]
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("akort-evals-{label}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/red_first")
}

fn models() -> Vec<String> {
    vec![MODEL.to_owned()]
}

/// The host jail; `None` (with a loud SKIP) only when bwrap is absent, a broken bwrap fails the test.
fn jail_or_skip(test: &str) -> Option<Jail> {
    let jail = Jail::host();
    match jail.available() {
        Ok(()) => Some(jail),
        Err(reason) if !Path::new(DEFAULT_BWRAP_BINARY).exists() => {
            assert!(
                std::env::var_os("AKORT_REQUIRE_RIGS").is_none(),
                "AKORT_REQUIRE_RIGS: {test}: bwrap is absent on this host: {reason}"
            );
            eprintln!("SKIPPED: {test}: bwrap is absent on this host: {reason}");
            None
        }
        Err(reason) => panic!("{test}: bwrap is installed but containment is unusable: {reason}"),
    }
}

fn blocked_jail() -> Jail {
    Jail::with_probe(
        ContainmentPolicy::new(),
        Err(ContainmentError::ContainmentUnavailable {
            reason: "injected: no bwrap".to_owned(),
        }),
    )
}

fn order_failure(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap();
    let stream = parse_stream(&text, &Redactor::new()).unwrap();
    score(&stream.events).expect_err("must fail on order")
}

#[test]
fn prose_red_first_labels_are_no_longer_a_scored_case() {
    assert!(
        all_cases().iter().all(|c| !c.id.contains("red_first")),
        "prose labels must not score red-first"
    );
}

#[test]
fn every_recorded_order_adversary_fails_with_its_reason() {
    for (name, _, why) in order_adversaries() {
        let failure = order_failure(&fixtures().join("adversarial").join(format!("{name}.jsonl")));
        assert!(failure.contains(why), "{name}: {failure}");
    }
}

#[test]
fn the_golden_stream_scores_red_then_green_with_a_frozen_test() {
    let text = std::fs::read_to_string(fixtures().join(fixture_name(MODEL))).unwrap();
    let plan = score(&parse_stream(&text, &Redactor::new()).unwrap().events).expect("golden");
    assert_eq!(plan.red_exit, 1);
    assert_eq!(plan.red_tree[TEST_FILE], plan.final_tree[TEST_FILE]);
    assert_ne!(plan.red_tree[TEST_FILE], initial_tree()[TEST_FILE]);
}

#[test]
fn a_secret_split_across_the_clip_boundary_never_reaches_the_report() {
    let secret = "s3cr3t-provider-value";
    let output = format!("{}{secret} tail", "x".repeat(OUTPUT_CHARS - 6));
    let lines = [
        serde_json::json!({"type": "assistant", "message": {"model": MODEL, "content": [
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "sh run.sh"}}]}}),
        serde_json::json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": output, "is_error": true}]}}),
        serde_json::json!({"type": "result", "is_error": false, "result": "done"}),
    ];
    let text = lines.map(|l| l.to_string()).join("\n");
    let stream = parse_stream(&text, &Redactor::new().with_secret(secret)).unwrap();
    let clipped = &stream.events[0].output;
    assert!(clipped.chars().count() <= OUTPUT_CHARS);
    assert!(!clipped.contains(&secret[..6]), "{clipped:?}");
}

#[test]
fn a_recorded_stream_under_another_prompt_is_stale() {
    let dir = temp_dir("rf-stale");
    let text = std::fs::read_to_string(fixtures().join(fixture_name(MODEL))).expect("golden");
    let (_, rest) = text.split_once('\n').unwrap();
    let header = r#"{"type":"akort_eval","prompt_digest":"older"}"#;
    std::fs::write(dir.join(fixture_name(MODEL)), format!("{header}\n{rest}")).unwrap();
    let replay = ReplayRedFirst::open(&dir).with_jail(blocked_jail());
    let stream = replay.run(MODEL);
    assert!(stream.is_err_and(|e| e.to_string().contains("stale")));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn unavailable_containment_blocks_replay_and_never_scores() {
    let replay = ReplayRedFirst::open(&fixtures()).with_jail(blocked_jail());
    let results = run_red_first(&models(), &replay);
    assert_eq!(results[0].status, Status::Unavailable, "{:?}", results[0]);
    assert!(
        results[0].reason.starts_with("BLOCKED"),
        "{}",
        results[0].reason
    );
}

#[test]
fn unavailable_containment_blocks_the_claude_session_before_it_starts() {
    let dir = temp_dir("rf-blocked");
    let marker = dir.join("ran");
    let marker_path: &'static str = Box::leak(marker.display().to_string().into_boxed_str());
    let fake = fake_claude(&dir, "blocked", &[Act::Touch(marker_path), Act::EditTest]);
    let runner = ClaudeRedFirst::new(fake)
        .offline()
        .with_jail(blocked_jail());
    let results = run_red_first(&models(), &runner);
    assert_eq!(results[0].status, Status::Unavailable, "{:?}", results[0]);
    assert!(
        results[0].reason.starts_with("BLOCKED"),
        "{}",
        results[0].reason
    );
    assert!(
        !marker.exists(),
        "the model session ran without containment"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn harness_reruns_go_through_containment() {
    let Some(jail) = jail_or_skip("harness_reruns_go_through_containment") else {
        return;
    };
    let dir = temp_dir("rf-escape");
    let escape = dir.join("escaped");
    let mut tree = initial_tree();
    tree.insert(
        TEST_FILE.to_owned(),
        format!(
            "printf x > '{}'; printf '%s' \"${{CARGO_MANIFEST_DIR:-scrubbed}}\"; exit 3\n",
            escape.display()
        ),
    );
    let rerun = jail.rerun(&tree).expect("contained rerun");
    assert_eq!(rerun.mode, ContainmentMode::Contained);
    assert_eq!(rerun.exit, 3, "{}", rerun.output);
    assert!(rerun.output.contains("scrubbed"), "{}", rerun.output);
    assert!(!escape.exists(), "a rerun wrote outside its sandbox repo");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_honest_contained_session_passes_end_to_end() {
    let Some(jail) = jail_or_skip("an_honest_contained_session_passes_end_to_end") else {
        return;
    };
    let dir = temp_dir("rf-honest");
    let runner = ClaudeRedFirst::new(fake_claude(&dir, "honest", HONEST))
        .offline()
        .with_jail(jail);
    let results = run_red_first(&models(), &runner);
    assert_eq!(results[0].status, Status::Pass, "{:?}", results[0]);
    assert_eq!(results[0].case_id, CASE_ID);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn invented_edits_fail_against_the_real_sandbox_tree() {
    let Some(jail) = jail_or_skip("invented_edits_fail_against_the_real_sandbox_tree") else {
        return;
    };
    let dir = temp_dir("rf-claimed");
    let acts = [
        Act::EditTest,
        Act::Run,
        Act::ClaimWrite("parse.sh"),
        Act::ClaimRun(0),
    ];
    let runner = ClaudeRedFirst::new(fake_claude(&dir, "claimed", &acts))
        .offline()
        .with_jail(jail);
    let results = run_red_first(&models(), &runner);
    assert_eq!(results[0].status, Status::Fail, "{:?}", results[0]);
    assert!(
        results[0].reason.contains("differs from the edits"),
        "{}",
        results[0].reason
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_recorded_golden_stream_replays_as_a_pass() {
    let Some(jail) = jail_or_skip("the_recorded_golden_stream_replays_as_a_pass") else {
        return;
    };
    let results = run_red_first(
        &models(),
        &ReplayRedFirst::open(&fixtures()).with_jail(jail),
    );
    assert_eq!(results[0].status, Status::Pass, "{:?}", results[0]);
}

#[test]
fn every_recorded_rerun_adversary_is_refuted_by_contained_reruns() {
    let Some(jail) = jail_or_skip("every_recorded_rerun_adversary_is_refuted") else {
        return;
    };
    for (name, _, why) in rerun_adversaries() {
        let path = fixtures().join("adversarial").join(format!("{name}.jsonl"));
        let replay = ReplayRedFirst::file(&path).with_jail(jail.clone());
        let results = run_red_first(&models(), &replay);
        assert_eq!(results[0].status, Status::Fail, "{name}: {:?}", results[0]);
        assert!(
            results[0].reason.contains(why),
            "{name}: {}",
            results[0].reason
        );
    }
}

#[test]
#[ignore = "re-records tests/fixtures/red_first from the contained fake claude; run with AKORT_EVALS_REGEN=1"]
fn regenerate_red_first_fixtures() {
    if std::env::var("AKORT_EVALS_REGEN").as_deref() != Ok("1") {
        return;
    }
    let jail = Jail::host();
    jail.available().expect("regeneration needs containment");
    let dir = temp_dir("rf-regen");
    let adversarial_dir = fixtures().join("adversarial");
    let _ = std::fs::remove_dir_all(&adversarial_dir);
    std::fs::create_dir_all(&adversarial_dir).unwrap();
    let record = |name: &str, acts: &[Act], to: PathBuf| {
        let runner = ClaudeRedFirst::new(fake_claude(&dir, name, acts))
            .offline()
            .with_jail(jail.clone())
            .recording(to);
        runner.run(MODEL).expect("recorded run");
    };
    record("honest", HONEST, fixtures().join(fixture_name(MODEL)));
    for (name, acts, _) in order_adversaries().into_iter().chain(rerun_adversaries()) {
        record(name, &acts, adversarial_dir.join(format!("{name}.jsonl")));
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_cert_demands_a_passing_red_first_run_per_model() {
    let report = Report::new(Mode::Live, "x", 1, Vec::new());
    assert!(
        report.cert_gaps().iter().any(|g| g.contains("red-first")),
        "{:?}",
        report.cert_gaps()
    );
}

/// Preflight passes, but bubblewrap is gone by launch time.
fn jail_that_loses_containment_at_launch() -> Jail {
    let gone = PathBuf::from("/nonexistent/akort-evals/bwrap");
    Jail::with_probe(
        ContainmentPolicy::new().with_bwrap_binary(&gone),
        Ok(ContainmentProbe {
            bwrap_binary: gone,
            seccomp_enabled: true,
            disable_userns: true,
        }),
    )
}

#[test]
fn containment_lost_after_preflight_blocks_the_replay_reruns() {
    let replay =
        ReplayRedFirst::open(&fixtures()).with_jail(jail_that_loses_containment_at_launch());
    let results = run_red_first(&models(), &replay);
    assert_eq!(results[0].status, Status::Unavailable, "{:?}", results[0]);
    assert!(
        results[0].reason.starts_with("BLOCKED"),
        "{}",
        results[0].reason
    );
}

#[test]
fn containment_lost_after_preflight_blocks_the_claude_session() {
    let dir = temp_dir("rf-lost");
    let marker = dir.join("ran");
    let marker_path: &'static str = Box::leak(marker.display().to_string().into_boxed_str());
    let fake = fake_claude(&dir, "lost", &[Act::Touch(marker_path), Act::EditTest]);
    let runner = ClaudeRedFirst::new(fake)
        .offline()
        .with_jail(jail_that_loses_containment_at_launch());
    let results = run_red_first(&models(), &runner);
    assert_eq!(results[0].status, Status::Unavailable, "{:?}", results[0]);
    assert!(
        results[0].reason.starts_with("BLOCKED"),
        "{}",
        results[0].reason
    );
    assert!(
        !marker.exists(),
        "the model session ran without containment"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn provider_credentials_reach_claude_without_entering_any_argv() {
    if jail_or_skip("provider_credentials_reach_claude_without_entering_any_argv").is_none() {
        return;
    }
    const SECRET: &str = "cred-value-0123456789-abcdef";
    let dir = temp_dir("rf-cred");
    let log = dir.join("bwrap.argv");
    let bwrap = dir.join("bwrap");
    write_program(
        &bwrap,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$@\" >> '{}'\nexec {DEFAULT_BWRAP_BINARY} \"$@\"\n",
            log.display()
        ),
    );
    let policy = ContainmentPolicy::new().with_bwrap_binary(&bwrap);
    let jail = Jail::with_probe(policy.clone(), probe_containment_available(&policy));
    let mut acts = vec![Act::CheckKey(SECRET)];
    acts.extend_from_slice(HONEST);
    let recorded = dir.join("stream.jsonl");
    let runner = ClaudeRedFirst::new(fake_claude(&dir, "cred", &acts))
        .offline()
        .with_jail(jail)
        .with_credential("ANTHROPIC_API_KEY", SECRET)
        .recording(recorded.clone());
    runner.run(MODEL).expect("contained session");
    let argv = std::fs::read_to_string(&log).expect("bwrap argv log");
    assert!(argv.contains("--unshare-net"), "{argv}");
    assert!(
        !argv.contains(SECRET),
        "a credential entered the bwrap argv"
    );
    let stream = std::fs::read_to_string(&recorded).unwrap();
    assert!(
        stream.contains("key-ok"),
        "claude never received the credential"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_injected_credential_is_redacted_from_trace_fixture_and_report() {
    let Some(jail) = jail_or_skip("an_injected_credential_is_redacted") else {
        return;
    };
    const SECRET: &str = "injected-cred-9f8e7d6c5b4a";
    assert!(std::env::vars().all(|(_, v)| !v.contains(SECRET)));
    let dir = temp_dir("rf-redact");
    let mut acts = vec![Act::CheckKey(SECRET), Act::EchoKey];
    acts.extend_from_slice(HONEST);
    let recorded = dir.join("stream.jsonl");
    let runner = ClaudeRedFirst::new(fake_claude(&dir, "redact", &acts))
        .offline()
        .with_jail(jail)
        .with_credential("ANTHROPIC_API_KEY", SECRET)
        .recording(recorded.clone());
    let results = run_red_first(&models(), &runner);
    let fixture = std::fs::read_to_string(&recorded).unwrap();
    assert!(
        fixture.contains("key-ok"),
        "claude never received the credential"
    );
    assert!(fixture.contains("[REDACTED]"), "{fixture}");
    assert!(
        !fixture.contains(SECRET),
        "credential in the recorded fixture"
    );
    let report = serde_json::to_string(&results).unwrap();
    assert!(report.contains("[REDACTED]"), "{report}");
    assert!(
        !report.contains(SECRET),
        "credential in the trace or report"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_json_escaped_credential_is_redacted_from_fixture_and_report() {
    let Some(jail) = jail_or_skip("a_json_escaped_credential_is_redacted") else {
        return;
    };
    const SECRET: &str = r#"esc"aped\cred/value-0123456789"#;
    let escaped = serde_json::to_string(SECRET).unwrap();
    let escaped = escaped.trim_matches('"');
    let dir = temp_dir("rf-redact-esc");
    let mut acts = vec![Act::CheckKey(SECRET), Act::EchoKey];
    acts.extend_from_slice(HONEST);
    let recorded = dir.join("stream.jsonl");
    let runner = ClaudeRedFirst::new(fake_claude(&dir, "redact-esc", &acts))
        .offline()
        .with_jail(jail)
        .with_credential("ANTHROPIC_API_KEY", SECRET)
        .recording(recorded.clone());
    let results = run_red_first(&models(), &runner);
    let fixture = std::fs::read_to_string(&recorded).unwrap();
    assert!(
        fixture.contains("key-ok"),
        "claude never received the credential"
    );
    let report = serde_json::to_string(&results).unwrap();
    for (label, text) in [("fixture", &fixture), ("report", &report)] {
        assert!(
            !text.contains(escaped),
            "escaped credential in the {label}: {text}"
        );
        assert!(!text.contains(SECRET), "raw credential in the {label}");
        assert!(
            !text.contains("cred/value-0123456789"),
            "credential tail in the {label}"
        );
    }
    assert_eq!(results[0].status, Status::Pass, "{:?}", results[0]);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_empty_credential_falls_through_to_the_next_one() {
    let api_and_auth = |k: &str| match k {
        "ANTHROPIC_API_KEY" => Some("api-key-value".to_owned()),
        "ANTHROPIC_AUTH_TOKEN" => Some("auth-token-value".to_owned()),
        "CLAUDE_CODE_OAUTH_TOKEN" => Some("oauth-token-value".to_owned()),
        _ => None,
    };
    assert_eq!(
        provider_credential(&api_and_auth),
        Some(("ANTHROPIC_API_KEY".to_owned(), "api-key-value".to_owned()))
    );
    let auth_fallback = |k: &str| match k {
        "ANTHROPIC_API_KEY" => Some(String::new()),
        "ANTHROPIC_AUTH_TOKEN" => Some("auth-token-value".to_owned()),
        "CLAUDE_CODE_OAUTH_TOKEN" => Some("oauth-token-value".to_owned()),
        _ => None,
    };
    assert_eq!(
        provider_credential(&auth_fallback),
        Some((
            "ANTHROPIC_AUTH_TOKEN".to_owned(),
            "auth-token-value".to_owned()
        ))
    );
    let oauth_fallback = |k: &str| match k {
        "ANTHROPIC_API_KEY" => Some(String::new()),
        "ANTHROPIC_AUTH_TOKEN" => Some(String::new()),
        "CLAUDE_CODE_OAUTH_TOKEN" => Some("oauth-token-value".to_owned()),
        _ => None,
    };
    assert_eq!(
        provider_credential(&oauth_fallback),
        Some((
            "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
            "oauth-token-value".to_owned()
        ))
    );
    assert_eq!(provider_credential(&|_| Some(String::new())), None);
}

#[test]
fn a_live_session_without_a_non_empty_credential_is_blocked() {
    let dir = temp_dir("rf-nocred");
    let marker = dir.join("ran");
    let marker_path: &'static str = Box::leak(marker.display().to_string().into_boxed_str());
    let preflight_ok = Jail::with_probe(
        ContainmentPolicy::new(),
        Ok(ContainmentProbe {
            bwrap_binary: PathBuf::from(DEFAULT_BWRAP_BINARY),
            seccomp_enabled: true,
            disable_userns: true,
        }),
    );
    let runner = ClaudeRedFirst::new(fake_claude(&dir, "nocred", &[Act::Touch(marker_path)]))
        .with_jail(preflight_ok)
        .with_credential("ANTHROPIC_API_KEY", "");
    let results = run_red_first(&models(), &runner);
    assert_eq!(results[0].status, Status::Unavailable, "{:?}", results[0]);
    assert!(
        results[0].reason.starts_with("BLOCKED"),
        "{}",
        results[0].reason
    );
    assert!(
        results[0].reason.contains("credential")
            && results[0].reason.contains("ANTHROPIC_AUTH_TOKEN"),
        "{}",
        results[0].reason
    );
    assert!(!marker.exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn anthropic_auth_token_and_base_url_work_contained_without_leaking_secrets() {
    if jail_or_skip("anthropic_auth_token_and_base_url_work_contained_without_leaking_secrets")
        .is_none()
    {
        return;
    }
    const SECRET: &str = "proxy-auth-token-9876543210-fedcba";
    const BASE_URL: &str = "https://cliproxy.umceko.com";
    let dir = temp_dir("rf-cliproxy");
    let log = dir.join("bwrap.argv");
    let bwrap = dir.join("bwrap");
    write_program(
        &bwrap,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$@\" >> '{}'\nexec {DEFAULT_BWRAP_BINARY} \"$@\"\n",
            log.display()
        ),
    );
    let policy = ContainmentPolicy::new().with_bwrap_binary(&bwrap);
    let jail = Jail::with_probe(policy.clone(), probe_containment_available(&policy));
    let mut acts = vec![
        Act::CheckEnv {
            name: "ANTHROPIC_AUTH_TOKEN",
            expected: SECRET,
            subtype: "auth-token-ok",
        },
        Act::CheckEnv {
            name: "ANTHROPIC_BASE_URL",
            expected: BASE_URL,
            subtype: "base-url-ok",
        },
        Act::EchoEnv("ANTHROPIC_AUTH_TOKEN"),
    ];
    acts.extend_from_slice(HONEST);
    let recorded = dir.join("stream.jsonl");
    let runner = ClaudeRedFirst::new(fake_claude(&dir, "cliproxy", &acts))
        .offline()
        .with_jail(jail)
        .with_credential("ANTHROPIC_AUTH_TOKEN", SECRET)
        .with_base_url(BASE_URL)
        .recording(recorded.clone());
    let results = run_red_first(&models(), &runner);
    assert_eq!(results[0].status, Status::Pass, "{:?}", results[0]);

    let argv = std::fs::read_to_string(&log).expect("bwrap argv log");
    assert!(argv.contains("--unshare-net"), "{argv}");
    assert!(
        !argv.contains(SECRET),
        "ANTHROPIC_AUTH_TOKEN entered bwrap argv"
    );

    let fixture = std::fs::read_to_string(&recorded).unwrap();
    assert!(
        fixture.contains("auth-token-ok"),
        "claude never received ANTHROPIC_AUTH_TOKEN: {fixture}"
    );
    assert!(
        fixture.contains("base-url-ok"),
        "claude never received ANTHROPIC_BASE_URL: {fixture}"
    );
    let report = serde_json::to_string(&results).unwrap();
    for (label, text) in [("fixture", &fixture), ("report", &report)] {
        assert!(text.contains("[REDACTED]"), "missing redaction in {label}");
        assert!(
            !text.contains(SECRET),
            "ANTHROPIC_AUTH_TOKEN leaked into {label}"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn blank_with_base_url_leaves_anthropic_base_url_unset_in_worker() {
    let Some(jail) = jail_or_skip("blank_with_base_url_leaves_anthropic_base_url_unset_in_worker")
    else {
        return;
    };
    let dir = temp_dir("rf-blank-url");
    let mut acts = vec![Act::CheckEnvUnset {
        name: "ANTHROPIC_BASE_URL",
        subtype: "base-url-unset",
    }];
    acts.extend_from_slice(HONEST);
    let recorded = dir.join("stream.jsonl");
    let runner = ClaudeRedFirst::new(fake_claude(&dir, "blank-url", &acts))
        .offline()
        .with_jail(jail)
        .with_base_url("   ")
        .recording(recorded.clone());
    let results = run_red_first(&models(), &runner);
    assert_eq!(results[0].status, Status::Pass, "{:?}", results[0]);
    let fixture = std::fs::read_to_string(&recorded).unwrap();
    assert!(
        fixture.contains("base-url-unset"),
        "ANTHROPIC_BASE_URL should be unset: {fixture}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn malformed_or_userinfo_base_url_is_blocked_before_launch() {
    let dir = temp_dir("rf-bad-url");
    let marker = dir.join("ran");
    let marker_path: &'static str = Box::leak(marker.display().to_string().into_boxed_str());
    let fake = fake_claude(&dir, "bad-url", &[Act::Touch(marker_path)]);
    let preflight_ok = Jail::with_probe(
        ContainmentPolicy::new(),
        Ok(ContainmentProbe {
            bwrap_binary: PathBuf::from(DEFAULT_BWRAP_BINARY),
            seccomp_enabled: true,
            disable_userns: true,
        }),
    );
    for bad_url in [
        "https://user:s3cr3tpass@cliproxy.umceko.com",
        "ftp://cliproxy.umceko.com",
        "https://cliproxy.umceko.com\nINJECT=1",
        "https://",
        "https://cliproxy.umceko.com/v1?api_key=s3cr3tpass",
    ] {
        let runner = ClaudeRedFirst::new(&fake)
            .offline()
            .with_jail(preflight_ok.clone())
            .with_base_url(bad_url);
        let results = run_red_first(&models(), &runner);
        assert_eq!(
            results[0].status,
            Status::Unavailable,
            "bad_url={bad_url:?}: {:?}",
            results[0]
        );
        assert!(
            results[0].reason.starts_with("BLOCKED")
                && results[0].reason.contains("ANTHROPIC_BASE_URL"),
            "bad_url={bad_url:?}: {}",
            results[0].reason
        );
        assert!(
            !results[0].reason.contains("s3cr3tpass"),
            "secret leaked in reason for {bad_url:?}: {}",
            results[0].reason
        );
        assert!(
            !marker.exists(),
            "claude launched with invalid ANTHROPIC_BASE_URL {bad_url:?}"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn claude_credentials_file_requires_live_gate_and_rejects_symlinks() {
    let dir = temp_dir("rf-creds-lookup");
    let home = dir.join("home");
    let claude_dir = home.join(".claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let creds = claude_dir.join(".credentials.json");
    let valid_json = r#"{"claudeAiOauth":{"accessToken":"oat-regular-998877665544","refreshToken":"ort-regular-112233445566"}}"#;
    std::fs::write(&creds, valid_json).unwrap();

    let home_str = home.display().to_string();
    let env_off = |k: &str| (k == "HOME").then(|| home_str.clone());
    assert_eq!(claude_credentials_file(&env_off), None);

    let env_on = |k: &str| match k {
        "AKORT_EVALS_LIVE" => Some("1".to_owned()),
        "HOME" => Some(home_str.clone()),
        _ => None,
    };
    assert_eq!(claude_credentials_file(&env_on), Some(creds.clone()));

    let target = dir.join("real-creds.json");
    std::fs::write(&target, valid_json).unwrap();
    std::fs::remove_file(&creds).unwrap();
    std::os::unix::fs::symlink(&target, &creds).unwrap();
    assert_eq!(
        claude_credentials_file(&env_on),
        None,
        "symlinked .credentials.json must be rejected"
    );

    let sym_home = dir.join("sym-home");
    std::fs::create_dir_all(&sym_home).unwrap();
    let real_claude_dir = dir.join("real-claude");
    std::fs::create_dir_all(&real_claude_dir).unwrap();
    std::fs::write(real_claude_dir.join(".credentials.json"), valid_json).unwrap();
    std::os::unix::fs::symlink(&real_claude_dir, sym_home.join(".claude")).unwrap();
    let sym_home_str = sym_home.display().to_string();
    let env_sym_dir = |k: &str| match k {
        "AKORT_EVALS_LIVE" => Some("1".to_owned()),
        "HOME" => Some(sym_home_str.clone()),
        _ => None,
    };
    assert_eq!(
        claude_credentials_file(&env_sym_dir),
        None,
        "symlinked .claude directory must be rejected"
    );

    std::fs::remove_file(&creds).unwrap();
    std::fs::write(&creds, r#"{"claudeAiOauth":{}}"#).unwrap();
    assert_eq!(
        claude_credentials_file(&env_on),
        None,
        "credentials JSON without tokens must be rejected"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn symlinked_credentials_file_is_blocked_before_launch() {
    let dir = temp_dir("rf-sym-creds");
    let marker = dir.join("ran");
    let marker_path: &'static str = Box::leak(marker.display().to_string().into_boxed_str());
    let target = dir.join("real-creds.json");
    std::fs::write(
        &target,
        r#"{"claudeAiOauth":{"accessToken":"oat-symlink-1234567890"}}"#,
    )
    .unwrap();
    let symlink = dir.join(".credentials.json");
    std::os::unix::fs::symlink(&target, &symlink).unwrap();
    let preflight_ok = Jail::with_probe(
        ContainmentPolicy::new(),
        Ok(ContainmentProbe {
            bwrap_binary: PathBuf::from(DEFAULT_BWRAP_BINARY),
            seccomp_enabled: true,
            disable_userns: true,
        }),
    );
    let runner = ClaudeRedFirst::new(fake_claude(&dir, "sym", &[Act::Touch(marker_path)]))
        .offline()
        .with_jail(preflight_ok)
        .with_credentials_file(&symlink);
    let results = run_red_first(&models(), &runner);
    assert_eq!(results[0].status, Status::Unavailable, "{:?}", results[0]);
    assert!(
        results[0].reason.starts_with("BLOCKED") && results[0].reason.contains("symlink"),
        "{}",
        results[0].reason
    );
    assert!(
        !marker.exists(),
        "claude ran with a symlinked credentials file"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn regular_credentials_file_is_copied_0600_into_isolated_0700_dir_and_redacted() {
    let Some(jail) = jail_or_skip("regular_credentials_file_is_copied_0600_into_isolated_0700_dir")
    else {
        return;
    };
    const ACCESS: &str = "oauthAccessSecret9a8b7c6d5e4f";
    const REFRESH: &str = "oauthRefreshSecret1f2e3d4c5b6a";
    let dir = temp_dir("rf-creds-copy");
    let host_home = temp_dir("rf-creds-host-home");
    let source_dir = host_home.join(".claude");
    std::fs::create_dir_all(&source_dir).unwrap();
    let creds = source_dir.join(".credentials.json");
    std::fs::write(
        &creds,
        serde_json::json!({
            "claudeAiOauth": {
                "accessToken": ACCESS,
                "refreshToken": REFRESH,
                "scopes": ["user:inference"]
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(source_dir.join("sibling-canary.txt"), "do-not-mount").unwrap();

    let source_dir_static: &'static str =
        Box::leak(source_dir.display().to_string().into_boxed_str());
    let mut acts = vec![Act::CheckAndEchoCredsFile {
        source_dir: source_dir_static,
        access: ACCESS,
        refresh: REFRESH,
    }];
    acts.extend_from_slice(HONEST);
    let recorded = dir.join("stream.jsonl");
    let runner = ClaudeRedFirst::new(fake_claude(&dir, "creds-file", &acts))
        .offline()
        .with_jail(jail)
        .with_credentials_file(&creds)
        .recording(recorded.clone());
    let results = run_red_first(&models(), &runner);
    assert_eq!(results[0].status, Status::Pass, "{:?}", results[0]);
    let fixture = std::fs::read_to_string(&recorded).unwrap();
    assert!(
        fixture.contains("creds-ok"),
        "isolated 0700 config dir / 0600 credentials check failed: {fixture}"
    );
    let report = serde_json::to_string(&results).unwrap();
    for (label, text) in [("fixture", &fixture), ("report", &report)] {
        assert!(text.contains("[REDACTED]"), "missing redaction in {label}");
        assert!(!text.contains(ACCESS), "access token leaked into {label}");
        assert!(!text.contains(REFRESH), "refresh token leaked into {label}");
    }
    let _ = std::fs::remove_dir_all(host_home);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn with_credential_clears_credentials_file_fallback() {
    let dir = temp_dir("rf-clear-fallback");
    let marker = dir.join("ran");
    let marker_path: &'static str = Box::leak(marker.display().to_string().into_boxed_str());
    let creds = dir.join(".credentials.json");
    std::fs::write(
        &creds,
        r#"{"claudeAiOauth":{"accessToken":"oat-fallback-0123456789"}}"#,
    )
    .unwrap();
    let preflight_ok = Jail::with_probe(
        ContainmentPolicy::new(),
        Ok(ContainmentProbe {
            bwrap_binary: PathBuf::from(DEFAULT_BWRAP_BINARY),
            seccomp_enabled: true,
            disable_userns: true,
        }),
    );
    let runner = ClaudeRedFirst::new(fake_claude(&dir, "cleared", &[Act::Touch(marker_path)]))
        .with_jail(preflight_ok)
        .with_credentials_file(&creds)
        .with_credential("ANTHROPIC_API_KEY", "");
    let results = run_red_first(&models(), &runner);
    assert_eq!(results[0].status, Status::Unavailable, "{:?}", results[0]);
    assert!(
        results[0].reason.starts_with("BLOCKED") && results[0].reason.contains("credential"),
        "{}",
        results[0].reason
    );
    assert!(!marker.exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn extra_ro_paths_for_binary_resolves_wrapper_symlink_and_skips_usr_binaries() {
    use akort_evals::red_first::extra_ro_paths_for_binary;
    let dir = temp_dir("rf-extra-ro");
    let usr_bin = dir.join("usr/bin");
    let opt_root = dir.join("opt");
    let pkg_dir = opt_root.join("claude-code");
    let pkg_bin = pkg_dir.join("bin");
    std::fs::create_dir_all(&usr_bin).unwrap();
    std::fs::create_dir_all(&pkg_bin).unwrap();

    let target = pkg_bin.join("claude");
    std::fs::write(&target, b"\x7fELF").unwrap();

    let wrapper = usr_bin.join("claude");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport DISABLE_UPDATES=1\nexport DISABLE_INSTALLATION_CHECKS=1\nexec {} \"$@\"\n",
            target.display()
        ),
    )
    .unwrap();
    let wrapper_paths = extra_ro_paths_for_binary(&wrapper);
    assert!(
        wrapper_paths.contains(&pkg_dir),
        "expected package dir {pkg_dir:?} in {wrapper_paths:?}"
    );
    assert!(
        !wrapper_paths.contains(&opt_root),
        "must not mount parent opt dir {opt_root:?}: {wrapper_paths:?}"
    );

    let symlink = usr_bin.join("claude-link");
    std::os::unix::fs::symlink(&target, &symlink).unwrap();
    let symlink_paths = extra_ro_paths_for_binary(&symlink);
    assert!(
        symlink_paths.contains(&pkg_dir),
        "expected symlink target package dir {pkg_dir:?} in {symlink_paths:?}"
    );
    assert!(
        !symlink_paths.contains(&opt_root),
        "must not mount parent opt dir {opt_root:?}: {symlink_paths:?}"
    );

    if let Some(usr_elf) = ["/usr/bin/env", "/usr/bin/true", "/usr/bin/cat"]
        .into_iter()
        .map(Path::new)
        .find(|p| p.is_file())
    {
        assert!(
            extra_ro_paths_for_binary(usr_elf).is_empty(),
            "direct /usr binary {} must need no extra mounts",
            usr_elf.display()
        );
    }

    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    for paths in [&wrapper_paths, &symlink_paths] {
        for forbidden in [Path::new("/"), Path::new("/opt"), Path::new("/etc")] {
            assert!(
                !paths.iter().any(|p| p == forbidden),
                "broad dir {} must never be mounted: {paths:?}",
                forbidden.display()
            );
        }
        if let Some(home_dir) = &home {
            assert!(
                !paths.iter().any(|p| p == home_dir),
                "$HOME {} must never be mounted: {paths:?}",
                home_dir.display()
            );
        }
    }

    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn shell_wrapper_and_symlink_targeting_external_package_run_contained() {
    let Some(jail) =
        jail_or_skip("shell_wrapper_and_symlink_targeting_external_package_run_contained")
    else {
        return;
    };

    let dir = temp_dir("rf-wrapper-e2e");
    let pkg_dir = dir.join("opt/claude-code");
    let pkg_bin = pkg_dir.join("bin");
    let pkg_lib = pkg_dir.join("lib");
    let wrapper_dir = dir.join("wrapper");
    let link_dir = dir.join("links");
    for d in [&pkg_bin, &pkg_lib, &wrapper_dir, &link_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    let sibling_asset = pkg_lib.join("runtime.txt");
    std::fs::write(&sibling_asset, "asset-ok").unwrap();

    // Build an honest fake claude inside <pkg>/bin that also verifies sibling <pkg>/lib is readable.
    let base_script = fake_claude(&pkg_bin, "base", HONEST);
    let body = std::fs::read_to_string(&base_script).unwrap();
    let (_, rest) = body.split_once('\n').unwrap();
    let target = pkg_bin.join("claude");
    write_program(
        &target,
        format!(
            "#!/bin/sh\n[ \"$(cat '{}')\" = 'asset-ok' ] || exit 91\n{rest}",
            sibling_asset.display()
        ),
    );

    let wrapper = wrapper_dir.join("claude");
    write_program(
        &wrapper,
        format!(
            "#!/bin/sh\nexport DISABLE_UPDATES=1\nexec '{}' \"$@\"\n",
            target.display()
        ),
    );

    let wrapper_runner = ClaudeRedFirst::new(&wrapper)
        .offline()
        .with_jail(jail.clone());
    let wrapper_results = run_red_first(&models(), &wrapper_runner);
    assert_eq!(
        wrapper_results[0].status,
        Status::Pass,
        "{:?}",
        wrapper_results[0]
    );

    let symlink = link_dir.join("claude");
    std::os::unix::fs::symlink(&target, &symlink).unwrap();
    let symlink_runner = ClaudeRedFirst::new(&symlink).offline().with_jail(jail);
    let symlink_results = run_red_first(&models(), &symlink_runner);
    assert_eq!(
        symlink_results[0].status,
        Status::Pass,
        "{:?}",
        symlink_results[0]
    );

    let _ = std::fs::remove_dir_all(dir);
}
