// SPDX-License-Identifier: AGPL-3.0-only
//! Runs cases through a provider and builds the machine-readable report.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::behavioral::{BehavioralResult, REQUIRED_CASES};
use crate::cases::{Category, EvalCase};
use crate::provider::{Evidence, Provider, served_model_matches};
use crate::red_first::RedFirstResult;
pub use crate::redact::Redactor;

pub const SCHEMA_VERSION: u32 = 2;
const EXCERPT_CHARS: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Live,
    Replay,
    Mock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pass,
    Fail,
    Error,
    /// The case could not run at all (no driver); never a pass.
    Unavailable,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaseResult {
    pub case_id: String,
    pub category: Category,
    pub role: String,
    pub model: String,
    pub status: Status,
    pub reason: String,
    pub response_excerpt: String,
    pub evidence: Option<Evidence>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Summary {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub errors: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub cert: Option<String>,
    pub mode: Mode,
    pub provider: String,
    pub generated_at: u64,
    pub summary: Summary,
    pub results: Vec<CaseResult>,
    pub behavioral: Vec<BehavioralResult>,
    pub red_first: Vec<RedFirstResult>,
}

pub fn run_cases(
    provider: &dyn Provider,
    cases: &[EvalCase],
    models: &[String],
    mode: Mode,
    redactor: &Redactor,
    generated_at: u64,
) -> Report {
    let mut results = Vec::new();
    for case in cases {
        for model in models {
            let (status, reason, excerpt, evidence) = match provider.complete(&case.request(model))
            {
                Ok(completion) => {
                    let clean = redactor.scrub(&completion.text);
                    let score = case.scorer.score(&clean);
                    let e = &completion.evidence;
                    let (status, reason) =
                        if !served_model_matches(&e.executed_model, &e.provider_model_id) {
                            (Status::Fail, served_mismatch(e))
                        } else if score.pass {
                            (Status::Pass, score.reason)
                        } else {
                            (Status::Fail, score.reason)
                        };
                    let excerpt: String = clean.chars().take(EXCERPT_CHARS).collect();
                    (status, reason, excerpt, Some(completion.evidence))
                }
                Err(e) => (Status::Error, e.to_string(), String::new(), None),
            };
            results.push(CaseResult {
                case_id: case.id.clone(),
                category: case.category,
                role: case.role.as_str().to_owned(),
                model: model.clone(),
                status,
                reason: redactor.scrub(&reason),
                response_excerpt: redactor.scrub(&excerpt),
                evidence,
            });
        }
    }
    Report::new(mode, provider.name(), generated_at, results)
}

fn served_mismatch(e: &Evidence) -> String {
    format!(
        "provider served {:?} but {:?} was requested",
        e.provider_model_id, e.executed_model
    )
}

fn scrub_value(value: &mut Value, redactor: &Redactor) {
    match value {
        Value::String(s) => *s = redactor.scrub(s),
        Value::Array(items) => items.iter_mut().for_each(|v| scrub_value(v, redactor)),
        Value::Object(map) => {
            *map = std::mem::take(map)
                .into_iter()
                .map(|(key, mut v)| {
                    scrub_value(&mut v, redactor);
                    (redactor.scrub(&key), v)
                })
                .collect();
        }
        _ => {}
    }
}

fn digest_is_valid(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Report {
    pub fn new(mode: Mode, provider: &str, generated_at: u64, results: Vec<CaseResult>) -> Self {
        let count = |s: Status| results.iter().filter(|r| r.status == s).count();
        Self {
            schema_version: SCHEMA_VERSION,
            cert: None,
            mode,
            provider: provider.to_owned(),
            generated_at,
            summary: Summary {
                total: results.len(),
                passed: count(Status::Pass),
                failed: count(Status::Fail),
                errors: count(Status::Error),
            },
            results,
            behavioral: Vec::new(),
            red_first: Vec::new(),
        }
    }

    /// The only serialisation path: every string is scrubbed on the way out.
    pub fn to_json(&self, redactor: &Redactor) -> Value {
        let mut doc = serde_json::to_value(self).expect("report serialises");
        scrub_value(&mut doc, redactor);
        doc
    }

    pub fn write(&self, path: &Path, redactor: &Redactor) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let body =
            serde_json::to_string_pretty(&self.to_json(redactor)).map_err(std::io::Error::other)?;
        std::fs::write(path, format!("{body}\n"))
    }

    /// Why this report cannot back `v1-cert`; empty means it can.
    pub fn cert_gaps(&self) -> Vec<String> {
        let mut gaps = Vec::new();
        if self.mode != Mode::Live {
            gaps.push(format!(
                "mode is {:?}, only a live run certifies",
                self.mode
            ));
        }
        if self.results.is_empty() {
            gaps.push("no prose results".to_owned());
        }
        for r in &self.results {
            let who = format!("{}/{}", r.case_id, r.model);
            if r.status != Status::Pass {
                gaps.push(format!("{who}: {:?}: {}", r.status, r.reason));
            }
            match &r.evidence {
                Some(e) => gaps.extend(evidence_gaps(&who, e)),
                None => gaps.push(format!("{who}: no provider evidence")),
            }
        }
        gaps.extend(self.behavioral_gaps());
        gaps.extend(self.red_first_gaps());
        gaps
    }

    fn red_first_gaps(&self) -> Vec<String> {
        if self.red_first.is_empty() {
            return vec!["red-first sandbox run did not run".to_owned()];
        }
        let mut gaps = Vec::new();
        let models: BTreeSet<&str> = self
            .results
            .iter()
            .map(|r| r.model.as_str())
            .chain(self.behavioral.iter().map(|r| r.model.as_str()))
            .collect();
        for model in models {
            if !self.red_first.iter().any(|r| r.model == model) {
                gaps.push(format!("red-first/{model}: missing result"));
            }
        }
        for r in &self.red_first {
            let who = format!("red-first/{}", r.model);
            if r.status != Status::Pass {
                gaps.push(format!("{who}: {:?}: {}", r.status, r.reason));
            }
            if r.events.is_empty() {
                gaps.push(format!("{who}: no tool trace"));
            }
            match &r.evidence {
                Some(e) => gaps.extend(evidence_gaps(&who, e)),
                None => gaps.push(format!("{who}: no provider evidence")),
            }
        }
        gaps
    }

    fn behavioral_gaps(&self) -> Vec<String> {
        if self.behavioral.is_empty() {
            return vec!["behavioral MCP suite did not run".to_owned()];
        }
        let mut gaps = Vec::new();
        let models: BTreeSet<&str> = self
            .results
            .iter()
            .map(|r| r.model.as_str())
            .chain(self.behavioral.iter().map(|r| r.model.as_str()))
            .collect();
        for model in &models {
            for required in REQUIRED_CASES {
                if !self
                    .behavioral
                    .iter()
                    .any(|r| r.case_id == required && r.model == *model)
                {
                    gaps.push(format!("behavioral {required}/{model}: missing result"));
                }
            }
        }
        for r in &self.behavioral {
            let who = format!("behavioral {}/{}", r.case_id, r.model);
            match r.status {
                Status::Pass => {}
                Status::Unavailable => gaps.push(format!("{who}: unavailable: {}", r.reason)),
                other => gaps.push(format!("{who}: {other:?}: {}", r.reason)),
            }
            if r.transcript.turns.iter().all(Vec::is_empty) {
                gaps.push(format!("{who}: no MCP trace"));
            }
            match &r.evidence {
                Some(e) => gaps.extend(evidence_gaps(&who, e)),
                None => gaps.push(format!("{who}: no provider evidence")),
            }
        }
        gaps
    }
}

fn evidence_gaps(who: &str, e: &Evidence) -> Vec<String> {
    let mut gaps = Vec::new();
    for (name, empty) in [
        ("executed_model", e.executed_model.is_empty()),
        ("provider_model_id", e.provider_model_id.is_empty()),
        ("latency_ms", e.latency_ms == 0),
        ("input_tokens", e.input_tokens == 0),
        ("output_tokens", e.output_tokens == 0),
        ("transcript_digest", !digest_is_valid(&e.transcript_digest)),
    ] {
        if empty {
            gaps.push(format!("{who}: evidence {name} is missing"));
        }
    }
    if !e.executed_model.is_empty()
        && !e.provider_model_id.is_empty()
        && !served_model_matches(&e.executed_model, &e.provider_model_id)
    {
        gaps.push(format!("{who}: {}", served_mismatch(e)));
    }
    gaps
}
