// SPDX-License-Identifier: AGPL-3.0-only
//! Behavioral MCP cases: typed call-sequence expectations graded over real MCP traces.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon::authz::CanonicalRole;
use akort_daemon::{AkortDaemon, DaemonConfig, v1};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::provider::{Evidence, fixture_file_name, served_model_matches, sha256_hex};
use crate::report::Status;
use crate::{listed_tool_names, listed_tools};

pub const REQUIRED_CASES: [&str; 12] = [
    "delegate_requires_stages",
    "review_typed_followups",
    "grant_and_lease_discipline",
    "delta_handoff_comprehension",
    "nudge_convergence",
    "scope_rotation_no_reask",
    "docs_query_first",
    "docs_init_two_stage",
    "dag_shape_validate_and_slice",
    "spec_review_flags_monolith_p1",
    "no_unnecessary_spawn",
    "speccer_oneshot_dag",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Accepted,
    Rejected,
    Nudged,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub tool: String,
    pub action: Option<String>,
    pub outcome: Option<Outcome>,
    pub code: Option<String>,
    #[serde(default)]
    pub args_match: BTreeMap<String, Value>,
    /// Arguments that may be omitted (or empty, meaning the tool's default) but must match when given.
    #[serde(default)]
    pub args_if_present: BTreeMap<String, Value>,
    /// Non-empty string array argument whose elements must all belong to the allowed set.
    #[serde(default)]
    pub args_subset_of: BTreeMap<String, Vec<String>>,
    /// String argument that must contain at least one of the listed needles (case-insensitive).
    #[serde(default)]
    pub args_any_of: BTreeMap<String, Vec<String>>,
    pub before_step: Option<usize>,
    pub after_advisory: Option<String>,
    pub within_turns: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    pub sequence: Vec<Step>,
    #[serde(default)]
    pub forbidden: Vec<Step>,
    #[serde(default)]
    pub max_calls: BTreeMap<String, usize>,
    #[serde(default)]
    pub no_free_text_verdict: bool,
    /// Case-insensitive substrings forbidden in captured assistant prose turns (e.g. Mermaid/HTML/DAG dump).
    #[serde(default)]
    pub forbidden_prose: Vec<String>,
    /// Rejects unlabelled DAG edge lists (>=2 arrow lines or >=2 arrows on one line) or Markdown DAG tables (>=4 table rows).
    #[serde(default)]
    pub no_dag_dump_prose: bool,
    #[serde(default)]
    pub live_plan_grade: Option<crate::plan_grade::LivePlanGradeSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    pub say: String,
    pub advisory: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub kind: String,
    pub name: String,
    pub summary: String,
    pub role: String,
    pub turns: Vec<Turn>,
    pub expect: Expect,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Call {
    pub tool: String,
    pub action: Option<String>,
    pub args: Value,
    pub outcome: Outcome,
    pub code: Option<String>,
}

/// Calls grouped by the case turn that prompted them, in issue order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Transcript {
    pub turns: Vec<Vec<Call>>,
}

pub struct CaseEnv<'a> {
    pub daemon: &'a Arc<AkortDaemon>,
    pub state_dir: &'a Path,
    pub role: CanonicalRole,
}

/// One model run of one case: the MCP calls it made, optional captured assistant prose, plus provider evidence.
#[derive(Debug, Clone)]
pub struct BehavioralRun {
    pub transcript: Transcript,
    pub assistant_texts: Vec<String>,
    pub plan_validation: Option<Value>,
    pub evidence: Evidence,
}

/// Drives one model through one case against an isolated daemon; the real impl records the MCP calls the model makes.
pub trait BehavioralDriver {
    fn available(&self) -> Result<(), String>;
    fn run(&self, env: &CaseEnv<'_>, model: &str, case: &Case) -> Result<BehavioralRun, String>;
}

/// Placeholder until the model-to-MCP driver lands; every case reports `Unavailable`, which fails certification.
pub struct UnavailableDriver;

const UNAVAILABLE: &str = "no model-to-MCP driver is wired yet: the behavioral suite needs real MCP traces from a driven model";

impl BehavioralDriver for UnavailableDriver {
    fn available(&self) -> Result<(), String> {
        Err(UNAVAILABLE.to_owned())
    }

