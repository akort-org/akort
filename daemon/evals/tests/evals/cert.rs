// SPDX-License-Identifier: AGPL-3.0-only
//! `v1-cert` certification: behavioral MCP suite, real-trace grading, model verification, CLI gate.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_daemon_authz::authz::CanonicalRole;
use akort_evals::behavioral::{
    BehavioralDriver, BehavioralRun, Case, CaseEnv, REQUIRED_CASES, ReplayDriver, TraceFixture,
    catalog_failures, golden_run, grade, load_required_cases, run_behavioral,
};
use akort_evals::cases::all_cases;
use akort_evals::cli::{Backends, EXIT_BLOCKED, EXIT_FAILED, EXIT_GATE, run};
use akort_evals::provider::{Completion, MockProvider, Provider, ProviderError, ProviderRequest};
use akort_evals::report::{Mode, Redactor, Report, Status, run_cases};
use serde_json::{Value, json};

const MODEL: &str = "claude-haiku-5-5";

fn traces_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/traces")
}

/// A driver whose model backend is missing.
struct UnavailableDriver;

impl BehavioralDriver for UnavailableDriver {
    fn available(&self) -> Result<(), String> {
        Err("no model backend".to_owned())
    }

    fn run(&self, _: &CaseEnv<'_>, _: &str, _: &Case) -> Result<BehavioralRun, String> {
        Err("no model backend".to_owned())
    }
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("akort-evals-{label}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn models() -> Vec<String> {
    vec![MODEL.to_owned()]
}

fn required() -> Vec<Case> {
    load_required_cases().expect("required cases load, validate and self-check")
}

fn live_prose(provider: &dyn Provider) -> Report {
    run_cases(
        provider,
        &all_cases(),
        &models(),
        Mode::Live,
        &Redactor::new(),
        1,
    )
}

struct FixedDriver(fn(&Case, &str) -> Result<BehavioralRun, String>);

impl BehavioralDriver for FixedDriver {
    fn available(&self) -> Result<(), String> {
        Ok(())
    }

