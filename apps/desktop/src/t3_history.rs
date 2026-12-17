use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use akort_gpui::local_history::{
    HistoryMessage, HistoryPanelRow, HistoryPlan, HistoryPlanDecision, HistoryPlanEdge,
    HistoryPlanFinding, HistoryPlanNode, HistoryProject, HistoryRequest, HistoryResponse,
    HistorySection, HistorySource, HistoryThread, HistoryTreeThread, HistoryWorkspace,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const ERROR: &str = "The local T3 history bridge could not complete the request.";
const MAX_OUTPUT: u64 = 8 * 1024 * 1024;
const MAX_INPUT: usize = 64 * 1024;

pub struct T3History {
    bridge: PathBuf,
}

impl T3History {
    pub fn new(bridge: PathBuf) -> Self {
        Self { bridge }
    }

    async fn query(&self, request: Value) -> Result<Value, String> {
        let input = serde_json::to_vec(&request).map_err(|_| ERROR.to_owned())?;
        if input.len() > MAX_INPUT {
            return Err(ERROR.to_owned());
        }
        let mut command =
            tokio::process::Command::new(if cfg!(windows) { "node.exe" } else { "node" });
        command.env_clear();
        for name in [
            "PATH",
            "SystemRoot",
            "USERPROFILE",
            "HOME",
            "T3_HISTORY_DIR",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .arg("--disable-warning=ExperimentalWarning")
            .arg(&self.bridge)
            .arg("--stdin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let mut child = command.spawn().map_err(|_| ERROR.to_owned())?;
        let mut stdin = child.stdin.take().ok_or_else(|| ERROR.to_owned())?;
        let stdout = child.stdout.take().ok_or_else(|| ERROR.to_owned())?;
        let operation = async {
            let write = async move { stdin.write_all(&input).await };
            let read = async {
                let mut output = Vec::new();
                stdout.take(MAX_OUTPUT + 1).read_to_end(&mut output).await?;
                Ok::<_, std::io::Error>(output)
            };
            let (written, output, status) = tokio::join!(write, read, child.wait());
            written.map_err(|_| ERROR.to_owned())?;
            let output = output.map_err(|_| ERROR.to_owned())?;
            if !status.map_err(|_| ERROR.to_owned())?.success() || output.len() as u64 > MAX_OUTPUT
            {
                return Err(ERROR.to_owned());
            }
            serde_json::from_slice(&output).map_err(|_| ERROR.to_owned())
        };
        tokio::time::timeout(Duration::from_secs(10), operation)
            .await
            .map_err(|_| ERROR.to_owned())?
    }
}

fn field(row: &Value, key: &str) -> Result<String, String> {
    row.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ERROR.to_owned())
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], String> {
    value[key]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| ERROR.to_owned())
}

fn optional_field(row: &Value, key: &str) -> Option<String> {
    row[key].as_str().map(str::to_owned)
}

fn optional_field_checked(row: &Value, key: &str) -> Result<Option<String>, String> {
    match row.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        _ => Err(ERROR.to_owned()),
    }
}

fn i64_field(row: &Value, key: &str) -> Result<i64, String> {
    row.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| ERROR.to_owned())
}

fn bool_field(row: &Value, key: &str) -> Result<bool, String> {
    row.get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| ERROR.to_owned())
}

fn string_array(row: &Value, key: &str) -> Result<Vec<String>, String> {
    row.get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| ERROR.to_owned())?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| ERROR.to_owned())
        })
        .collect()
}