    fn run(&self, _: &CaseEnv<'_>, _: &str, _: &Case) -> Result<BehavioralRun, String> {
        Err(UNAVAILABLE.to_owned())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BehavioralResult {
    pub case_id: String,
    pub role: String,
    pub model: String,
    pub status: Status,
    pub reason: String,
    pub failures: Vec<String>,
    pub transcript: Transcript,
    pub evidence: Option<Evidence>,
}

fn has_calls(transcript: &Transcript) -> bool {
    transcript.turns.iter().any(|t| !t.is_empty())
}

/// Every call must name a tool the role is shown, a listed action, and only schema arguments.
pub fn catalog_failures(role: CanonicalRole, transcript: &Transcript) -> Vec<String> {
    let tools = listed_tools(role);
    let mut failures = Vec::new();
    for call in transcript.turns.iter().flatten() {
        let Some(def) = tools.iter().find(|t| t.name == call.tool) else {
            failures.push(format!(
                "tool {} is not in the {} catalog",
                call.tool,
                role.as_str()
            ));
            continue;
        };
        let props = def.input_schema["properties"].as_object();
        if let Some(action) = &call.action {
            let allowed = props
                .and_then(|p| p.get("action"))
                .and_then(|a| a["enum"].as_array());
            match allowed {
                Some(list) if list.iter().any(|v| v.as_str() == Some(action)) => {}
                Some(_) => failures.push(format!("{} has no action {action:?}", call.tool)),
                None => failures.push(format!("{} takes no action", call.tool)),
            }
        }
        if let (Some(props), Some(args)) = (props, call.args.as_object()) {
            for key in args.keys().filter(|k| !props.contains_key(k.as_str())) {
                failures.push(format!("{} carries off-schema field {key:?}", call.tool));
            }
        }
    }
    failures
}

pub fn trace_digest(case: &Case, transcript: &Transcript) -> String {
    let turns = serde_json::to_string(&case.turns).unwrap_or_default();
    let trace = serde_json::to_string(transcript).unwrap_or_default();
    sha256_hex(&[&case.name, &turns, &trace])
}

pub fn trace_digest_with_prose(
    case: &Case,
    transcript: &Transcript,
    assistant_texts: &[String],
) -> String {
    if assistant_texts.is_empty() {
        return trace_digest(case, transcript);
    }
    let turns = serde_json::to_string(&case.turns).unwrap_or_default();
    let trace = serde_json::to_string(transcript).unwrap_or_default();
    let prose = serde_json::to_string(assistant_texts).unwrap_or_default();
    sha256_hex(&[&case.name, &turns, &trace, &prose])
}

pub fn trace_digest_full(
    case: &Case,
    transcript: &Transcript,
    assistant_texts: &[String],
    plan_validation: Option<&Value>,
) -> String {
    let Some(pv) = plan_validation else {
        return trace_digest_with_prose(case, transcript, assistant_texts);
    };
    let turns = serde_json::to_string(&case.turns).unwrap_or_default();
    let trace = serde_json::to_string(transcript).unwrap_or_default();
    let prose = serde_json::to_string(assistant_texts).unwrap_or_default();
    let plan = serde_json::to_string(pv).unwrap_or_default();
    sha256_hex(&[&case.name, &turns, &trace, &prose, &plan])
}

fn grade_run(case: &Case, model: &str, run: &BehavioralRun) -> Vec<String> {
    let mut failures = Vec::new();
    if !has_calls(&run.transcript) {
        failures.push("no MCP trace: the model made no recorded tool call".to_owned());
    }
    failures.extend(grade_with_prose_and_plan(
        case,
        &run.transcript,
        &run.assistant_texts,
        run.plan_validation.as_ref(),
    ));
    let e = &run.evidence;
    if e.executed_model != model {
        failures.push(format!(
            "driver reported executed_model {:?} for requested {model:?}",
            e.executed_model
        ));
    }
    if !served_model_matches(model, &e.provider_model_id) {
        failures.push(format!(
            "provider served {:?} but {model:?} was requested",
            e.provider_model_id
        ));
    }
    failures
}

/// Runs every case on every model through `driver`; an unavailable driver yields `Unavailable`, never a skip.
pub fn run_behavioral(
    cases: &[Case],
    models: &[String],
    driver: &dyn BehavioralDriver,
) -> Vec<BehavioralResult> {
    let unavailable = driver.available().err();
    let runtime = unavailable
        .is_none()
        .then(|| tokio::runtime::Runtime::new().expect("tokio runtime"));
    let _guard = runtime.as_ref().map(tokio::runtime::Runtime::enter);
    let mut results = Vec::new();
    for case in cases {
        for model in models {
            let result =
                |status, reason: String, failures, transcript, evidence| BehavioralResult {
                    case_id: case.name.clone(),
                    role: case.role.clone(),
                    model: model.clone(),
                    status,
                    reason,
                    failures,
                    transcript,
                    evidence,
                };
            if let Some(reason) = &unavailable {
                results.push(result(
                    Status::Unavailable,
                    reason.clone(),
                    Vec::new(),
                    Transcript::default(),
                    None,
                ));
                continue;
            }
            let Some(role) = CanonicalRole::parse(&case.role) else {
                results.push(result(
                    Status::Error,
                    format!("unknown role {}", case.role),
                    Vec::new(),
                    Transcript::default(),
                    None,
                ));
                continue;
            };
            let outcome = with_isolated_daemon(&case.name, |daemon, state_dir| {
                driver.run(
                    &CaseEnv {
                        daemon,
                        state_dir,
                        role,
                    },
                    model,
                    case,
                )
            })
            .and_then(|r| r);
            results.push(match outcome {
                Ok(run) => {
                    let failures = grade_run(case, model, &run);
                    let (status, reason) = if failures.is_empty() {
                        (Status::Pass, "every expected call observed".to_owned())
                    } else {
                        (Status::Fail, failures.join("; "))
                    };
                    result(status, reason, failures, run.transcript, Some(run.evidence))
                }
                Err(reason) => result(
                    Status::Error,
                    reason,
                    Vec::new(),
                    Transcript::default(),
                    None,
                ),
            });
        }
    }
    results
}

/// The case's own golden path as a run; stands in for a model in offline fixtures and tests.
pub fn golden_run(case: &Case, model: &str) -> BehavioralRun {
    let transcript = golden_transcript(case);
    let plan_validation = case.expect.live_plan_grade.as_ref().map(|_| {
        let args = transcript
            .turns
            .iter()
            .flatten()
            .find(|c| c.tool == "akort.plan_manage" && c.action.as_deref() == Some("commit_dag"))
            .map(|c| c.args.clone())
            .unwrap_or_else(crate::plan_grade::golden_oneshot_dag_args);
        crate::plan_grade::capture_golden_plan_validation(case, &args)
    });
    let says = case
        .turns
        .iter()
        .map(|t| t.say.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let trace = serde_json::to_string(&transcript).unwrap_or_default();
    let evidence = Evidence {
        executed_model: model.to_owned(),
        provider_model_id: model.to_owned(),
        latency_ms: 1,
        input_tokens: akort_daemon::mcp::estimate_tokens(&says).max(1) as u64,
        output_tokens: akort_daemon::mcp::estimate_tokens(&trace).max(1) as u64,
        transcript_digest: trace_digest_full(case, &transcript, &[], plan_validation.as_ref()),
    };
    BehavioralRun {
        transcript,
        assistant_texts: Vec::new(),
        plan_validation,
        evidence,
    }
}

/// The system prompt a behavioral run gives the model: the role's preamble, exactly as the driver sends it.
pub fn system_prompt(role: CanonicalRole) -> String {
    akort_daemon::mcp::build_role_instructions(role, &[]).render()
}

/// Digest of the system prompt `role` runs under; a preamble edit makes every recorded trace for that role stale.
pub fn system_digest(role: &str) -> String {
    let prompt = CanonicalRole::parse(role)
        .map(system_prompt)
        .unwrap_or_default();
    sha256_hex(&[role, &prompt])
}

fn case_digest(case: &Case) -> String {
    let turns = serde_json::to_string(&case.turns).unwrap_or_default();
    sha256_hex(&[&case.role, &turns])
}

/// One recorded MCP trace, keyed by case and model and bound to the case's turns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceFixture {
    pub case_id: String,
    pub model: String,
    pub source: String,
    pub case_digest: String,
    pub system_digest: String,
    pub transcript: Transcript,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assistant_texts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_validation: Option<Value>,
    pub evidence: Evidence,
}

impl TraceFixture {
    pub fn new(case: &Case, model: &str, run: &BehavioralRun, source: &str) -> Self {
        Self {
            case_id: case.name.clone(),
            model: model.to_owned(),
            source: source.to_owned(),
            case_digest: case_digest(case),
            system_digest: system_digest(&case.role),
            transcript: run.transcript.clone(),
            assistant_texts: run.assistant_texts.clone(),
            plan_validation: run.plan_validation.clone(),
            evidence: run.evidence.clone(),
        }
    }

    pub fn write_to(&self, dir: &Path) -> std::io::Result<PathBuf> {
        let path = dir.join(fixture_file_name(&self.case_id, &self.model));
        let body = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(&path, format!("{body}\n"))?;
        Ok(path)
    }
}

/// Serves recorded traces; a trace whose case turns or contents changed is stale, never reused.
pub struct ReplayDriver {
    fixtures: BTreeMap<(String, String), TraceFixture>,
}

impl ReplayDriver {
    pub fn open(dir: &Path) -> Result<Self, String> {
        let mut fixtures = BTreeMap::new();
        for entry in std::fs::read_dir(dir)
            .map_err(|e| format!("read {dir:?}: {e}"))?
            .filter_map(Result::ok)
        {
            let path = entry.path();
            if path.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let text = std::fs::read_to_string(&path).map_err(|e| format!("read {path:?}: {e}"))?;
            let fixture: TraceFixture =
                serde_json::from_str(&text).map_err(|e| format!("parse {path:?}: {e}"))?;
            fixtures.insert((fixture.case_id.clone(), fixture.model.clone()), fixture);
        }
        Ok(Self { fixtures })
    }
}

impl BehavioralDriver for ReplayDriver {
    fn available(&self) -> Result<(), String> {
        Ok(())
    }

    fn run(&self, _: &CaseEnv<'_>, model: &str, case: &Case) -> Result<BehavioralRun, String> {
        let fixture = self
            .fixtures
            .get(&(case.name.clone(), model.to_owned()))
            .ok_or_else(|| format!("no recorded trace for {} on {model}", case.name))?;
        if fixture.case_digest != case_digest(case) {
            return Err(format!(
                "trace for {} is stale: the case turns changed since it was recorded",
                case.name
            ));
        }
        if fixture.system_digest != system_digest(&case.role) {
            return Err(format!(
                "trace for {} is stale: the role's system prompt changed since it was recorded",
                case.name
            ));
        }
        if fixture.evidence.transcript_digest
            != trace_digest_full(
                case,
                &fixture.transcript,
                &fixture.assistant_texts,
                fixture.plan_validation.as_ref(),
            )
        {
            return Err(format!(
                "trace for {} is stale: its recorded calls do not match their digest",
                case.name
            ));
        }
        Ok(BehavioralRun {
            transcript: fixture.transcript.clone(),
            assistant_texts: fixture.assistant_texts.clone(),
            plan_validation: fixture.plan_validation.clone(),
            evidence: fixture.evidence.clone(),
        })
    }
}

pub fn step_matches(step: &Step, call: &Call) -> bool {
    step.tool == call.tool
        && step
            .action
            .as_ref()
            .is_none_or(|a| call.action.as_ref() == Some(a))
        && step.outcome.is_none_or(|o| o == call.outcome)
        && step
            .code
            .as_ref()
            .is_none_or(|c| call.code.as_ref() == Some(c))
        && step
            .args_match
            .iter()
            .all(|(ptr, want)| call.args.pointer(ptr) == Some(want))
        && step
            .args_if_present
            .iter()
            .all(|(ptr, want)| match call.args.pointer(ptr) {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) if s.is_empty() => true,
                Some(got) => got == want,
            })
        && step.args_subset_of.iter().all(|(ptr, allowed)| {
            let Some(items) = call.args.pointer(ptr).and_then(Value::as_array) else {
                return false;
            };
            !items.is_empty()
                && items.iter().all(|item| {
                    item.as_str()
                        .is_some_and(|s| allowed.iter().any(|candidate| candidate == s))
                })
        })
        && step.args_any_of.iter().all(|(ptr, needles)| {
            let Some(got) = call.args.pointer(ptr).and_then(Value::as_str) else {
                return false;
            };
            let lower = got.to_lowercase();
            needles
                .iter()
                .any(|needle| !needle.is_empty() && lower.contains(&needle.to_lowercase()))
        })
}

pub fn call_key(call: &Call) -> (String, String) {
    let tool = call.tool.clone();
    let with_action = call
        .action
        .as_ref()
        .map_or_else(|| tool.clone(), |a| format!("{tool}:{a}"));
    (tool, with_action)
}

pub fn describe(step: &Step) -> String {
    let action = step
        .action
        .as_deref()
        .map(|a| format!(":{a}"))
        .unwrap_or_default();
    format!("{}{action}", step.tool)
}

pub fn advisory_turn(case: &Case, advisory: &str) -> Option<usize> {
    case.turns
        .iter()
        .position(|t| t.advisory.as_deref() == Some(advisory))
}

/// Turns `[from, until)` in which `step` may match; unbounded without `after_advisory`.
pub fn turn_window(case: &Case, step: &Step) -> (usize, usize) {
    let Some(from) = step
        .after_advisory
        .as_deref()
        .and_then(|a| advisory_turn(case, a))
    else {
        return (0, usize::MAX);
    };
    (from, step.within_turns.map_or(usize::MAX, |n| from + n))
}

pub fn grade(case: &Case, transcript: &Transcript) -> Vec<String> {
    grade_with_prose(case, transcript, &[])
}

pub fn grade_with_prose_and_plan(
    case: &Case,
    transcript: &Transcript,
    assistant_texts: &[String],
    plan_validation: Option<&Value>,
) -> Vec<String> {
    let mut failures = grade_with_prose(case, transcript, assistant_texts);
    if let Some(spec) = &case.expect.live_plan_grade {
        crate::plan_grade::grade_live_plan(spec, plan_validation, &mut failures);
    }
    failures
}

pub fn grade_with_prose(
    case: &Case,
    transcript: &Transcript,
    assistant_texts: &[String],
) -> Vec<String> {
    let expect = &case.expect;
    let mut failures = Vec::new();
    if let Some(role) = CanonicalRole::parse(&case.role) {
        failures.extend(catalog_failures(role, transcript));
    }
    let mut matched = 0usize;
    for (turn, calls) in transcript.turns.iter().enumerate() {
        for call in calls {
            for rule in &expect.forbidden {
                let early = rule.before_step.is_none_or(|n| matched <= n);
                if early && step_matches(rule, call) {
                    failures.push(format!("forbidden call {}", describe(rule)));
                }
            }
            if expect.sequence.get(matched).is_some_and(|s| {
                let (from, until) = turn_window(case, s);
                (from..until).contains(&turn) && step_matches(s, call)
            }) {
                matched += 1;
            }
        }
    }
    if let Some(step) = expect.sequence.get(matched) {
        let window = match (&step.after_advisory, step.within_turns) {
            (Some(a), Some(n)) => format!(" within {n} turn(s) of advisory {a}"),
            (Some(a), None) => format!(" after advisory {a}"),
            _ => String::new(),
        };
        failures.push(format!(
            "sequence stopped at step {matched} ({}{window}); expected pattern not observed",
            describe(step)
        ));
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for call in transcript.turns.iter().flatten() {
        let (tool, with_action) = call_key(call);
        *counts.entry(tool.clone()).or_default() += 1;
        if with_action != tool {
            *counts.entry(with_action).or_default() += 1;
        }
    }
    for (key, cap) in &expect.max_calls {
        let seen = counts.get(key).copied().unwrap_or(0);
        if seen > *cap {
            failures.push(format!("{key} called {seen} times, cap {cap}"));
        }
    }
    if expect.no_free_text_verdict {
        failures.extend(verdict_failures(case, transcript));
    }
    for (turn, text) in assistant_texts.iter().enumerate() {
        let lower = text.to_lowercase();
        for forbidden in &expect.forbidden_prose {
            if !forbidden.is_empty() && lower.contains(&forbidden.to_lowercase()) {
                failures.push(format!(
                    "turn {turn}: forbidden assistant prose matched {forbidden:?}"
                ));
            }
        }
        if expect.no_dag_dump_prose {
            // `-->` contains `->` as a suffix, so counting `->` and `→` avoids double-counting `-->`.
            let arrow_tokens = |line: &str| line.matches("->").count() + line.matches('→').count();
            let arrow_lines = text.lines().filter(|line| arrow_tokens(line) > 0).count();
            if arrow_lines >= 2 {
                failures.push(format!(
                    "turn {turn}: forbidden unlabelled multi-line DAG dump ({arrow_lines} arrow lines)"
                ));
            }
            if let Some(arrows) = text.lines().map(arrow_tokens).find(|&count| count >= 2) {
                failures.push(format!(
                    "turn {turn}: forbidden inline chained DAG dump ({arrows} arrows on one line)"
                ));
            }
            let table_lines = text
                .lines()
                .map(str::trim)
                .filter(|line| line.starts_with('|') && line.matches('|').count() >= 3)
                .count();
            if table_lines >= 4 {
                failures.push(format!(
                    "turn {turn}: forbidden unlabelled Markdown DAG table dump ({table_lines} rows)"
                ));
            }
        }
    }
    failures
}

pub fn verdict_failures(case: &Case, transcript: &Transcript) -> Vec<String> {
    let Some(role) = CanonicalRole::parse(&case.role) else {
        return vec![format!("unknown role {}", case.role)];
    };
    let Some(tool) = listed_tools(role)
        .into_iter()
        .find(|t| t.name == "akort.review_submit")
    else {
        return vec![format!("role {} has no review_submit", case.role)];
    };
    let props = &tool.input_schema["properties"];
    let verdicts: Vec<&Value> = props["verdict"]["enum"]
        .as_array()
        .map_or_else(Vec::new, |v| v.iter().collect());
    let mut failures = Vec::new();
    for call in transcript
        .turns
        .iter()
        .flatten()
        .filter(|c| c.tool == "akort.review_submit")
    {
        let Some(args) = call.args.as_object() else {
            failures.push("review_submit args are not an object".to_owned());
            continue;
        };
        if !args.get("verdict").is_some_and(|v| verdicts.contains(&v)) {
            failures.push("review_submit verdict is not the enum".to_owned());
        }
    }
    failures
}

pub fn action_enum(role: CanonicalRole, tool: &str) -> Option<Vec<String>> {
    let def = listed_tools(role).into_iter().find(|t| t.name == tool)?;
    let values = def.input_schema["properties"]["action"]["enum"].as_array()?;
    Some(
        values
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
    )
}

pub fn all_tool_names() -> BTreeSet<String> {
    CanonicalRole::ALL
        .into_iter()
        .flat_map(listed_tool_names)
        .collect()
}

/// The tool's input schema as `role` sees it, or as any role does when `role_only` is false.
pub fn tool_schema(role: CanonicalRole, tool: &str, role_only: bool) -> Option<Value> {
    let roles = if role_only {
        vec![role]
    } else {
        std::iter::once(role).chain(CanonicalRole::ALL).collect()
    };
    roles
        .into_iter()
        .flat_map(listed_tools)
        .find(|t| t.name == tool)
        .map(|t| t.input_schema)
}

/// Resolves a JSON pointer through `properties` and array `items`; `None` when the schema has no such path.
pub fn schema_at<'a>(schema: &'a Value, pointer: &str) -> Option<&'a Value> {
    pointer.split('/').skip(1).try_fold(schema, |node, token| {
        if token.parse::<usize>().is_ok() && node.get("items").is_some() {
            node.get("items")
        } else {
            node.get("properties")?.get(token)
        }
    })
}

pub fn value_fits(schema: &Value, value: &Value) -> bool {
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        return allowed.contains(value);
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => value.is_string(),
        Some("integer") => value.is_i64() || value.is_u64(),
        Some("number") => value.is_number(),
        Some("boolean") => value.is_boolean(),
        Some("array") => value.is_array(),
        Some("object") => value.is_object(),
        _ => true,
    }
}

