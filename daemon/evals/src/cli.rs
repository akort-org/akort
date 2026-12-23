// SPDX-License-Identifier: AGPL-3.0-only
//! The `live` runner's flow, with its backends injected so the gate, dry run and cert paths test offline.

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::behavioral::{
    BehavioralDriver, BehavioralResult, Case, REQUIRED_CASES, Transcript, load_validated_cases,
    run_behavioral, with_isolated_daemon,
};
use crate::cases::all_cases;
use crate::gate::{Cert, GateError, authorize, live_enabled};
use crate::provider::Provider;
use crate::red_first::{
    CASE_ID as RED_FIRST_CASE_ID, RedFirstResult, RedFirstRunner, run_red_first,
};
use crate::report::{Mode, Redactor, Report, Status, run_cases};

pub const EXIT_FAILED: u8 = 1;
pub const EXIT_GATE: u8 = 2;
pub const EXIT_BLOCKED: u8 = 3;

/// What a run drives: the provider for the prose cases, the model-to-MCP driver for the behavioral ones, and the sandbox runner for red-first.
pub trait Backends {
    fn provider(&self) -> Box<dyn Provider + '_>;
    fn driver(&self) -> Box<dyn BehavioralDriver + '_>;
    fn red_first(&self) -> Box<dyn RedFirstRunner + '_>;
}

type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

#[derive(Default)]
struct Args {
    dry_run: bool,
    cases: Vec<String>,
    models: Vec<String>,
    cert: Option<String>,
    report: Option<PathBuf>,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut parsed = Args::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |what: &str| it.next().cloned().ok_or(format!("{arg} needs {what}"));
        match arg.as_str() {
            "--dry-run" => parsed.dry_run = true,
            "--case" => parsed.cases.push(value("a name")?),
            "--model" => parsed.models.push(value("a key")?),
            "--cert" => parsed.cert = Some(value("a name")?),
            "--report" => parsed.report = Some(PathBuf::from(value("a path")?)),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(parsed)
}

fn env_list(env: Env<'_>, key: &str) -> Vec<String> {
    env(key)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `--model` wins; otherwise the cheapest capable model (`AKORT_EVALS_CHEAP_MODEL`) plus the target models (`AKORT_EVALS_MODELS`).
fn select_models(flags: &[String], env: Env<'_>) -> Vec<String> {
    let mut models = if flags.is_empty() {
        let mut all = env_list(env, "AKORT_EVALS_CHEAP_MODEL");
        all.extend(env_list(env, "AKORT_EVALS_MODELS"));
        all
    } else {
        flags.to_vec()
    };
    let mut seen = BTreeSet::new();
    models.retain(|m| seen.insert(m.clone()));
    models
}

fn report_path(args: &Args, cert: Cert, now: u64) -> PathBuf {
    args.report.clone().unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/akort-evals")
            .join(format!("{}-{now}.json", cert.as_str().unwrap_or("live")))
    })
}

fn finish(report: &Report, path: &PathBuf, redactor: &Redactor) -> Result<(), u8> {
    for r in &report.results {
        println!("{:?} {} [{}] {}", r.status, r.case_id, r.model, r.reason);
    }
    for r in &report.behavioral {
        println!(
            "{:?} behavioral {} [{}] {}",
            r.status, r.case_id, r.model, r.reason
        );
    }
    for r in &report.red_first {
        println!("{:?} red-first [{}] {}", r.status, r.model, r.reason);
    }
    report.write(path, redactor).map_err(|e| {
        eprintln!("akort-evals live: write {path:?}: {e}");
        EXIT_FAILED
    })?;
    println!("report: {}", path.display());
    Ok(())
}

fn behavioral_code(report: &Report) -> u8 {
    let results = &report.behavioral;
    if results.iter().any(|r| r.status == Status::Unavailable) {
        EXIT_BLOCKED
    } else if results.iter().any(|r| r.status != Status::Pass) {
        EXIT_FAILED
    } else {
        0
    }
}

fn unavailable_behavioral(
    required: &[Case],
    models: &[String],
    reason: &str,
) -> Vec<BehavioralResult> {
    let mut results = Vec::with_capacity(required.len() * models.len());
    for case in required {
        for model in models {
            results.push(BehavioralResult {
                case_id: case.name.clone(),
                role: case.role.clone(),
                model: model.clone(),
                status: Status::Unavailable,
                reason: reason.to_owned(),
                failures: Vec::new(),
                transcript: Transcript::default(),
                evidence: None,
            });
        }
    }
    results
}

fn unavailable_red_first(models: &[String], reason: &str) -> Vec<RedFirstResult> {
    models
        .iter()
        .map(|model| RedFirstResult {
            case_id: RED_FIRST_CASE_ID.to_owned(),
            model: model.clone(),
            status: Status::Unavailable,
            reason: reason.to_owned(),
            failures: Vec::new(),
            events: Vec::new(),
            evidence: None,
        })
        .collect()
}

