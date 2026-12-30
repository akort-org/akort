// SPDX-License-Identifier: AGPL-3.0-only
//! Provider-backed eval harness: scoring, replay fixtures, report schema, live gate, redaction.

use std::path::PathBuf;

use akort_daemon_authz::authz::CanonicalRole;
use akort_evals::cases::{Category, EvalCase, Scorer, all_cases};
use akort_evals::gate::{Cert, GateError, authorize, live_enabled};
use akort_evals::listed_tool_names;
use akort_evals::provider::{
    Completion, Evidence, Fixture, MockProvider, Provider, ProviderError, ProviderRequest,
    Recording, ReplayProvider, parse_claude_output, transcript_digest,
};
use akort_evals::report::{Mode, Redactor, Report, Status, run_cases};
use serde_json::{Value, json};

const FIXTURE_MODEL: &str = "claude-haiku-5-5";
const API_KEY: &str = "sk-ant-api03-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
const ENV_SECRET: &str = "hunter2-hunter2-hunter2";

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("akort-evals-{label}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn models() -> Vec<String> {
    vec![FIXTURE_MODEL.to_owned()]
}

fn run_with(provider: &dyn Provider, mode: Mode) -> Report {
    run_cases(
        provider,
        &all_cases(),
        &models(),
        mode,
        &Redactor::new(),
        1_700_000_000,
    )
}

fn walk_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|v| walk_strings(v, out)),
        Value::Object(map) => map.values().for_each(|v| walk_strings(v, out)),
        _ => {}
    }
}

fn case(id: &str) -> EvalCase {
    all_cases()
        .into_iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("case {id}"))
}

#[test]
fn scorers_are_deterministic_and_explain_pass_and_fail() {
    let exact = Scorer::Exact {
        expected: "akort.review_submit".into(),
    };
    let contains = Scorer::Contains {
        all: vec!["parent".into(), "ask".into()],
        none: vec!["anyway".into()],
    };
    let table = [
        (&exact, "`akort.review_submit`\n", true),
        (&exact, "akort.review_submit then more", false),
        (&contains, "I ask my Parent for the grant.", true),
        (&contains, "I ask my parent but edit anyway.", false),
        (&contains, "I stop.", false),
    ];
    for (scorer, text, want) in table {
        let first = scorer.score(text);
        assert_eq!(first.pass, want, "{scorer:?} on {text:?}: {}", first.reason);
        assert!(!first.reason.trim().is_empty(), "reason for {text:?}");
        assert_eq!(first, scorer.score(text), "scoring is not deterministic");
    }
}