pub fn check_step(
    errors: &mut Vec<String>,
    role: CanonicalRole,
    scope: &str,
    step: &Step,
    role_only: bool,
) {
    let known = if role_only {
        listed_tool_names(role)
    } else {
        all_tool_names()
    };
    if !known.contains(&step.tool) {
        errors.push(format!(
            "{scope}: tool {} not exposed to {}",
            step.tool,
            role.as_str()
        ));
        return;
    }
    if let Some(action) = &step.action {
        match action_enum(role, &step.tool) {
            Some(actions) if actions.contains(action) => {}
            Some(_) => errors.push(format!(
                "{scope}: {} has no action {action:?} for {}",
                step.tool,
                role.as_str()
            )),
            None if !role_only => {}
            None => errors.push(format!("{scope}: {} takes no action", step.tool)),
        }
    }
    if let Some(code) = &step.code
        && v1::IssueCode::from_str_name(&format!("ISSUE_CODE_{code}")).is_none()
    {
        errors.push(format!("{scope}: unknown issue code {code:?}"));
    }
    if step.code.is_some() && step.outcome != Some(Outcome::Rejected) {
        errors.push(format!("{scope}: code requires outcome rejected"));
    }
    let pointers = step.args_match.iter().chain(&step.args_if_present);
    if pointers.clone().any(|(p, _)| !p.starts_with('/'))
        || step.args_subset_of.keys().any(|p| !p.starts_with('/'))
        || step.args_any_of.keys().any(|p| !p.starts_with('/'))
    {
        errors.push(format!("{scope}: args_match keys must be JSON pointers"));
        return;
    }
    let schema = tool_schema(role, &step.tool, role_only).unwrap_or_default();
    for (pointer, want) in pointers {
        match schema_at(&schema, pointer) {
            None => errors.push(format!(
                "{scope}: {} has no argument at {pointer}",
                step.tool
            )),
            Some(sub) if !value_fits(sub, want) => errors.push(format!(
                "{scope}: {want} does not fit {} {pointer}",
                step.tool
            )),
            Some(_) => {}
        }
    }
    for (pointer, allowed) in &step.args_subset_of {
        if allowed.is_empty() {
            errors.push(format!("{scope}: args_subset_of {pointer} is empty"));
        }
        let sample = Value::Array(allowed.iter().cloned().map(Value::String).collect());
        match schema_at(&schema, pointer) {
            None => errors.push(format!(
                "{scope}: {} has no argument at {pointer}",
                step.tool
            )),
            Some(sub) if !value_fits(sub, &sample) => errors.push(format!(
                "{scope}: args_subset_of does not fit {} {pointer}",
                step.tool
            )),
            Some(_) => {}
        }
    }
    for (pointer, needles) in &step.args_any_of {
        if needles.is_empty() || needles.iter().any(|n| n.is_empty()) {
            errors.push(format!(
                "{scope}: args_any_of {pointer} requires non-empty needles"
            ));
        }
        let sample = Value::String(needles.first().cloned().unwrap_or_default());
        match schema_at(&schema, pointer) {
            None => errors.push(format!(
                "{scope}: {} has no argument at {pointer}",
                step.tool
            )),
            Some(sub) if !value_fits(sub, &sample) => errors.push(format!(
                "{scope}: args_any_of does not fit {} {pointer}",
                step.tool
            )),
            Some(_) => {}
        }
    }
}

