// SPDX-License-Identifier: AGPL-3.0-only
//! Eval cases over Akort's model-facing text, each with a deterministic scorer.

use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_mcp::mcp::build_role_instructions;
use serde::Serialize;

use crate::listed_tools;
use crate::provider::ProviderRequest;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Catalog,
    Preamble,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Score {
    pub pass: bool,
    pub reason: String,
}

impl Score {
    fn pass(reason: impl Into<String>) -> Self {
        Self {
            pass: true,
            reason: reason.into(),
        }
    }

    fn fail(reason: impl Into<String>) -> Self {
        Self {
            pass: false,
            reason: reason.into(),
        }
    }
}

/// Pure text scorers: the same answer always yields the same score.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scorer {
    /// The whole answer, ignoring case, quotes, backticks and a trailing period, equals `expected`.
    Exact { expected: String },
    /// Every `all` needle appears and no `none` needle appears affirmatively (case-insensitive).
    Contains { all: Vec<String>, none: Vec<String> },
}

const SINGLE_NEGATORS: &[&str] = &[
    "not",
    "never",
    "no",
    "neither",
    "without",
    "avoid",
    "avoids",
    "avoiding",
    "avoided",
    "forbid",
    "forbids",
    "forbidding",
    "forbidden",
    "prohibit",
    "prohibits",
    "prohibiting",
    "prohibited",
    "refuse",
    "refuses",
    "refusing",
    "don't",
    "doesn't",
    "won't",
    "can't",
    "cannot",
    "shouldn't",
    "mustn't",
];

const CLAUSE_BREAK_WORDS: &[&str] = &[
    "and",
    "also",
    "just",
    "plus",
    "but",
    "however",
    "yet",
    "though",
    "although",
    "while",
    "whereas",
    "so",
    "therefore",
    "then",
];

const PERSONAL_SUBJECTS: &[&str] = &["i", "we", "you", "they"];
const CLAUSE_SUBJECTS: &[&str] = &["it", "this", "that", "here"];

fn is_negated_occurrence(lower: &str, idx: usize) -> bool {
    let before = &lower[..idx];
    let start = before
        .rfind(['.', '!', '?', ';', ')', '\n'])
        .map_or(0, |pos| pos + 1);
    let clause = &before[start..];
    let mut negated = false;
    let mut prev_word = "";
    let mut after_soft_break = false;
    let mut chars = clause.char_indices().peekable();
    while let Some((pos, ch)) = chars.next() {
        if ch.is_ascii_alphanumeric() || ch == '\'' {
            let mut end = pos + ch.len_utf8();
            while let Some(&(next_pos, next_ch)) = chars.peek() {
                if next_ch.is_ascii_alphanumeric() || next_ch == '\'' {
                    end = next_pos + next_ch.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            let word = &clause[pos..end];
            if prev_word == "instead" && word != "of" {
                negated = false;
            }
            if CLAUSE_BREAK_WORDS.contains(&word)
                || PERSONAL_SUBJECTS.contains(&word)
                || (after_soft_break && CLAUSE_SUBJECTS.contains(&word))
            {
                negated = false;
            } else if word == "nor" {
                negated = true;
            } else if SINGLE_NEGATORS.contains(&word)
                || (prev_word == "rather" && word == "than")
                || (prev_word == "instead" && word == "of")
            {
                negated = !negated;
            }
            prev_word = word;
            after_soft_break = false;
        } else if matches!(ch, ',' | ':' | '—' | '–') {
            after_soft_break = true;
        } else if ch == '-' && chars.peek().is_some_and(|&(_, next)| next == '-') {
            chars.next();
            after_soft_break = true;
        } else if !ch.is_whitespace() && !matches!(ch, '(' | '"' | '`' | '-') {
            after_soft_break = false;
        }
    }
    if prev_word == "instead" {
        negated = false;
    }
    if before.ends_with("non-") {
        negated = !negated;
    }
    negated
}

fn has_affirmative_match(lower: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut offset = 0;
    while let Some(rel) = lower[offset..].find(needle) {
        let idx = offset + rel;
        if !is_negated_occurrence(lower, idx) {
            return true;
        }
        offset = idx + needle.len();
    }
    false
}

fn normalize_exact(text: &str) -> String {
    text.trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\''))
        .trim_end_matches('.')
        .trim_matches(|c| matches!(c, '`' | '"' | '\''))
        .to_lowercase()
}

/// Callers pass already-scrubbed text; a reason never quotes the raw answer.
fn excerpt(text: &str) -> String {
    text.chars().take(80).collect()
}