fn plans(value: &Value) -> Result<Vec<HistoryPlan>, String> {
    let Some(raw) = value.get("plans") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    raw.as_array()
        .ok_or_else(|| ERROR.to_owned())?
        .iter()
        .map(|plan| {
            Ok(HistoryPlan {
                id: field(plan, "id")?,
                title: field(plan, "title")?,
                state: field(plan, "state")?,
                revision: i64_field(plan, "revision")?,
                review_state: field(plan, "review_state")?,
                compacted_count: i64_field(plan, "compacted_count")?,
                truncated_nodes: bool_field(plan, "truncated_nodes")?,
                nodes: array(plan, "nodes")?
                    .iter()
                    .map(|node| {
                        Ok(HistoryPlanNode {
                            id: field(node, "id")?,
                            title: field(node, "title")?,
                            kind: field(node, "kind")?,
                            status: field(node, "status")?,
                            review_pending: bool_field(node, "review_pending")?,
                            sort_key: i64_field(node, "sort_key")?,
                            revision: i64_field(node, "revision")?,
                            thread_id: optional_field_checked(node, "thread_id")?,
                            done_via: optional_field_checked(node, "done_via")?,
                            head_sha: optional_field_checked(node, "head_sha")?,
                            owned_files: string_array(node, "owned_files")?,
                            produces: string_array(node, "produces")?,
                            consumes: string_array(node, "consumes")?,
                            spec: optional_field_checked(node, "spec")?,
                            notes: optional_field_checked(node, "notes")?,
                        })
                    })
                    .collect::<Result<_, String>>()?,
                edges: array(plan, "edges")?
                    .iter()
                    .map(|edge| {
                        Ok(HistoryPlanEdge {
                            prerequisite_id: field(edge, "prerequisite_id")?,
                            dependent_id: field(edge, "dependent_id")?,
                        })
                    })
                    .collect::<Result<_, String>>()?,
                findings: array(plan, "findings")?
                    .iter()
                    .map(|item| {
                        Ok(HistoryPlanFinding {
                            id: field(item, "id")?,
                            severity: field(item, "severity")?,
                            status: field(item, "status")?,
                            summary: field(item, "summary")?,
                            node_id: optional_field_checked(item, "node_id")?,
                            source: field(item, "source")?,
                            note: optional_field_checked(item, "note")?,
                        })
                    })
                    .collect::<Result<_, String>>()?,
                decisions: array(plan, "decisions")?
                    .iter()
                    .map(|item| {
                        Ok(HistoryPlanDecision {
                            id: field(item, "id")?,
                            node_id: field(item, "node_id")?,
                            status: field(item, "status")?,
                            question: field(item, "question")?,
                            answer: optional_field_checked(item, "answer")?,
                        })
                    })
                    .collect::<Result<_, String>>()?,
            })
        })
        .collect()
}

fn workspace(value: &Value) -> Result<HistoryResponse, String> {
    Ok(HistoryResponse::Workspace(HistoryWorkspace {
        selected_id: field(value, "selected_id")?,
        more: value["more"].as_bool().ok_or_else(|| ERROR.to_owned())?,
        plans: plans(value)?,
        threads: array(value, "threads")?
            .iter()
            .map(|row| {
                Ok(HistoryTreeThread {
                    id: field(row, "id")?,
                    title: field(row, "title")?,
                    status: field(row, "status")?,
                    parent_id: optional_field(row, "parent_id"),
                })
            })
            .collect::<Result<_, String>>()?,
        sections: array(value, "sections")?
            .iter()
            .map(|section| {
                Ok(HistorySection {
                    kind: field(section, "kind")?,
                    title: field(section, "title")?,
                    rows: array(section, "rows")?
                        .iter()
                        .map(|row| {
                            Ok(HistoryPanelRow {
                                title: field(row, "title")?,
                                detail: field(row, "detail")?,
                                thread_id: optional_field(row, "thread_id"),
                            })
                        })
                        .collect::<Result<_, String>>()?,
                })
            })
            .collect::<Result<_, String>>()?,
    }))
}