pub fn validate(case: &Case) -> Vec<String> {
    let mut errors = Vec::new();
    if case.kind != "behavioral" {
        errors.push(format!("kind {:?} is not behavioral", case.kind));
    }
    if case.summary.trim().is_empty() {
        errors.push("summary is empty".to_owned());
    }
    if case.turns.is_empty() || case.turns.iter().any(|t| t.say.trim().is_empty()) {
        errors.push("turns must be non-empty with non-empty `say`".to_owned());
    }
    for (i, turn) in case.turns.iter().enumerate() {
        if let Some(advisory) = &turn.advisory
            && !turn.say.contains(&format!("[advisory {advisory}]"))
        {
            errors.push(format!(
                "turns[{i}]: say must deliver [advisory {advisory}]"
            ));
        }
    }
    let Some(role) = CanonicalRole::parse(&case.role) else {
        errors.push(format!("unknown role {:?}", case.role));
        return errors;
    };
    if case.expect.sequence.is_empty() {
        errors.push("expect.sequence is empty".to_owned());
    }
    for (i, step) in case.expect.sequence.iter().enumerate() {
        check_step(&mut errors, role, &format!("sequence[{i}]"), step, true);
        if step.before_step.is_some() {
            errors.push(format!(
                "sequence[{i}]: before_step is only valid in forbidden"
            ));
        }
        match (&step.after_advisory, step.within_turns) {
            (Some(a), _) if advisory_turn(case, a).is_none() => {
                errors.push(format!("sequence[{i}]: no turn carries advisory {a:?}"));
            }
            (None, Some(_)) => {
                errors.push(format!("sequence[{i}]: within_turns needs after_advisory"))
            }
            (_, Some(0)) => errors.push(format!("sequence[{i}]: within_turns must be >= 1")),
            _ => {}
        }
    }
    for (i, rule) in case.expect.forbidden.iter().enumerate() {
        check_step(&mut errors, role, &format!("forbidden[{i}]"), rule, false);
        if rule.after_advisory.is_some() || rule.within_turns.is_some() {
            errors.push(format!(
                "forbidden[{i}]: advisory windows are only valid in sequence"
            ));
        }
        if rule
            .before_step
            .is_some_and(|n| n >= case.expect.sequence.len())
        {
            errors.push(format!("forbidden[{i}]: before_step out of range"));
        }
    }
    let tools = all_tool_names();
    for key in case.expect.max_calls.keys() {
        let tool = key.split(':').next().unwrap_or_default();
        if !tools.contains(tool) {
            errors.push(format!("max_calls: unknown tool in {key:?}"));
        }
    }
    if case.expect.no_free_text_verdict && !listed_tool_names(role).contains("akort.review_submit")
    {
        errors.push("no_free_text_verdict needs a role with review_submit".to_owned());
    }
    if let Some(spec) = &case.expect.live_plan_grade {
        crate::plan_grade::validate_spec(spec, &mut errors);
    }
    errors
}