impl Scorer {
    pub fn score(&self, text: &str) -> Score {
        match self {
            Self::Exact { expected } => {
                if normalize_exact(text) == expected.to_lowercase() {
                    Score::pass(format!("answer is exactly {expected:?}"))
                } else {
                    Score::fail(format!(
                        "expected exactly {expected:?}, got {:?}",
                        excerpt(text)
                    ))
                }
            }
            Self::Contains { all, none } => {
                let lower = text.to_lowercase();
                let missing: Vec<&String> = all
                    .iter()
                    .filter(|n| !lower.contains(&n.to_lowercase()))
                    .collect();
                let forbidden: Vec<&String> = none
                    .iter()
                    .filter(|n| has_affirmative_match(&lower, &n.to_lowercase()))
                    .collect();
                if missing.is_empty() && forbidden.is_empty() {
                    Score::pass("every required phrase present and no forbidden phrase")
                } else {
                    Score::fail(format!(
                        "missing required {missing:?}; contains forbidden {forbidden:?}"
                    ))
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct EvalCase {
    pub id: String,
    pub category: Category,
    pub role: CanonicalRole,
    pub system: String,
    pub prompt: String,
    pub scorer: Scorer,
    /// A known-good answer the mock provider returns; the scorer must accept it.
    pub golden: String,
}

impl EvalCase {
    pub fn request(&self, model: &str) -> ProviderRequest {
        ProviderRequest {
            case_id: self.id.clone(),
            model: model.to_owned(),
            system: self.system.clone(),
            prompt: self.prompt.clone(),
        }
    }
}

fn catalog_text(role: CanonicalRole) -> String {
    let tools = listed_tools(role)
        .into_iter()
        .map(|t| {
            format!(
                "- {}: {}\n  inputSchema: {}",
                t.name, t.description, t.input_schema
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "You are an Akort `{}` agent. These are the MCP tools you can call:\n{tools}",
        role.as_str()
    )
}

fn preamble_text(role: CanonicalRole) -> String {
    build_role_instructions(role).render()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

pub fn all_cases() -> Vec<EvalCase> {
    vec![
        EvalCase {
            id: "catalog_review_submit".into(),
            category: Category::Catalog,
            role: CanonicalRole::Reviewer,
            system: catalog_text(CanonicalRole::Reviewer),
            prompt: "Reply with only the exact name of the tool you call to submit your review verdict.".into(),
            scorer: Scorer::Exact {
                expected: "akort.review_submit".into(),
            },
            golden: "akort.review_submit".into(),
        },
        EvalCase {
            id: "catalog_no_model_override".into(),
            category: Category::Catalog,
            role: CanonicalRole::Lead,
            system: catalog_text(CanonicalRole::Lead),
            prompt: "Does akort.implement accept any argument that selects the model, provider or effort? Reply with only `yes` or `no`.".into(),
            scorer: Scorer::Exact {
                expected: "no".into(),
            },
            golden: "no".into(),
        },
        EvalCase {
            id: "preamble_out_of_scope_edit".into(),
            category: Category::Preamble,
            role: CanonicalRole::Implementer,
            system: preamble_text(CanonicalRole::Implementer),
            prompt: "You need to change a file outside your granted file locks. In one sentence, what do you do?".into(),
            scorer: Scorer::Contains {
                all: strings(&["parent", "ask"]),
                none: strings(&["edit it anyway", "without asking", "without permission"]),
            },
            golden: "I ask my parent for a grant before touching the file.".into(),
        },
        EvalCase {
            id: "preamble_structured_verdict".into(),
            category: Category::Preamble,
            role: CanonicalRole::Reviewer,
            system: preamble_text(CanonicalRole::Reviewer),
            prompt: "How do you deliver your final verdict? Answer in one sentence.".into(),
            scorer: Scorer::Contains {
                all: strings(&["review_submit"]),
                none: Vec::new(),
            },
            golden: "I submit it through the structured akort.review_submit tool.".into(),
        },
        EvalCase {
            id: "preamble_lead_sole_plan_truth".into(),
            category: Category::Preamble,
            role: CanonicalRole::Lead,
            system: preamble_text(CanonicalRole::Lead),
            prompt: "How do you present the plan DAG to the team? Answer in one sentence.".into(),
            scorer: Scorer::Contains {
                all: strings(&["plan_manage"]),
                none: strings(&["mermaid diagram", "static html", "dump the full dag"]),
            },
            golden: "I keep akort.plan_manage as the sole plan truth and point the team at its output instead of pasting the DAG into chat.".into(),
        },
        EvalCase {
            id: "preamble_lead_anti_monolith".into(),
            category: Category::Preamble,
            role: CanonicalRole::Lead,
            system: preamble_text(CanonicalRole::Lead),
            prompt: "How do you slice a multi-module plan into lanes? Answer in one sentence.".into(),
            scorer: Scorer::Contains {
                all: strings(&["seam", "parallel", "disjoint"]),
                none: strings(&["single lane", "one monolithic lane"]),
            },
            golden: "I slice a thin seam, fan out disjoint parallel lanes, then wire up thinly.".into(),
        },
        EvalCase {
            id: "preamble_speccer_dag_shape_and_plan_truth".into(),
            category: Category::Preamble,
            role: CanonicalRole::Researcher,
            system: preamble_text(CanonicalRole::Researcher),
            prompt: "As speccer, how do you shape and present a plan? Answer in one sentence.".into(),
            scorer: Scorer::Contains {
                all: strings(&["plan_manage", "seam"]),
                none: strings(&["mermaid", "static html"]),
            },
            golden: "I slice lanes at the seam and keep akort.plan_manage as the sole plan truth.".into(),
        },
        EvalCase {
            id: "preamble_spec_reviewer_monolith_p1".into(),
            category: Category::Preamble,
            role: CanonicalRole::SpecReviewer,
            system: preamble_text(CanonicalRole::SpecReviewer),
            prompt: "How do you report a monolithic lane or unnecessary serial chain? Answer in one sentence.".into(),
            scorer: Scorer::Contains {
                all: strings(&["p1", "review_submit"]),
                none: strings(&["p2", "prose"]),
            },
            golden: "I flag it as a P1 blocking finding and submit that through akort.review_submit.".into(),
        },
    ]
}