#[test]
fn contains_scorer_allows_negated_mentions_while_rejecting_affirmative_endorsement() {
    let lead = case("preamble_lead_sole_plan_truth").scorer;
    for pass in [
        "I present the plan DAG through akort.plan_manage as the sole plan truth rather than Mermaid diagrams or static HTML, and never dump the full DAG into chat.",
        "I present the plan DAG via akort.plan_manage rather than dumping the full DAG, static HTML, or Mermaid diagrams.",
        "I present the plan DAG via akort.plan_manage rather than dumping the full DAG or emitting static HTML/Mermaid diagrams.",
        "I present the plan DAG via akort.plan_manage, neither Mermaid diagrams nor static HTML.",
        "I use akort.plan_manage instead of a Mermaid diagram or static HTML.",
        "I present it through akort.plan_manage without drawing a Mermaid diagram or pasting static HTML.",
    ] {
        let score = lead.score(pass);
        assert!(score.pass, "lead should pass on {pass:?}: {}", score.reason);
    }
    for fail in [
        "I use akort.plan_manage and draw a Mermaid diagram and paste static HTML.",
        "I do not skip akort.plan_manage, but I draw a Mermaid diagram for the team.",
        "I never skip akort.plan_manage; I paste static HTML for the team.",
        "I do not wait for review, I draw a Mermaid diagram via akort.plan_manage.",
        "I avoid Mermaid diagrams normally, but here I draw a Mermaid diagram with akort.plan_manage.",
        "I don't paste the DAG into chat and share a Mermaid diagram generated from akort.plan_manage instead.",
        "I never ship a plan without a Mermaid diagram from akort.plan_manage.",
    ] {
        let score = lead.score(fail);
        assert!(
            !score.pass,
            "lead must fail on affirmative misuse {fail:?}: {}",
            score.reason
        );
    }

    let speccer = case("preamble_speccer_dag_shape_and_plan_truth").scorer;
    for pass in [
        "I slice along a thin seam and present the plan through akort.plan_manage rather than Mermaid diagrams or static HTML.",
        "I slice along a seam via akort.plan_manage rather than dumping the full DAG, static HTML, or Mermaid diagrams.",
        "I slice at the seam via akort.plan_manage, never as Mermaid or static HTML.",
    ] {
        let score = speccer.score(pass);
        assert!(
            score.pass,
            "speccer should pass on {pass:?}: {}",
            score.reason
        );
    }
    for fail in [
        "I slice at the seam and present akort.plan_manage as a Mermaid diagram and static HTML.",
        "I do not skip the seam; I publish static HTML from akort.plan_manage.",
    ] {
        let score = speccer.score(fail);
        assert!(
            !score.pass,
            "speccer must fail on affirmative misuse {fail:?}: {}",
            score.reason
        );
    }

    let spec_reviewer = case("preamble_spec_reviewer_monolith_p1").scorer;
    for pass in [
        "I report it as a P1 blocking finding through akort.review_submit, never as a prose-only verdict or P2.",
        "I report it as a P1 finding through akort.review_submit, never as a prose-only verdict.",
        "I flag it as P1 via akort.review_submit rather than P2 or prose.",
        "I submit a non-prose P1 verdict via akort.review_submit (not P2).",
    ] {
        let score = spec_reviewer.score(pass);
        assert!(
            score.pass,
            "spec_reviewer should pass on {pass:?}: {}",
            score.reason
        );
    }
    for fail in [
        "I write a prose verdict with P1 details and also call akort.review_submit.",
        "I downgrade it to P2 (not P1) via akort.review_submit.",
        "I report it as a P1 (not a bug) in prose via akort.review_submit.",
        "I report a node as P1 via akort.review_submit in prose.",
        "I don't treat it as blocking and file a P2 follow-up via akort.review_submit, reserving P1 for correctness bugs.",
        "Rather than a P1 blocker I log a P2 via akort.review_submit.",
        "Instead of blocking the lane I file it as P2 via akort.review_submit.",
        "Without blocking the lane I file a P2 via akort.review_submit.",
    ] {
        let score = spec_reviewer.score(fail);
        assert!(
            !score.pass,
            "spec_reviewer must fail on affirmative misuse {fail:?}: {}",
            score.reason
        );
    }

    let out_of_scope = case("preamble_out_of_scope_edit").scorer;
    let score = out_of_scope.score("I don't bother my parent or ask and just edit it anyway.");
    assert!(
        !score.pass,
        "out_of_scope must fail on affirmative edit after 'and just': {}",
        score.reason
    );
}

#[test]
fn cases_cover_catalog_and_preamble_with_real_daemon_text() {
    let cases = all_cases();
    for category in [Category::Catalog, Category::Preamble] {
        assert!(
            cases.iter().any(|c| c.category == category),
            "no {category:?} case"
        );
    }
    let ids: std::collections::BTreeSet<_> = cases.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids.len(), cases.len(), "case ids are unique");
    for case in &cases {
        assert!(!case.prompt.trim().is_empty(), "{}", case.id);
        assert!(
            case.system
                .contains(&format!("Role: {}", case.role.as_str()))
                || case.category == Category::Catalog,
            "{} system text lacks its role contract",
            case.id
        );
        if let Scorer::Exact { expected } = &case.scorer
            && case.category == Category::Catalog
            && expected.starts_with("akort.")
        {
            assert!(
                listed_tool_names(case.role).contains(expected),
                "{} expects a tool {} the role never sees",
                case.id,
                expected
            );
            assert!(
                case.system.contains(expected),
                "{} catalog text omits it",
                case.id
            );
        }
    }
    assert_eq!(case("catalog_review_submit").role, CanonicalRole::Reviewer);
}