    fn run(&self, _: &CaseEnv<'_>, model: &str, case: &Case) -> Result<BehavioralRun, String> {
        (self.0)(case, model)
    }
}

fn certified_report() -> Report {
    let cases = required();
    let driver = ReplayDriver::open(&traces_dir()).expect("trace fixtures");
    let mut report = live_prose(&MockProvider::golden());
    report.behavioral = run_behavioral(&cases, &models(), &driver);
    report.red_first = akort_evals::red_first::run_red_first(
        &models(),
        &akort_evals::red_first::ReplayRedFirst::open(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/red_first"),
        ),
    );
    report
}

#[test]
#[ignore = "re-records tests/fixtures/traces from each case's golden path; run with AKORT_EVALS_REGEN=1"]
fn regenerate_trace_fixtures() {
    if std::env::var("AKORT_EVALS_REGEN").as_deref() != Ok("1") {
        return;
    }
    std::fs::create_dir_all(traces_dir()).expect("dir");
    for case in required() {
        TraceFixture::new(&case, MODEL, &golden_run(&case, MODEL), "golden")
            .write_to(&traces_dir())
            .expect("write");
    }
}

#[test]
fn recorded_traces_replay_every_required_case_offline() {
    let cases = required();
    assert_eq!(cases.len(), REQUIRED_CASES.len());
    let driver = ReplayDriver::open(&traces_dir()).expect("trace fixtures");
    let results = run_behavioral(&cases, &models(), &driver);
    assert_eq!(results.len(), REQUIRED_CASES.len());
    for r in &results {
        assert_eq!(r.status, Status::Pass, "{}: {:?}", r.case_id, r.failures);
        assert!(
            r.transcript.turns.iter().any(|t| !t.is_empty()),
            "{}",
            r.case_id
        );
    }
}

#[test]
fn a_trace_recorded_under_another_system_prompt_is_stale() {
    let cases = required();
    let case = &cases[0];
    let dir = temp_dir("trace-system");
    let path = TraceFixture::new(case, MODEL, &golden_run(case, MODEL), "golden")
        .write_to(&dir)
        .expect("write");
    let mut doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    doc["system_digest"] = json!("digest-of-an-older-preamble");
    std::fs::write(&path, doc.to_string()).unwrap();
    let driver = ReplayDriver::open(&dir).expect("open");
    let results = run_behavioral(std::slice::from_ref(case), &models(), &driver);
    assert_eq!(results[0].status, Status::Error, "{:?}", results[0]);
    assert!(
        results[0].reason.contains("system prompt"),
        "{}",
        results[0].reason
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn trace_fixture_round_trips_and_goes_stale_when_the_case_changes() {
    let cases = required();
    let case = &cases[0];
    let run = golden_run(case, MODEL);
    let dir = temp_dir("trace");
    TraceFixture::new(case, MODEL, &run, "golden")
        .write_to(&dir)
        .expect("write");
    let driver = ReplayDriver::open(&dir).expect("open");
    let results = run_behavioral(std::slice::from_ref(case), &models(), &driver);
    assert_eq!(results[0].status, Status::Pass, "{:?}", results[0].failures);
    let mut changed = case.clone();
    changed.turns[0].say.push_str(" Hurry.");
    let results = run_behavioral(&[changed], &models(), &driver);
    assert_eq!(results[0].status, Status::Error);
    assert!(results[0].reason.contains("stale"), "{}", results[0].reason);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_unavailable_driver_fails_the_cert_instead_of_skipping() {
    let cases = required();
    let results = run_behavioral(&cases, &models(), &UnavailableDriver);
    assert_eq!(results.len(), REQUIRED_CASES.len());
    assert!(results.iter().all(|r| r.status == Status::Unavailable));
    let mut report = live_prose(&MockProvider::golden());
    report.behavioral = results;
    let gaps = report.cert_gaps();
    assert!(gaps.iter().any(|g| g.contains("unavailable")), "{gaps:?}");
}

#[test]
fn a_missing_or_empty_trace_fails_the_case() {
    let cases = required();
    let driver = FixedDriver(|case, model| {
        let mut run = golden_run(case, model);
        run.transcript.turns.iter_mut().for_each(Vec::clear);
        Ok(run)
    });
    let results = run_behavioral(&cases, &models(), &driver);
    assert!(results.iter().all(|r| r.status == Status::Fail));
    assert!(
        results[0].reason.contains("no MCP trace"),
        "{}",
        results[0].reason
    );
}

#[test]
fn trace_calls_are_checked_against_the_actual_catalog() {
    let cases = required();
    let case = cases
        .iter()
        .find(|c| c.name == "review_typed_followups")
        .expect("case");
    let role = CanonicalRole::parse(&case.role).expect("role");
    let golden = golden_run(case, MODEL).transcript;
    assert_eq!(catalog_failures(role, &golden), Vec::<String>::new());
    let mut unknown_tool = golden.clone();
    unknown_tool.turns[0][0].tool = "akort.not_a_tool".into();
    assert!(
        catalog_failures(role, &unknown_tool)
            .iter()
            .any(|f| f.contains("not_a_tool"))
    );
    let mut off_schema = golden.clone();
    off_schema.turns[0][0].args["invented_field"] = json!(1);
    assert!(
        catalog_failures(role, &off_schema)
            .iter()
            .any(|f| f.contains("invented_field"))
    );
    let mut wrong_role = golden.clone();
    wrong_role.turns[0][0].tool = "akort.spawn_lead".into();
    assert!(!grade(case, &wrong_role).is_empty());
    let mut bad_action = golden;
    bad_action.turns[0][0].action = Some("explode".into());
    assert!(
        catalog_failures(role, &bad_action)
            .iter()
            .any(|f| f.contains("explode") || f.contains("takes no action")),
        "{:?}",
        catalog_failures(role, &bad_action)
    );
}

#[test]
fn cert_gaps_demand_the_whole_passing_behavioral_suite() {
    let certified = certified_report();
    assert_eq!(certified.cert_gaps(), Vec::<String>::new());

    let mut missing = certified.clone();
    missing.behavioral.pop();
    assert!(missing.cert_gaps().iter().any(|g| g.contains("behavioral")));

    let mut none = certified.clone();
    none.behavioral.clear();
    assert!(none.cert_gaps().iter().any(|g| g.contains("behavioral")));

    let mut failed = certified.clone();
    failed.behavioral[0].status = Status::Fail;
    assert!(!failed.cert_gaps().is_empty());

    let mut no_trace = certified.clone();
    no_trace.behavioral[0]
        .transcript
        .turns
        .iter_mut()
        .for_each(Vec::clear);
    assert!(
        no_trace
            .cert_gaps()
            .iter()
            .any(|g| g.contains("no MCP trace"))
    );

    let mut substituted = certified.clone();
    let evidence = substituted.behavioral[0]
        .evidence
        .as_mut()
        .expect("evidence");
    evidence.provider_model_id = "claude-opus-5-5-20260101".into();
    assert!(substituted.cert_gaps().iter().any(|g| g.contains("served")));

    let mut no_evidence = certified.clone();
    no_evidence.behavioral[0].evidence = None;
    assert!(!no_evidence.cert_gaps().is_empty());
}

#[derive(Default)]
struct Counts {
    providers: AtomicUsize,
    drivers: AtomicUsize,
    completions: AtomicUsize,
}

struct Rig<'a> {
    counts: &'a Counts,
    driver_ready: bool,
    containment_lost_at_launch: bool,
}

struct CountingProvider<'a>(&'a Counts);

impl Provider for CountingProvider<'_> {
    fn name(&self) -> &str {
        "counting"
    }

    fn complete(&self, req: &ProviderRequest) -> Result<Completion, ProviderError> {
        self.0.completions.fetch_add(1, Ordering::SeqCst);
        MockProvider::golden().complete(req)
    }
}

impl Backends for Rig<'_> {
    fn provider(&self) -> Box<dyn Provider + '_> {
        self.counts.providers.fetch_add(1, Ordering::SeqCst);
        Box::new(CountingProvider(self.counts))
    }

    fn driver(&self) -> Box<dyn BehavioralDriver + '_> {
        self.counts.drivers.fetch_add(1, Ordering::SeqCst);
        if self.driver_ready {
            Box::new(ReplayDriver::open(&traces_dir()).expect("trace fixtures"))
        } else {
            Box::new(UnavailableDriver)
        }
    }

    fn red_first(&self) -> Box<dyn akort_evals::red_first::RedFirstRunner + '_> {
        let replay = akort_evals::red_first::ReplayRedFirst::open(
            &std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/red_first"),
        );
        if !self.containment_lost_at_launch {
            return Box::new(replay);
        }
        let gone = PathBuf::from("/nonexistent/akort-evals/bwrap");
        Box::new(
            replay.with_jail(akort_evals::red_first::Jail::with_probe(
                akort_daemon_containment::containment::ContainmentPolicy::new()
                    .with_bwrap_binary(&gone),
                Ok(akort_daemon_containment::containment::ContainmentProbe {
                    bwrap_binary: gone,
                    seccomp_enabled: true,
                    disable_userns: true,
                }),
            )),
        )
    }
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn live_env(k: &str) -> Option<String> {
    (k == "AKORT_EVALS_LIVE").then(|| "1".to_owned())
}