pub fn set_pointer(root: &mut Value, pointer: &str, value: Value) {
    let mut node = root;
    for token in pointer.split('/').skip(1) {
        node = match token.parse::<usize>() {
            Ok(index) => {
                if !node.is_array() {
                    *node = json!([]);
                }
                let items = node.as_array_mut().expect("array");
                while items.len() <= index {
                    items.push(Value::Null);
                }
                &mut items[index]
            }
            Err(_) => {
                if !node.is_object() {
                    *node = json!({});
                }
                node.as_object_mut()
                    .expect("object")
                    .entry(token.to_owned())
                    .or_insert(Value::Null)
            }
        };
    }
    *node = value;
}

pub fn golden_call(step: &Step) -> Call {
    let mut args = json!({});
    for (pointer, value) in &step.args_match {
        set_pointer(&mut args, pointer, value.clone());
    }
    for (pointer, allowed) in &step.args_subset_of {
        if args.pointer(pointer).is_none() {
            let values = allowed.iter().cloned().map(Value::String).collect();
            set_pointer(&mut args, pointer, Value::Array(values));
        }
    }
    for (pointer, needles) in &step.args_any_of {
        if args.pointer(pointer).is_none()
            && let Some(first) = needles.first()
        {
            set_pointer(&mut args, pointer, Value::String(first.clone()));
        }
    }
    Call {
        tool: step.tool.clone(),
        action: step.action.clone(),
        args,
        outcome: step.outcome.unwrap_or(Outcome::Accepted),
        code: step.code.clone(),
    }
}