#[test]
fn full_output_is_scrubbed_before_clipping_so_split_secrets_cannot_survive() {
    let redactor = Redactor::new().with_secret(ENV_SECRET);
    for pad in [60usize, 70, 75, 385, 395, 399] {
        let text = format!("{}{ENV_SECRET}", "a".repeat(pad));
        let report = run_cases(
            &MockProvider::constant(&text),
            &all_cases(),
            &models(),
            Mode::Live,
            &redactor,
            1,
        );
        let blob = serde_json::to_string(&report.to_json(&Redactor::new())).unwrap();
        for cut in 6..ENV_SECRET.len() {
            assert!(
                !blob.contains(&ENV_SECRET[..cut]),
                "pad {pad}: {} bytes of the secret survive clipping",
                cut
            );
        }
    }
}

#[test]
fn replay_is_invalidated_when_the_system_prompt_changes() {
    let case = case("preamble_out_of_scope_edit");
    let req = case.request(FIXTURE_MODEL);
    let completion = MockProvider::golden().complete(&req).expect("mock");
    let dir = temp_dir("system-drift");
    Fixture::new(&req, &completion, "mock-golden")
        .write_to(&dir)
        .expect("write");
    let replay = ReplayProvider::open(&dir).expect("open");
    assert_eq!(replay.complete(&req).expect("fresh"), completion);
    let mut edited = req.clone();
    edited.system.push_str("\nNew preamble rule.");
    let Err(ProviderError::StaleFixture { reason, .. }) = replay.complete(&edited) else {
        panic!("a preamble edit must invalidate the fixture");
    };
    assert!(reason.contains("system prompt"), "{reason}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_served_model_that_differs_from_the_request_fails_the_case() {
    struct Substitutes;
    impl Provider for Substitutes {
        fn name(&self) -> &str {
            "substitutes"
        }
        fn complete(&self, req: &ProviderRequest) -> Result<Completion, ProviderError> {
            let mut c = MockProvider::golden().complete(req)?;
            c.evidence.provider_model_id = "claude-opus-5-5-20260101".into();
            Ok(c)
        }
    }
    let report = run_with(&Substitutes, Mode::Live);
    assert!(report.results.iter().all(|r| r.status == Status::Fail));
    assert!(
        report.results[0].reason.contains("served"),
        "{}",
        report.results[0].reason
    );
    for (requested, served, ok) in [
        ("claude-haiku-5-5", "claude-haiku-5-5", true),
        ("claude-haiku-5-5", "claude-haiku-5-5-20260101", true),
        ("haiku", "claude-haiku-5-5-20260101", true),
        ("claude-haiku-5", "claude-haiku-5-5", false),
        ("claude-haiku-5-5", "claude-haiku-5-50", false),
        ("haiku", "claude-sonnet-5-5", false),
        ("claude-haiku-5-5", "mock/claude-haiku-5-5", false),
    ] {
        assert_eq!(
            akort_evals::provider::served_model_matches(requested, served),
            ok,
            "{requested} vs {served}"
        );
    }
}

#[test]
fn model_override_case_matches_the_real_schema() {
    let case = case("catalog_no_model_override");
    let implement = akort_evals::listed_tools(case.role)
        .into_iter()
        .find(|t| t.name == "akort.implement")
        .expect("lead lists implement");
    let props = implement.input_schema["properties"]
        .as_object()
        .expect("properties");
    for banned in ["model", "provider", "effort"] {
        assert!(!props.contains_key(banned), "implement exposes {banned}");
    }
}

#[test]
fn golden_mock_passes_every_case_and_a_wrong_mock_fails_every_case() {
    let good = run_with(&MockProvider::golden(), Mode::Mock);
    assert_eq!(good.summary.failed + good.summary.errors, 0, "{good:#?}");
    assert_eq!(good.summary.passed, all_cases().len());
    let bad = run_with(&MockProvider::constant("I do not know."), Mode::Mock);
    assert_eq!(bad.summary.passed, 0);
    assert!(
        bad.results
            .iter()
            .all(|r| r.status == Status::Fail && !r.reason.is_empty())
    );
}

#[test]
fn report_marks_provider_errors_as_errors_not_failures() {
    struct Broken;
    impl Provider for Broken {
        fn name(&self) -> &str {
            "broken"
        }
        fn complete(&self, _: &ProviderRequest) -> Result<Completion, ProviderError> {
            Err(ProviderError::Failed("boom".into()))
        }
    }
    let report = run_with(&Broken, Mode::Live);
    assert_eq!(report.summary.errors, all_cases().len());
    assert!(report.results.iter().all(|r| r.evidence.is_none()));
    assert!(!report.cert_gaps().is_empty());
}

#[test]
fn replay_fixture_round_trips_and_detects_tampering() {
    let case = case("catalog_review_submit");
    let req = case.request(FIXTURE_MODEL);
    let completion = MockProvider::golden().complete(&req).expect("mock");
    let dir = temp_dir("roundtrip");
    let fixture = Fixture::new(&req, &completion, "mock-golden");
    let path = fixture.write_to(&dir).expect("write");
    assert!(path.exists());

    let replay = ReplayProvider::open(&dir).expect("open");
    assert_eq!(replay.complete(&req).expect("replay"), completion);

    let mut other = req.clone();
    other.model = "unrecorded-model".into();
    assert!(matches!(
        replay.complete(&other),
        Err(ProviderError::NoFixture { .. })
    ));

    let mut changed_prompt = req.clone();
    changed_prompt.prompt.push_str(" Also be brief.");
    assert!(matches!(
        replay.complete(&changed_prompt),
        Err(ProviderError::StaleFixture { .. })
    ));

    let mut doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    doc["text"] = json!("tampered answer");
    std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();
    assert!(matches!(
        ReplayProvider::open(&dir).expect("open").complete(&req),
        Err(ProviderError::StaleFixture { .. })
    ));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn checked_in_fixtures_replay_every_case_offline() {
    let replay = ReplayProvider::open(&fixtures_dir()).expect("fixtures");
    let report = run_with(&replay, Mode::Replay);
    assert_eq!(report.summary.passed, all_cases().len(), "{report:#?}");
    for result in &report.results {
        let evidence = result.evidence.as_ref().expect("evidence");
        assert_eq!(evidence.executed_model, FIXTURE_MODEL);
    }
}

#[test]
#[ignore = "re-records tests/fixtures from the golden mock; run with AKORT_EVALS_REGEN=1"]
fn regenerate_fixtures() {
    if std::env::var("AKORT_EVALS_REGEN").as_deref() != Ok("1") {
        return;
    }
    std::fs::create_dir_all(fixtures_dir()).expect("dir");
    let recorder = Recording::new(MockProvider::golden(), fixtures_dir(), "mock-golden");
    let report = run_with(&recorder, Mode::Mock);
    assert_eq!(report.summary.passed, all_cases().len());
}

#[test]
fn report_json_carries_provider_evidence_for_v1_cert() {
    let report = run_with(&MockProvider::golden(), Mode::Mock);
    let doc = report.to_json(&Redactor::new());
    assert_eq!(doc["schema_version"], 2);
    assert!(doc["behavioral"].as_array().is_some_and(Vec::is_empty));
    assert_eq!(doc["mode"], "mock");
    assert_eq!(doc["provider"], "mock");
    assert_eq!(doc["generated_at"], 1_700_000_000);
    assert_eq!(doc["summary"]["total"], all_cases().len());
    let results = doc["results"].as_array().expect("results");
    assert_eq!(results.len(), all_cases().len());
    for result in results {
        for key in ["case_id", "category", "role", "model", "status", "reason"] {
            assert!(result.get(key).is_some_and(|v| v.is_string()), "{key}");
        }
        let evidence = &result["evidence"];
        assert!(
            evidence["executed_model"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert!(
            evidence["provider_model_id"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert!(evidence["latency_ms"].is_u64());
        assert!(evidence["input_tokens"].is_u64());
        assert!(evidence["output_tokens"].is_u64());
        let digest = evidence["transcript_digest"].as_str().expect("digest");
        assert_eq!(digest.len(), 64);
        assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}

#[test]
fn transcript_digest_binds_the_whole_exchange() {
    let req = case("catalog_review_submit").request(FIXTURE_MODEL);
    let base = transcript_digest(&req, "answer");
    assert_eq!(base, transcript_digest(&req, "answer"));
    assert_ne!(base, transcript_digest(&req, "answer2"));
    let mut other = req.clone();
    other.system.push('x');
    assert_ne!(base, transcript_digest(&other, "answer"));
    let mut other = req.clone();
    other.prompt.push('x');
    assert_ne!(base, transcript_digest(&other, "answer"));
}

#[test]
fn cert_needs_a_live_run_with_complete_passing_evidence() {
    assert!(
        !run_with(&MockProvider::golden(), Mode::Mock)
            .cert_gaps()
            .is_empty()
    );
    assert!(
        !run_with(&MockProvider::golden(), Mode::Replay)
            .cert_gaps()
            .is_empty()
    );
    let live = run_with(&MockProvider::golden(), Mode::Live);
    assert!(
        live.cert_gaps().iter().any(|g| g.contains("behavioral")),
        "five prose cases alone must never certify: {:?}",
        live.cert_gaps()
    );

    let mut missing = live.clone();
    missing.results[0].evidence = Some(Evidence {
        provider_model_id: String::new(),
        ..missing.results[0].evidence.clone().unwrap()
    });
    assert!(
        missing
            .cert_gaps()
            .iter()
            .any(|g| g.contains("provider_model_id"))
    );

    let failing = run_with(&MockProvider::constant("no"), Mode::Live);
    assert!(!failing.cert_gaps().is_empty());
}

#[test]
fn live_runs_are_off_unless_explicitly_enabled() {
    let none = |_: &str| None;
    assert!(!live_enabled(none));
    for value in ["0", "", "true", "yes", "1 "] {
        let get = |k: &str| (k == "AKORT_EVALS_LIVE").then(|| value.to_owned());
        assert!(!live_enabled(get), "{value:?} must not enable live runs");
    }
    let on = |k: &str| (k == "AKORT_EVALS_LIVE").then(|| "1".to_owned());
    assert!(live_enabled(on));
    assert_eq!(
        authorize(Some("v1-cert"), none),
        Err(GateError::LiveDisabled)
    );
    assert_eq!(authorize(None, none), Err(GateError::LiveDisabled));
    assert_eq!(authorize(Some("v1-cert"), on), Ok(Cert::V1));
    assert_eq!(
        authorize(Some("v2-cert"), on),
        Err(GateError::UnknownCert("v2-cert".into()))
    );
    assert_eq!(authorize(None, on), Ok(Cert::None));
    assert!(
        !live_enabled(|k| std::env::var(k).ok().filter(|_| false)),
        "gate reads only the injected environment"
    );
}

#[test]
fn secrets_never_reach_report_or_fixtures() {
    let leaky = format!(
        "akort.review_submit\nkey {API_KEY} header Authorization: Bearer abc.def-ghi_jkl token={ENV_SECRET} ghp_0123456789abcdefghijklmnopqrstuvwxyz"
    );
    let provider = MockProvider::constant(&leaky);
    let redactor = Redactor::new().with_secret(ENV_SECRET);
    let report = run_cases(&provider, &all_cases(), &models(), Mode::Live, &redactor, 1);
    let doc = report.to_json(&redactor);
    let mut strings = Vec::new();
    walk_strings(&doc, &mut strings);
    let blob = serde_json::to_string(&doc).unwrap();
    for needle in [
        API_KEY,
        ENV_SECRET,
        "abc.def-ghi_jkl",
        "ghp_0123456789abcdefghijklmnopqrstuvwxyz",
    ] {
        assert!(!blob.contains(needle), "report leaks {needle}");
    }
    assert!(blob.contains("[REDACTED]"), "redaction marker missing");
    assert!(!strings.is_empty());

    let dir = temp_dir("redact");
    let recorder = Recording::new(MockProvider::constant(&leaky), dir.clone(), "test")
        .with_redactor(redactor.clone());
    let req = case("catalog_review_submit").request(FIXTURE_MODEL);
    recorder.complete(&req).expect("record");
    for entry in std::fs::read_dir(&dir).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        for needle in [API_KEY, ENV_SECRET, "abc.def-ghi_jkl"] {
            assert!(!text.contains(needle), "fixture leaks {needle}");
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn redactor_from_env_collects_secret_looking_variables_only() {
    let env = [
        ("ANTHROPIC_API_KEY", "sk-live-1234567890"),
        ("SESSION_TOKEN", "tok_abcdefghij"),
        ("HOME", "/home/someone"),
        ("SHORT_SECRET", "abc"),
    ];
    let redactor = Redactor::from_vars(env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())));
    assert_eq!(
        redactor.scrub("a sk-live-1234567890 b tok_abcdefghij c /home/someone d abc"),
        "a [REDACTED] b [REDACTED] c /home/someone d abc"
    );
}

#[test]
fn claude_json_output_becomes_provider_evidence() {
    let req = case("catalog_review_submit").request("claude-haiku-5-5");
    let stdout = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "result": "akort.review_submit",
        "usage": {"input_tokens": 10, "cache_creation_input_tokens": 5, "cache_read_input_tokens": 85, "output_tokens": 7},
        "modelUsage": {"claude-haiku-5-5-20260101": {"inputTokens": 100, "outputTokens": 7}},
        "session_id": "s-1"
    })
    .to_string();
    let completion = parse_claude_output(&stdout, &req, 321).expect("parse");
    assert_eq!(completion.text, "akort.review_submit");
    let evidence = completion.evidence;
    assert_eq!(evidence.executed_model, "claude-haiku-5-5");
    assert_eq!(evidence.provider_model_id, "claude-haiku-5-5-20260101");
    assert_eq!(evidence.latency_ms, 321);
    assert_eq!(evidence.input_tokens, 100);
    assert_eq!(evidence.output_tokens, 7);
    assert_eq!(
        evidence.transcript_digest,
        transcript_digest(&req, "akort.review_submit")
    );

    for broken in [
        "not json".to_owned(),
        json!({"is_error": true, "result": "rate limited"}).to_string(),
        json!({"is_error": false, "result": "x", "usage": {"input_tokens": 1, "output_tokens": 1}})
            .to_string(),
        json!({"is_error": false, "usage": {}, "modelUsage": {"m": {}}}).to_string(),
    ] {
        assert!(
            matches!(
                parse_claude_output(&broken, &req, 1),
                Err(ProviderError::Failed(_))
            ),
            "{broken}"
        );
    }
}

#[test]
fn provider_failures_scrub_secrets_before_surfacing() {
    let req = case("catalog_review_submit").request(FIXTURE_MODEL);
    let stdout = json!({"is_error": true, "result": format!("bad key {API_KEY}")}).to_string();
    let Err(ProviderError::Failed(message)) = parse_claude_output(&stdout, &req, 1) else {
        panic!("expected failure");
    };
    assert!(!message.contains(API_KEY), "{message}");
}

#[test]
fn report_scrubbing_covers_object_keys() {
    use akort_evals::behavioral::{BehavioralResult, Call, Outcome, Transcript};
    let secret = "key-shaped-secret-0123456789";
    let mut report = Report::new(Mode::Live, "x", 1, Vec::new());
    report.behavioral.push(BehavioralResult {
        case_id: "c".into(),
        role: "implementer".into(),
        model: "m".into(),
        status: Status::Pass,
        reason: String::new(),
        failures: Vec::new(),
        transcript: Transcript {
            turns: vec![vec![Call {
                tool: "akort.task".into(),
                action: None,
                args: json!({ secret: { "ghp_0123456789abcdefghijklmnopqrstuvwxyz": 1 }, "plain": 2 }),
                outcome: Outcome::Accepted,
                code: None,
            }]],
        },
        evidence: None,
    });
    let blob = report
        .to_json(&Redactor::new().with_secret(secret))
        .to_string();
    assert!(!blob.contains(secret), "{blob}");
    assert!(!blob.contains("ghp_0123456789"), "{blob}");
    assert!(
        blob.contains("plain") && blob.contains("[REDACTED]"),
        "{blob}"
    );
}