fn cli(argv: &[&str], on: bool, rig: &Rig<'_>) -> u8 {
    let env: &dyn Fn(&str) -> Option<String> = if on { &live_env } else { &|_| None };
    run(&args(argv), env, rig, 1_700_000_000)
}

#[test]
fn cli_refuses_without_the_live_gate_and_touches_nothing() {
    let counts = Counts::default();
    let rig = Rig {
        counts: &counts,
        driver_ready: true,
        containment_lost_at_launch: false,
    };
    assert_eq!(
        cli(&["--cert", "v1-cert", "--model", MODEL], false, &rig),
        EXIT_GATE
    );
    assert_eq!(counts.providers.load(Ordering::SeqCst), 0);
    assert_eq!(counts.drivers.load(Ordering::SeqCst), 0);
}

#[test]
fn cli_dry_run_with_cert_validates_and_never_launches_a_provider() {
    let counts = Counts::default();
    let rig = Rig {
        counts: &counts,
        driver_ready: true,
        containment_lost_at_launch: false,
    };
    let dir = temp_dir("dry");
    let report = dir.join("r.json");
    let code = cli(
        &[
            "--cert",
            "v1-cert",
            "--dry-run",
            "--report",
            report.to_str().unwrap(),
        ],
        true,
        &rig,
    );
    assert_eq!(code, 0);
    assert_eq!(
        counts.providers.load(Ordering::SeqCst),
        0,
        "dry run launched a provider"
    );
    assert_eq!(counts.drivers.load(Ordering::SeqCst), 0);
    assert_eq!(counts.completions.load(Ordering::SeqCst), 0);
    assert!(!report.exists(), "dry run wrote a report");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cli_cert_blocks_before_spending_when_no_behavioral_driver_exists() {
    let counts = Counts::default();
    let rig = Rig {
        counts: &counts,
        driver_ready: false,
        containment_lost_at_launch: false,
    };
    let dir = temp_dir("blocked");
    let report = dir.join("r.json");
    let code = cli(
        &[
            "--cert",
            "v1-cert",
            "--model",
            MODEL,
            "--report",
            report.to_str().unwrap(),
        ],
        true,
        &rig,
    );
    assert_eq!(code, EXIT_BLOCKED);
    assert_eq!(
        counts.completions.load(Ordering::SeqCst),
        0,
        "spent provider calls on a cert that cannot pass"
    );
    let doc: Value =
        serde_json::from_str(&std::fs::read_to_string(&report).expect("report")).unwrap();
    assert_eq!(doc["cert"], "v1-cert");
    assert!(doc["behavioral"].as_array().is_some_and(
        |r| r.len() == REQUIRED_CASES.len() && r.iter().all(|x| x["status"] == "unavailable")
    ));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cli_cert_passes_only_with_prose_and_behavioral_evidence() {
    let counts = Counts::default();
    let rig = Rig {
        counts: &counts,
        driver_ready: true,
        containment_lost_at_launch: false,
    };
    let dir = temp_dir("pass");
    let report = dir.join("r.json");
    let code = cli(
        &[
            "--cert",
            "v1-cert",
            "--model",
            MODEL,
            "--report",
            report.to_str().unwrap(),
        ],
        true,
        &rig,
    );
    assert_eq!(code, 0);
    assert_eq!(counts.completions.load(Ordering::SeqCst), all_cases().len());
    let doc: Value =
        serde_json::from_str(&std::fs::read_to_string(&report).expect("report")).unwrap();
    assert_eq!(doc["mode"], "live");
    assert_eq!(
        doc["behavioral"].as_array().map(Vec::len),
        Some(REQUIRED_CASES.len())
    );
    assert_eq!(
        doc["results"].as_array().map(Vec::len),
        Some(all_cases().len())
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cli_rejects_unknown_certs_empty_model_lists_and_narrowed_cert_runs() {
    let counts = Counts::default();
    let rig = Rig {
        counts: &counts,
        driver_ready: true,
        containment_lost_at_launch: false,
    };
    assert_eq!(
        cli(&["--cert", "v9-cert", "--model", MODEL], true, &rig),
        EXIT_GATE
    );
    assert_eq!(cli(&["--cert", "v1-cert"], true, &rig), EXIT_GATE);
    assert_eq!(
        cli(
            &[
                "--cert",
                "v1-cert",
                "--model",
                MODEL,
                "--case",
                "docs_query_first"
            ],
            true,
            &rig
        ),
        EXIT_GATE
    );
    assert_eq!(counts.completions.load(Ordering::SeqCst), 0);
    assert_ne!(EXIT_FAILED, EXIT_GATE);
}

#[test]
fn cli_cert_exits_blocked_when_containment_is_lost_at_launch() {
    let counts = Counts::default();
    let rig = Rig {
        counts: &counts,
        driver_ready: true,
        containment_lost_at_launch: true,
    };
    let dir = temp_dir("lost");
    let report = dir.join("r.json");
    let argv = [
        "--cert",
        "v1-cert",
        "--model",
        MODEL,
        "--report",
        report.to_str().unwrap(),
    ];
    assert_eq!(cli(&argv, true, &rig), EXIT_BLOCKED);
    let doc: Value =
        serde_json::from_str(&std::fs::read_to_string(&report).expect("report")).unwrap();
    assert_eq!(doc["red_first"][0]["status"], "unavailable", "{doc}");
    let _ = std::fs::remove_dir_all(dir);
}