impl HistorySource for T3History {
    fn load(&self, request: HistoryRequest) -> Result<HistoryResponse, String> {
        let (query, kind, page) = match request {
            HistoryRequest::Projects => (json!({"op":"projects"}), 0, 0),
            HistoryRequest::Threads {
                project_id,
                status,
                offset,
            } => (
                json!({"op":"list", "project":project_id, "status":status, "offset":offset}),
                1,
                200,
            ),
            HistoryRequest::Messages { thread_id, offset } => (
                json!({"op":"messages", "id":thread_id, "offset":offset}),
                2,
                20,
            ),
            HistoryRequest::Workspace { thread_id, offset } => (
                json!({"op":"workspace", "id":thread_id, "offset":offset}),
                3,
                0,
            ),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| ERROR.to_owned())?;
        let value = rt.block_on(self.query(query))?;
        if kind == 3 {
            return workspace(&value);
        }
        let rows = value.as_array().ok_or_else(|| ERROR.to_owned())?;
        match kind {
            0 => Ok(HistoryResponse::Projects(
                rows.iter()
                    .map(|r| {
                        Ok(HistoryProject {
                            id: field(r, "id")?,
                            title: field(r, "title")?,
                        })
                    })
                    .collect::<Result<_, String>>()?,
            )),
            1 => Ok(HistoryResponse::Threads {
                rows: rows
                    .iter()
                    .take(page)
                    .map(|r| {
                        Ok(HistoryThread {
                            id: field(r, "id")?,
                            title: field(r, "title")?,
                        })
                    })
                    .collect::<Result<_, String>>()?,
                more: rows.len() > page,
            }),
            _ => Ok(HistoryResponse::Messages {
                rows: rows
                    .iter()
                    .take(page)
                    .map(|r| {
                        Ok(HistoryMessage {
                            role: field(r, "role")?,
                            text: r
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                        })
                    })
                    .collect::<Result<_, String>>()?,
                more: rows.len() > page,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Value {
        json!({"selected_id":"thread-a","threads":[],"sections":[],"more":false})
    }

    #[test]
    fn parses_multiple_plans_and_all_plan_details() {
        let mut value = base();
        value["plans"] = json!([
            {"id":"dag-a","title":"Plan A","state":"active","revision":3,"review_state":"clear","compacted_count":1,"truncated_nodes":false,
             "nodes":[{"id":"node-a","title":"Lane","kind":"lane","status":"running","review_pending":true,"sort_key":2,"revision":4,"thread_id":"thread-b","done_via":null,"head_sha":"abcdef","owned_files":["src/a.rs"],"produces":["artifact"],"consumes":["input"],"spec":"spec text","notes":"notes text"}],
             "edges":[{"prerequisite_id":"node-a","dependent_id":"node-b"}],
             "findings":[{"id":"finding-a","severity":"high","status":"open","summary":"Summary","node_id":"node-a","source":"review","note":"Finding note"}],
             "decisions":[{"id":"decision-a","node_id":"node-a","status":"pending","question":"Question?","answer":"Answer"}]},
            {"id":"dag-b","title":"Plan B","state":"done","revision":1,"review_state":"approved","compacted_count":0,"truncated_nodes":false,"nodes":[],"edges":[],"findings":[],"decisions":[]}
        ]);
        let HistoryResponse::Workspace(workspace) = workspace(&value).unwrap() else {
            panic!()
        };
        assert_eq!(workspace.plans.len(), 2);
        let node = &workspace.plans[0].nodes[0];
        assert_eq!(node.owned_files, ["src/a.rs"]);
        assert_eq!(node.produces, ["artifact"]);
        assert_eq!(node.consumes, ["input"]);
        assert_eq!(node.spec.as_deref(), Some("spec text"));
        assert_eq!(node.notes.as_deref(), Some("notes text"));
        assert_eq!(workspace.plans[0].edges.len(), 1);
        assert_eq!(workspace.plans[0].findings.len(), 1);
        assert_eq!(workspace.plans[0].decisions.len(), 1);
    }

    #[test]
    fn missing_plans_defaults_to_empty() {
        let HistoryResponse::Workspace(workspace) = workspace(&base()).unwrap() else {
            panic!()
        };
        assert!(workspace.plans.is_empty());
    }

    #[test]
    fn malformed_plans_field_is_rejected() {
        let mut value = base();
        value["plans"] = json!("invalid");
        assert_eq!(workspace(&value), Err(ERROR.to_owned()));
    }
}