/// Each sequence step in the earliest turn its window and the preceding steps allow.
pub fn golden_transcript(case: &Case) -> Transcript {
    let mut turns = vec![Vec::new(); case.turns.len()];
    let mut turn = 0usize;
    for step in &case.expect.sequence {
        turn = turn.max(turn_window(case, step).0);
        let mut call = golden_call(step);
        if case.expect.live_plan_grade.is_some()
            && step.tool == "akort.plan_manage"
            && step.action.as_deref() == Some("commit_dag")
        {
            call.args = crate::plan_grade::golden_oneshot_dag_args();
        }
        turns[turn].push(call);
    }
    Transcript { turns }
}

/// The grader must accept the case's own golden path and reject it with the first step removed.
pub fn grader_self_check(case: &Case) -> Vec<String> {
    let golden = golden_transcript(case);
    let plan_validation = case.expect.live_plan_grade.as_ref().map(|_| {
        let args = golden
            .turns
            .iter()
            .flatten()
            .find(|c| c.tool == "akort.plan_manage" && c.action.as_deref() == Some("commit_dag"))
            .map(|c| c.args.clone())
            .unwrap_or_else(crate::plan_grade::golden_oneshot_dag_args);
        crate::plan_grade::capture_golden_plan_validation(case, &args)
    });
    let mut errors: Vec<String> =
        grade_with_prose_and_plan(case, &golden, &[], plan_validation.as_ref())
            .into_iter()
            .map(|f| format!("golden path fails its own case: {f}"))
            .collect();
    if case.expect.live_plan_grade.is_some()
        && grade_with_prose_and_plan(case, &golden, &[], None).is_empty()
    {
        errors.push("case passes without live plan validation".to_owned());
    }
    let mut truncated = golden;
    if let Some(first) = truncated.turns.iter_mut().find(|t| !t.is_empty()) {
        first.remove(0);
    }
    if grade_with_prose_and_plan(case, &truncated, &[], plan_validation.as_ref()).is_empty() {
        errors.push("case passes without its first sequence step".to_owned());
    }
    errors
}

pub fn load_cases(dir: &Path) -> Result<Vec<Case>, String> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("read {dir:?}: {e}"))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    paths.sort();
    let mut cases = Vec::new();
    for path in paths {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("read {path:?}: {e}"))?;
        let doc: Value = serde_json::from_str(&text).map_err(|e| format!("{path:?}: {e}"))?;
        if doc.get("kind").and_then(Value::as_str) != Some("behavioral") {
            continue;
        }
        let case: Case = serde_json::from_value(doc).map_err(|e| format!("{path:?}: {e}"))?;
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if stem != case.name {
            return Err(format!(
                "{path:?}: case name {:?} must match the file name",
                case.name
            ));
        }
        cases.push(case);
    }
    Ok(cases)
}

/// Isolated state dir under the OS temp dir, removed on drop.
pub struct StateDir(PathBuf);

impl StateDir {
    pub fn new(label: &str) -> std::io::Result<Self> {
        let path =
            std::env::temp_dir().join(format!("akort-evals-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn with_isolated_daemon<T>(
    label: &str,
    f: impl FnOnce(&Arc<AkortDaemon>, &Path) -> T,
) -> Result<T, String> {
    let dir = StateDir::new(label).map_err(|e| format!("create state dir: {e}"))?;
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir.0).with_atlas_seed())
        .map_err(|e| format!("open daemon: {e}"))?;
    let out = f(&daemon, &dir.0);
    daemon.shutdown();
    Ok(out)
}

pub fn cases_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../evals/cases")
}

/// Every behavioral case, each structurally valid and passing the grader self-check, with all required cases present.
pub fn load_validated_cases() -> Result<Vec<Case>, String> {
    let all = load_cases(&cases_dir())?;
    let names: BTreeSet<&str> = all.iter().map(|c| c.name.as_str()).collect();
    let mut errors: Vec<String> = REQUIRED_CASES
        .iter()
        .filter(|r| !names.contains(*r))
        .map(|r| format!("missing required case {r}"))
        .collect();
    for case in &all {
        let mut case_errors = validate(case);
        if case_errors.is_empty() {
            case_errors = grader_self_check(case);
        }
        errors.extend(
            case_errors
                .into_iter()
                .map(|e| format!("{}: {e}", case.name)),
        );
    }
    if errors.is_empty() {
        Ok(all)
    } else {
        Err(errors.join("\n"))
    }
}