fn certify(
    cert: Cert,
    args: &Args,
    models: &[String],
    required: &[Case],
    backends: &dyn Backends,
    now: u64,
) -> u8 {
    let redactor = Redactor::from_env();
    let driver = backends.driver();
    let red_first = backends.red_first();
    let path = report_path(args, cert, now);
    if let Err(reason) = driver.available().and_then(|()| red_first.available()) {
        eprintln!("akort-evals live: BLOCKED: {reason}");
        let mut report = Report::new(Mode::Live, "unavailable", now, Vec::new());
        report.cert = cert.as_str().map(str::to_owned);
        report.behavioral = unavailable_behavioral(required, models, &reason);
        report.red_first = unavailable_red_first(models, &reason);
        let _ = finish(&report, &path, &redactor);
        for gap in report.cert_gaps() {
            eprintln!("cert gap: {gap}");
        }
        return EXIT_BLOCKED;
    }
    let provider = backends.provider();
    let mut report = run_cases(&*provider, &all_cases(), models, Mode::Live, &redactor, now);
    report.cert = cert.as_str().map(str::to_owned);
    report.behavioral = run_behavioral(required, models, &*driver);
    report.red_first = run_red_first(models, &*red_first);
    if let Err(code) = finish(&report, &path, &redactor) {
        return code;
    }
    let gaps = report.cert_gaps();
    for gap in &gaps {
        eprintln!("cert gap: {gap}");
    }
    let blocked = report.red_first.iter().map(|r| r.status);
    if blocked
        .chain(report.behavioral.iter().map(|r| r.status))
        .any(|s| s == Status::Unavailable)
    {
        EXIT_BLOCKED
    } else if gaps.is_empty() {
        0
    } else {
        EXIT_FAILED
    }
}

fn behavioral_only(
    args: &Args,
    models: &[String],
    selected: &[Case],
    backends: &dyn Backends,
    now: u64,
) -> u8 {
    let redactor = Redactor::from_env();
    let driver = backends.driver();
    if let Err(reason) = driver.available() {
        eprintln!("akort-evals live: BLOCKED: {reason}");
        return EXIT_BLOCKED;
    }
    let mut report = Report::new(Mode::Live, "behavioral", now, Vec::new());
    report.behavioral = run_behavioral(selected, models, &*driver);
    let path = report_path(args, Cert::None, now);
    if let Err(code) = finish(&report, &path, &redactor) {
        return code;
    }
    behavioral_code(&report)
}

pub fn run(args: &[String], env: Env<'_>, backends: &dyn Backends, now: u64) -> u8 {
    if !live_enabled(env) {
        eprintln!(
            "akort-evals live: refusing to run; {}",
            GateError::LiveDisabled
        );
        eprintln!("This pre-ship runner drives real models and never runs in CI or `cargo test`.");
        return EXIT_GATE;
    }
    let args = match parse_args(args) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("akort-evals live: {message}");
            return EXIT_GATE;
        }
    };
    let cert = match authorize(args.cert.as_deref(), env) {
        Ok(cert) => cert,
        Err(e) => {
            eprintln!("akort-evals live: {e}");
            return EXIT_GATE;
        }
    };
    if cert != Cert::None && !args.cases.is_empty() {
        eprintln!("akort-evals live: a certification run cannot be narrowed with --case");
        return EXIT_GATE;
    }
    let all = match load_validated_cases() {
        Ok(all) => all,
        Err(message) => {
            eprintln!("akort-evals live: {message}");
            return EXIT_FAILED;
        }
    };
    if let Some(unknown) = args
        .cases
        .iter()
        .find(|w| !all.iter().any(|c| &c.name == *w))
    {
        eprintln!("akort-evals live: no case named {unknown:?}");
        return EXIT_GATE;
    }
    if args.dry_run {
        return dry_run(&all, cert);
    }
    let models = select_models(&args.models, env);
    if models.is_empty() {
        eprintln!(
            "akort-evals live: no models; pass --model <key> or set AKORT_EVALS_CHEAP_MODEL / AKORT_EVALS_MODELS"
        );
        return EXIT_GATE;
    }
    if cert == Cert::None {
        let selected: Vec<Case> = all
            .into_iter()
            .filter(|c| args.cases.is_empty() || args.cases.contains(&c.name))
            .collect();
        return behavioral_only(&args, &models, &selected, backends, now);
    }
    let required: Vec<Case> = all
        .into_iter()
        .filter(|c| REQUIRED_CASES.contains(&c.name.as_str()))
        .collect();
    certify(cert, &args, &models, &required, backends, now)
}

/// Validates cases and opens an isolated daemon; launches no provider and writes no report.
fn dry_run(all: &[Case], cert: Cert) -> u8 {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _guard = runtime.enter();
    if let Err(message) = with_isolated_daemon("dry-run", |_, _| ()) {
        eprintln!("akort-evals live: isolated daemon smoke failed: {message}");
        return EXIT_FAILED;
    }
    println!(
        "dry-run ok: {} behavioral cases validated (structure, tools, actions, codes, grader self-check); isolated daemon opens",
        all.len()
    );
    if let Some(name) = cert.as_str() {
        println!(
            "{name}: would run {} prose cases and {} behavioral cases per model; nothing launched",
            all_cases().len(),
            REQUIRED_CASES.len()
        );
    }
    for case in all {
        println!("  {} (role {})", case.name, case.role);
    }
    0
}