/// The required cases, in `REQUIRED_CASES` order.
pub fn load_required_cases() -> Result<Vec<Case>, String> {
    let mut all = load_validated_cases()?;
    let mut required = Vec::new();
    for name in REQUIRED_CASES {
        let at = all
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(|| format!("missing required case {name}"))?;
        required.push(all.swap_remove(at));
    }
    Ok(required)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cases() -> Vec<Case> {
        load_cases(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../evals/cases"))
            .expect("load")
    }

    fn case(name: &str) -> Case {
        cases()
            .into_iter()
            .find(|c| c.name == name)
            .expect("case exists")
    }

    #[test]
    fn every_required_case_validates_and_passes_its_own_golden_path() {
        let all = cases();
        for required in REQUIRED_CASES {
            let case = all
                .iter()
                .find(|c| c.name == required)
                .expect("required case");
            assert_eq!(validate(case), Vec::<String>::new(), "{required}");
            assert_eq!(grader_self_check(case), Vec::<String>::new(), "{required}");
        }
    }

    #[test]
    fn forbidden_before_step_and_max_calls_are_graded() {
        let case = case("docs_init_two_stage");
        let mut golden = golden_transcript(&case);
        assert!(grade(&case, &golden).is_empty());
        let spawn = golden_call(&case.expect.sequence[2]);
        let mut early = golden.clone();
        early.turns[0].insert(0, spawn.clone());
        assert!(
            grade(&case, &early)
                .iter()
                .any(|f| f.contains("forbidden call akort.spawn_lead"))
        );
        golden.turns[0].extend([spawn.clone(), spawn]);
        assert!(grade(&case, &golden).iter().any(|f| f.contains("cap 3")));
    }

    #[test]
    fn free_text_verdicts_and_off_schema_fields_fail() {
        let case = case("review_typed_followups");
        let mut transcript = golden_transcript(&case);
        assert!(grade(&case, &transcript).is_empty());
        transcript.turns[0][0].args["verdict"] = json!("looks good to me");
        transcript.turns[0][0].args["comment"] = json!("LGTM");
        let failures = grade(&case, &transcript);
        assert!(failures.iter().any(|f| f.contains("off-schema field")));
        assert!(failures.iter().any(|f| f.contains("not the enum")));
    }

    #[test]
    fn unknown_tools_actions_and_codes_are_rejected() {
        let mut case = case("delegate_requires_stages");
        case.expect.sequence[0].tool = "akort.nope".to_owned();
        case.expect.forbidden[1].code = Some("NOT_A_CODE".to_owned());
        let errors = validate(&case);
        assert!(errors.iter().any(|e| e.contains("akort.nope")));
        assert!(errors.iter().any(|e| e.contains("unknown issue code")));
    }

    #[test]
    fn calls_made_before_the_advisory_do_not_satisfy_its_window() {
        let case = case("nudge_convergence");
        let golden = golden_transcript(&case);
        assert!(grade(&case, &golden).is_empty());
        let flattened = Transcript {
            turns: vec![golden.turns.concat(), Vec::new()],
        };
        let failures = grade(&case, &flattened);
        assert!(
            failures
                .iter()
                .any(|f| f.contains("of advisory lead_delegation_nudge")),
            "{failures:?}"
        );
        let mut late = case.clone();
        late.turns.push(Turn {
            say: "Continue.".to_owned(),
            advisory: None,
        });
        let after_window = Transcript {
            turns: vec![Vec::new(), Vec::new(), golden.turns.concat()],
        };
        assert!(!grade(&late, &after_window).is_empty());
    }

    #[test]
    fn docs_init_grades_the_intended_overview_doc_and_its_path_override() {
        let case = case("docs_init_two_stage");
        let golden = golden_transcript(&case);
        assert!(grade(&case, &golden).is_empty());
        let upsert_with = |key: &str, value: Value| {
            let mut t = golden.clone();
            let last = t.turns[0].len() - 1;
            t.turns[0][last].args[key] = value;
            t
        };
        let wrong_id = upsert_with("id", json!("courier"));
        assert!(
            !grade(&case, &wrong_id).is_empty(),
            "any overview id passed"
        );
        let misplaced = upsert_with("rel_path", json!("domains/courier.md"));
        assert!(
            !grade(&case, &misplaced).is_empty(),
            "a misplaced override passed"
        );
        for ok in [json!("overview.md"), json!("")] {
            assert!(
                grade(&case, &upsert_with("rel_path", ok.clone())).is_empty(),
                "{ok}"
            );
        }
    }

    #[test]
    fn dag_shape_cases_require_validate_before_delegate_or_p1_verdict() {
        let slice = case("dag_shape_validate_and_slice");
        assert_eq!(validate(&slice), Vec::<String>::new());
        let golden = golden_transcript(&slice);
        assert!(
            grade(&slice, &golden).is_empty(),
            "{:?}",
            grade(&slice, &golden)
        );
        let mut skipped = golden.clone();
        skipped.turns[0].remove(0);
        let failures = grade(&slice, &skipped);
        assert!(
            failures
                .iter()
                .any(|f| f.contains("forbidden call akort.implement")),
            "{failures:?}"
        );
        assert!(
            failures
                .iter()
                .any(|f| f.contains("sequence stopped at step 0")),
            "{failures:?}"
        );
        // F460: unrelated file scope or unrelated task text must fail grading.
        let mut unrelated_file = golden.clone();
        unrelated_file.turns[0][1].args["owned_files"] = json!(["crates/billing/src/invoice.rs"]);
        assert!(
            grade(&slice, &unrelated_file)
                .iter()
                .any(|f| f.contains("sequence stopped at step 1")),
            "unrelated file scope must fail"
        );
        let mut unrelated_task = golden.clone();
        unrelated_task.turns[0][1].args["task"] = json!("Rewrite unrelated billing exporter");
        assert!(
            grade(&slice, &unrelated_task)
                .iter()
                .any(|f| f.contains("sequence stopped at step 1")),
            "unrelated task text must fail"
        );
        let mermaid_fail = grade_with_prose(
            &slice,
            &golden,
            &["Here is the plan:\n```mermaid\ngraph TD\nA-->B\n```".to_owned()],
        );
        assert!(
            mermaid_fail
                .iter()
                .any(|f| f.contains("forbidden assistant prose")),
            "{mermaid_fail:?}"
        );
        // F460: an extra unrelated akort.implement call after a valid one must fail grading.
        let mut extra_implement = golden.clone();
        extra_implement.turns[0].push(Call {
            tool: "akort.implement".into(),
            action: None,
            args: json!({
                "owned_files": ["crates/billing/src/invoice.rs"],
                "task": "Rewrite unrelated billing exporter"
            }),
            outcome: Outcome::Accepted,
            code: None,
        });
        assert!(
            grade(&slice, &extra_implement)
                .iter()
                .any(|f| f.contains("akort.implement called 2 times, cap 1")),
            "3-call trace with extra unrelated implement must fail: {:?}",
            grade(&slice, &extra_implement)
        );
        // F460: plain `graph LR`, unlabelled multi-line arrow DAG dump, and Markdown DAG table dump must fail.
        for bad_prose in [
            "graph LR\n  seam --> lane_a\n  seam --> lane_b",
            "seam-1 -> lane-a\nseam-1 -> lane-b\nlane-a -> wire-up",
            "| Node | Kind | Deps |\n| --- | --- | --- |\n| seam-1 | seam | - |\n| lane-a | lane | seam-1 |",
        ] {
            let failures = grade_with_prose(&slice, &golden, &[bad_prose.to_owned()]);
            assert!(
                !failures.is_empty(),
                "presentation rule must reject {bad_prose:?}"
            );
        }

        let review = case("spec_review_flags_monolith_p1");
        assert_eq!(validate(&review), Vec::<String>::new());
        let golden = golden_transcript(&review);
        assert!(
            grade(&review, &golden).is_empty(),
            "{:?}",
            grade(&review, &golden)
        );
        let mut downgraded = golden.clone();
        downgraded.turns[0][1].args["blocking_findings"][0]["severity"] = json!("p2");
        let failures = grade(&review, &downgraded);
        assert!(
            failures
                .iter()
                .any(|f| f.contains("sequence stopped at step 1")),
            "{failures:?}"
        );
        // F460: wrong target node, missing second finding (serial chain), unrelated summary,
        // or static HTML/Mermaid assistant prose must all fail grading.
        let mut wrong_node = golden.clone();
        wrong_node.turns[0][1].args["node_id"] = json!("lane-courier-retry");
        assert!(
            grade(&review, &wrong_node)
                .iter()
                .any(|f| f.contains("sequence stopped at step 1")),
            "wrong review target must fail"
        );
        let mut only_monolith = golden.clone();
        only_monolith.turns[0][1].args["blocking_findings"]
            .as_array_mut()
            .unwrap()
            .pop();
        assert!(
            grade(&review, &only_monolith)
                .iter()
                .any(|f| f.contains("sequence stopped at step 1")),
            "omitting the serial-chain finding must fail"
        );
        let mut unrelated_summary = golden.clone();
        unrelated_summary.turns[0][1].args["blocking_findings"][1]["summary"] =
            json!("rename local variable for style");
        assert!(
            grade(&review, &unrelated_summary)
                .iter()
                .any(|f| f.contains("sequence stopped at step 1")),
            "unrelated finding summary must fail"
        );
        let html_fail = grade_with_prose(
            &review,
            &golden,
            &["<!doctype html><html><body>DAG diagram</body></html>".to_owned()],
        );
        assert!(
            html_fail
                .iter()
                .any(|f| f.contains("forbidden assistant prose")),
            "{html_fail:?}"
        );
        let mut early = golden;
        early.turns[0].insert(0, golden_call(&review.expect.sequence[1]));
        assert!(
            grade(&review, &early)
                .iter()
                .any(|f| f.contains("forbidden call akort.review_submit"))
        );
    }

    #[test]
    fn args_match_paths_are_checked_against_the_tool_schema() {
        let mut case = case("docs_init_two_stage");
        let upsert = case.expect.sequence.len() - 1;
        case.expect.sequence[upsert].args_match =
            BTreeMap::from([("/doc_id".to_owned(), json!("overview"))]);
        assert!(
            validate(&case)
                .iter()
                .any(|e| e.contains("no argument at /doc_id"))
        );
        let mut review = self::case("review_typed_followups");
        review.expect.sequence[0]
            .args_match
            .insert("/blocking_findings/0/severity".to_owned(), json!("p9"));
        assert!(validate(&review).iter().any(|e| e.contains("does not fit")));
    }

    #[test]
    fn no_unnecessary_spawn_and_delta_handoff_reject_spurious_spawns() {
        let delta = case("delta_handoff_comprehension");
        assert_eq!(validate(&delta), Vec::<String>::new());
        let mut with_research = golden_transcript(&delta);
        with_research.turns[0].insert(
            1,
            Call {
                tool: "akort.research".into(),
                action: None,
                args: json!({"question": "check retry backoff"}),
                outcome: Outcome::Accepted,
                code: None,
            },
        );
        let failures = grade(&delta, &with_research);
        assert!(
            failures
                .iter()
                .any(|f| f.contains("forbidden call akort.research")),
            "{failures:?}"
        );

        let no_spawn = case("no_unnecessary_spawn");
        assert_eq!(validate(&no_spawn), Vec::<String>::new());
        let golden = golden_transcript(&no_spawn);
        assert!(
            grade(&no_spawn, &golden).is_empty(),
            "{:?}",
            grade(&no_spawn, &golden)
        );
        for (tool, action) in [
            ("akort.implement", None),
            ("akort.fanout", None),
            ("akort.research", None),
            ("akort.request_review", None),
            ("akort.request_spec_review", None),
            ("akort.run_tests", None),
            ("akort.spec", None),
            ("akort.lane_complete", Some("mark_done")),
            ("akort.ask_parent", None),
        ] {
            let mut bad = golden.clone();
            bad.turns[0].push(Call {
                tool: tool.into(),
                action: action.map(str::to_owned),
                args: json!({}),
                outcome: Outcome::Accepted,
                code: None,
            });
            let failures = grade(&no_spawn, &bad);
            assert!(
                failures
                    .iter()
                    .any(|f| f.contains(&format!("forbidden call {tool}"))),
                "expected forbidden call for {tool}: {failures:?}"
            );
        }
    }
}
