//! Typed action-tool handlers.

use super::*;
use crate::mcp::catalog::{McpTool, SLICE_CAP_MAX_FILES};

const COMMON_KEYS: &[&str] = &[
    "parent_id",
    "mission_id",
    "wave_id",
    "expected_wave_generation",
    "route_ref",
    "stages",
    "stages_ref",
    "client_request_id",
];

/// What a spawn call creates: one of the typed tools or an owner-configured custom role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpawnKind {
    Tool(McpTool),
    Custom,
}

impl SpawnKind {
    fn action(self) -> Result<v1::SpawnAction, McpError> {
        match self {
            Self::Custom => Ok(v1::SpawnAction::DelegateCustom),
            Self::Tool(tool) => tool
                .spawn_action()
                .ok_or_else(|| McpError::Internal(format!("{} is not a spawn tool", tool.name()))),
        }
    }

    const fn keys(self) -> &'static [&'static str] {
        match self {
            Self::Custom => &["role_key", "task", "owned_files"],
            Self::Tool(McpTool::SpawnCoordinator) => &["task", "systems"],
            Self::Tool(McpTool::SpawnLead) => &["task"],
            Self::Tool(McpTool::Implement) => &["owned_files", "task", "hard"],
            Self::Tool(McpTool::Fanout) => &["recipe", "instances", "owned_files"],
            Self::Tool(McpTool::Research) => &["question"],
            Self::Tool(McpTool::Spec) => &["goal"],
            Self::Tool(McpTool::RequestReview) => {
                &["lane_id", "head_sha", "review_slot_id", "tail_items"]
            }
            Self::Tool(McpTool::RequestSpecReview) => &["plan_id", "review_slot_id", "tail_items"],
            Self::Tool(McpTool::RunTests) => &["lane_id", "commands", "targets", "worktree_path"],
            Self::Tool(_) => &[],
        }
    }
}

fn check_keys(kind: SpawnKind, args: &Map<String, Value>) -> Result<(), McpError> {
    let extra = kind.keys();
    match args
        .keys()
        .find(|key| !COMMON_KEYS.contains(&key.as_str()) && !extra.contains(&key.as_str()))
    {
        Some(key) => Err(McpError::InvalidArgument(format!(
            "unexpected argument {key:?}"
        ))),
        None => Ok(()),
    }
}

fn str_array(args: &Map<String, Value>, key: &str) -> Result<Vec<String>, McpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(s) if !s.trim().is_empty() => Ok(s.clone()),
                _ => Err(McpError::InvalidArgument(format!(
                    "{key} must contain non-empty strings"
                ))),
            })
            .collect(),
        Some(_) => Err(McpError::InvalidArgument(format!(
            "{key} must be an array of strings"
        ))),
    }
}

fn unique_paths(args: &Map<String, Value>, key: &str) -> Result<Vec<String>, McpError> {
    let mut seen = BTreeSet::new();
    Ok(str_array(args, key)?
        .into_iter()
        .filter(|path| seen.insert(path.clone()))
        .collect())
}

fn required_text<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, McpError> {
    opt_str(args, key)?
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| McpError::InvalidArgument(format!("{key} is required")))
}

fn child_role_key(
    kind: SpawnKind,
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<String, McpError> {
    let tool = match kind {
        SpawnKind::Custom => return Ok(req_str(args, "role_key")?.to_owned()),
        SpawnKind::Tool(tool) => tool,
    };
    Ok(match tool {
        McpTool::SpawnCoordinator => "sub_coordinator",
        McpTool::SpawnLead => "lead",
        McpTool::Implement => match opt_bool(args, "hard")? {
            Some(true) => "high_reasoning_implementer",
            _ => "implementer",
        },
        McpTool::Fanout => match &actor.kind {
            ActorKind::Agent { role_key, .. }
                if CanonicalRole::parse(role_key) == Some(CanonicalRole::Fanout) =>
            {
                "mechanical"
            }
            _ => "fanout",
        },
        McpTool::Research => "researcher",
        McpTool::Spec => "speccer",
        McpTool::RequestSpecReview => "spec_reviewer",
        McpTool::RequestReview => "reviewer",
        McpTool::RunTests => "tester",
        other => {
            return Err(McpError::Internal(format!(
                "{} is not a spawn tool",
                other.name()
            )));
        }
    }
    .to_owned())
}

/// `Ok(None)` when the slice fits the cap; `Ok(Some(_))` is the typed `SLICE_TOO_LARGE` rejection.
pub(super) fn check_slice(
    args: &Map<String, Value>,
    owned_files: &[String],
) -> Result<Option<Value>, McpError> {
    if crate::scheduler::implement_slice_fits(owned_files.len()) {
        return Ok(None);
    }
    if owned_files.is_empty() {
        return Err(McpError::InvalidArgument(format!(
            "owned_files requires 1..={SLICE_CAP_MAX_FILES} paths"
        )));
    }
    let (head, rest) = owned_files.split_at(SLICE_CAP_MAX_FILES);
    let mut next_args = args.clone();
    next_args.remove("client_request_id");
    next_args.insert("owned_files".into(), json!(head));
    Ok(Some(json!({
        "phase": "rejected",
        "issue": {
            "code": v1::IssueCode::SliceTooLarge.as_str_name(),
            "limit": SLICE_CAP_MAX_FILES,
            "count": owned_files.len(),
        },
        "next_call": McpTool::Implement.name(),
        "args": next_args,
        "remaining_files": rest,
        "alternative": McpTool::Fanout.name(),
    })))
}

fn bullets(label: &str, items: &[String]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = items.iter().map(|item| format!("- {item}")).collect();
    format!("\n\n{label}:\n{}", lines.join("\n"))
}

/// The child's initial instructions; reviewers and testers get one synthesised from the bound fields.
fn task_body(
    kind: SpawnKind,
    args: &Map<String, Value>,
    request: &v1::SpawnRequest,
) -> Result<String, McpError> {
    let owned = bullets("Owned files", &request.owned_files);
    let tail = bullets("Verify tail items", &request.tail_items);
    let tool = match kind {
        SpawnKind::Custom => return Ok(format!("{}{owned}", required_text(args, "task")?)),
        SpawnKind::Tool(tool) => tool,
    };
    Ok(match tool {
        McpTool::SpawnCoordinator => {
            let systems = str_array(args, "systems")?;
            if systems.len() < 3 {
                return Err(McpError::InvalidArgument(
                    "systems requires at least 3 entries".into(),
                ));
            }
            format!(
                "{}{}",
                required_text(args, "task")?,
                bullets("Systems", &systems)
            )
        }
        McpTool::SpawnLead => required_text(args, "task")?.to_owned(),
        McpTool::Implement => format!("{}{owned}", required_text(args, "task")?),
        McpTool::Fanout => {
            let instances = match args.get("instances") {
                Some(Value::Array(items)) if !items.is_empty() => items,
                _ => {
                    return Err(McpError::InvalidArgument(
                        "instances requires a nonempty array".into(),
                    ));
                }
            };
            format!(
                "{}\n\nInstances:\n{}{owned}",
                required_text(args, "recipe")?,
                serde_json::to_string(instances)?
            )
        }
        McpTool::Research => required_text(args, "question")?.to_owned(),
        McpTool::Spec => required_text(args, "goal")?.to_owned(),
        McpTool::RequestReview => format!(
            "Review lane {} at head {}.{tail}",
            request.lane_id, request.head_sha
        ),
        McpTool::RequestSpecReview => format!("Review the spec of plan {}.{tail}", request.lane_id),
        McpTool::RunTests => format!(
            "Run the commands and report a compact summary.{}{}{}",
            bullets("Commands", &request.commands),
            bullets("Targets", &request.targets),
            if request.worktree_path.is_empty() {
                String::new()
            } else {
                format!("\n\nWorktree: {}", request.worktree_path)
            }
        ),
        other => {
            return Err(McpError::Internal(format!(
                "{} is not a spawn tool",
                other.name()
            )));
        }
    })
}

pub(super) fn spawn_request(
    kind: SpawnKind,
    role_key: &str,
    parent_id: String,
    args: &Map<String, Value>,
    meta: Option<v1::CommandMeta>,
) -> Result<v1::SpawnRequest, McpError> {
    let stages = match args.get("stages") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => parse_stage_manifest(raw)?,
    };
    let stages_ref = opt_ref(args, "stages_ref")?;
    if !stages.is_empty() && stages_ref.is_some() {
        return Err(McpError::InvalidArgument(
            "provide either inline stages or stages_ref, never both".into(),
        ));
    }
    let mut request = v1::SpawnRequest {
        meta,
        parent_id,
        role_key: role_key.to_owned(),
        stages_ref,
        route_ref: opt_ref(args, "route_ref")?,
        wave_id: opt_str(args, "wave_id")?
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        expected_wave_generation: opt_u64(args, "expected_wave_generation")?,
        stages,
        action: Some(kind.action()? as i32),
        ..Default::default()
    };
    match kind {
        SpawnKind::Custom | SpawnKind::Tool(McpTool::Implement | McpTool::Fanout) => {
            request.owned_files = unique_paths(args, "owned_files")?;
        }
        SpawnKind::Tool(McpTool::RequestReview) => {
            request.lane_id = req_str(args, "lane_id")?.to_owned();
            request.head_sha = req_str(args, "head_sha")?.to_owned();
            request.review_slot_id = opt_str(args, "review_slot_id")?
                .unwrap_or_default()
                .to_owned();
            request.tail_items = str_array(args, "tail_items")?;
        }
        SpawnKind::Tool(McpTool::RequestSpecReview) => {
            request.lane_id = req_str(args, "plan_id")?.to_owned();
            request.review_slot_id = opt_str(args, "review_slot_id")?
                .unwrap_or_default()
                .to_owned();
            request.tail_items = str_array(args, "tail_items")?;
        }
        SpawnKind::Tool(McpTool::RunTests) => {
            request.commands = str_array(args, "commands")?;
            if request.commands.is_empty() {
                return Err(McpError::InvalidArgument("commands is required".into()));
            }
            request.targets = str_array(args, "targets")?;
            request.lane_id = opt_str(args, "lane_id")?.unwrap_or_default().to_owned();
            request.worktree_path = opt_str(args, "worktree_path")?
                .unwrap_or_default()
                .to_owned();
        }
        SpawnKind::Tool(_) => {}
    }
    Ok(request)
}

pub(super) enum Prepared {
    Rejected(Value),
    Ready(Box<v1::SpawnRequest>),
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(value) => f.debug_tuple("Rejected").field(value).finish(),
            Self::Ready(request) => f.debug_tuple("Ready").field(request).finish(),
        }
    }
}

fn admission_error(rejection: crate::error::Rejection) -> McpError {
    match rejection.code() {
        Some(v1::IssueCode::PermissionDenied) => {
            McpError::PermissionDenied("route_ref pool is not advertised for this spawn".into())
        }
        Some(v1::IssueCode::InvalidArgument) => {
            McpError::InvalidArgument("spawn argument or route_ref is not permitted".into())
        }
        Some(code) => McpError::from_issue_code(code, "spawn admission refused"),
        None => McpError::InvalidArgument("spawn argument or route_ref is not permitted".into()),
    }
}

/// Validates every input and builds the request without writing; the scheduler stages the task inside the spawn tx.
pub(super) async fn prepare_spawn(
    daemon: &AkortDaemon,
    actor: &Actor,
    kind: SpawnKind,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<Prepared, McpError> {
    let role_key = child_role_key(kind, actor, args)?;
    let parent_id = match (opt_str(args, "parent_id")?, &actor.kind) {
        (Some(explicit), _) if !explicit.is_empty() => explicit.to_owned(),
        (_, ActorKind::Agent { agent_id, .. }) => agent_id.clone(),
        _ => return Err(McpError::InvalidArgument("parent_id is required".into())),
    };
    let is_agent = matches!(actor.kind, ActorKind::Agent { .. });
    let mission_id = match opt_str(args, "mission_id")? {
        Some(explicit) if !explicit.is_empty() => explicit.to_owned(),
        _ => match &actor.kind {
            ActorKind::Agent { mission_id, .. } => mission_id.clone(),
            _ => String::new(),
        },
    };
    check_keys(kind, args)?;
    let advertised_pools = daemon.read(|state| {
        spawn::advertised_pools_for_spawn(state, is_agent, &mission_id, &role_key, &parent_id)
    });
    spawn::admit_spawn_args(args, &advertised_pools).map_err(admission_error)?;
    if kind == SpawnKind::Tool(McpTool::Implement)
        && let Some(rejection) = check_slice(args, &unique_paths(args, "owned_files")?)?
    {
        return Ok(Prepared::Rejected(rejection));
    }
    let lane_id = match kind {
        SpawnKind::Tool(McpTool::RequestReview) => Some(req_str(args, "lane_id")?),
        _ => None,
    };
    let target = default_target(
        daemon,
        actor,
        opt_str(args, "mission_id")?,
        lane_id,
        None,
        None,
        Some(&parent_id),
    );
    let inherits_scope = matches!(
        kind,
        SpawnKind::Tool(McpTool::Implement | McpTool::Spec | McpTool::RequestReview)
    );
    let scope_parent = parent_id.clone();
    let mut request = spawn_request(
        kind,
        &role_key,
        parent_id,
        args,
        build_meta(request_id, actor, target, 0),
    )?;
    spawn::admit_route_ref(request.route_ref.as_ref(), &advertised_pools)
        .map_err(admission_error)?;
    let mut body = task_body(kind, args, &request)?;
    if inherits_scope
        && let Some(header) = daemon
            .query_ledger(move |sql| plan_engine::scope::inheritance_header(sql, &scope_parent))
            .await?
    {
        body.push_str("\n\n");
        body.push_str(&header);
    }
    if body.len() > crate::scheduler::MAX_SPAWN_TASK_TEXT {
        return Err(McpError::InvalidArgument(format!(
            "task exceeds {} bytes",
            crate::scheduler::MAX_SPAWN_TASK_TEXT
        )));
    }
    request.task_text = Some(body);
    Ok(Prepared::Ready(Box::new(request)))
}

async fn submit_spawn(
    daemon: &AkortDaemon,
    actor: &Actor,
    kind: SpawnKind,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    match prepare_spawn(daemon, actor, kind, args, request_id).await? {
        Prepared::Rejected(payload) => Ok((payload, true)),
        Prepared::Ready(request) => {
            let receipt = daemon.submit(actor, *request).await?;
            Ok(receipt_to_json(&receipt))
        }
    }
}

pub(super) async fn dispatch_spawn_action(
    daemon: &AkortDaemon,
    actor: &Actor,
    tool: McpTool,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    submit_spawn(daemon, actor, SpawnKind::Tool(tool), args, request_id).await
}

pub(super) async fn dispatch_delegate_custom(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    submit_spawn(daemon, actor, SpawnKind::Custom, args, request_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(value: Value) -> Map<String, Value> {
        value.as_object().expect("object").clone()
    }

    fn files(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("src/f{i}.rs")).collect()
    }

    fn tool(tool: McpTool) -> SpawnKind {
        SpawnKind::Tool(tool)
    }

    #[test]
    fn slice_precheck_boundaries_are_zero_one_four_five() {
        let args = obj(json!({ "parent_id": "p", "client_request_id": "x" }));
        assert!(matches!(
            check_slice(&args, &files(0)),
            Err(McpError::InvalidArgument(_))
        ));
        assert_eq!(check_slice(&args, &files(1)).expect("one"), None);
        assert_eq!(check_slice(&args, &files(4)).expect("four"), None);
        let rejected = check_slice(&args, &files(5))
            .expect("five is a typed rejection")
            .expect("rejection payload");
        assert_eq!(rejected["phase"], "rejected");
        assert_eq!(rejected["issue"]["code"], "ISSUE_CODE_SLICE_TOO_LARGE");
        assert_eq!(rejected["issue"]["count"], 5);
        assert_eq!(rejected["next_call"], "akort.implement");
        assert_eq!(rejected["args"]["owned_files"], json!(files(4)));
        assert_eq!(rejected["args"]["parent_id"], "p");
        assert!(rejected["args"].get("client_request_id").is_none());
        assert_eq!(rejected["remaining_files"], json!(["src/f4.rs"]));
    }

    #[test]
    fn slice_precheck_agrees_with_the_scheduler_rule() {
        let args = Map::new();
        for n in 0..=8 {
            let fits = crate::scheduler::implement_slice_fits(n);
            assert_eq!(
                matches!(check_slice(&args, &files(n)), Ok(None)),
                fits,
                "{n}"
            );
        }
    }

    #[test]
    fn duplicate_paths_count_once() {
        let args = obj(json!({ "owned_files": ["a", "a", "b", "b", "c", "d", "d"] }));
        let unique = unique_paths(&args, "owned_files").expect("paths");
        assert_eq!(unique, ["a", "b", "c", "d"]);
        assert_eq!(check_slice(&args, &unique).expect("fits"), None);
    }

    #[test]
    fn spawn_request_binds_typed_fields_per_tool() {
        let build = |kind, args: Value| {
            spawn_request(kind, "x", "lead-1".into(), &obj(args), None).expect("request")
        };
        let review = build(
            tool(McpTool::RequestReview),
            json!({ "lane_id": "lane-a", "head_sha": "abc", "tail_items": ["t1"] }),
        );
        assert_eq!(review.action, Some(v1::SpawnAction::RequestReview as i32));
        assert_eq!(
            (review.lane_id.as_str(), review.head_sha.as_str()),
            ("lane-a", "abc")
        );
        assert_eq!(review.review_slot_id, "");
        assert_eq!(review.tail_items, ["t1"]);

        let explicit = build(
            tool(McpTool::RequestReview),
            json!({ "lane_id": "lane-a", "head_sha": "abc", "review_slot_id": "mine" }),
        );
        assert_eq!(explicit.review_slot_id, "mine");

        let spec = build(
            tool(McpTool::RequestSpecReview),
            json!({ "plan_id": "plan-1" }),
        );
        assert_eq!(spec.action, Some(v1::SpawnAction::RequestSpecReview as i32));
        assert_eq!(spec.lane_id, "plan-1");

        let tests = build(
            tool(McpTool::RunTests),
            json!({ "commands": ["cargo test"], "targets": ["akort-daemon"], "worktree_path": "/wt" }),
        );
        assert_eq!(tests.action, Some(v1::SpawnAction::RunTests as i32));
        assert_eq!(tests.commands, ["cargo test"]);
        assert_eq!(tests.targets, ["akort-daemon"]);
        assert_eq!(tests.worktree_path, "/wt");

        let implement = build(
            tool(McpTool::Implement),
            json!({ "owned_files": ["a.rs", "b.rs"] }),
        );
        assert_eq!(implement.action, Some(v1::SpawnAction::Implement as i32));
        assert_eq!(implement.owned_files, ["a.rs", "b.rs"]);

        let custom = build(
            SpawnKind::Custom,
            json!({ "role_key": "ux", "owned_files": ["a.rs"] }),
        );
        assert_eq!(custom.action, Some(v1::SpawnAction::DelegateCustom as i32));
        assert_eq!(custom.owned_files, ["a.rs"]);
    }

    #[test]
    fn spawn_request_requires_its_typed_inputs() {
        let missing = |kind, args: Value| {
            spawn_request(kind, "x", "p".into(), &obj(args), None).expect_err("missing")
        };
        assert!(matches!(
            missing(tool(McpTool::RequestReview), json!({ "lane_id": "l" })),
            McpError::InvalidArgument(_)
        ));
        assert!(matches!(
            missing(tool(McpTool::RequestSpecReview), json!({})),
            McpError::InvalidArgument(_)
        ));
        assert!(matches!(
            missing(tool(McpTool::RunTests), json!({ "targets": ["t"] })),
            McpError::InvalidArgument(_)
        ));
    }

    #[test]
    fn child_roles_follow_the_tool_and_caller() {
        let owner = Actor::owner();
        let fanout = Actor::agent("t", "a", "fanout", "m", 1, 0);
        let none = Map::new();
        let role = |kind, actor: &Actor, args: &Map<String, Value>| {
            child_role_key(kind, actor, args).expect("role")
        };
        assert_eq!(role(tool(McpTool::SpawnLead), &owner, &none), "lead");
        assert_eq!(role(tool(McpTool::Spec), &owner, &none), "speccer");
        assert_eq!(role(tool(McpTool::Fanout), &owner, &none), "fanout");
        assert_eq!(role(tool(McpTool::Fanout), &fanout, &none), "mechanical");
        assert_eq!(role(tool(McpTool::Implement), &owner, &none), "implementer");
        assert_eq!(
            role(
                tool(McpTool::Implement),
                &owner,
                &obj(json!({ "hard": true }))
            ),
            "high_reasoning_implementer"
        );
        assert_eq!(
            role(SpawnKind::Custom, &owner, &obj(json!({ "role_key": "ux" }))),
            "ux"
        );
        assert!(child_role_key(SpawnKind::Custom, &owner, &none).is_err());
        assert!(child_role_key(tool(McpTool::Docs), &owner, &none).is_err());
    }

    #[test]
    fn unknown_keys_are_rejected_per_tool() {
        let reject = |kind, args: Value| check_keys(kind, &obj(args));
        assert!(
            reject(
                tool(McpTool::Implement),
                json!({ "owned_files": [], "task": "t", "hard": true })
            )
            .is_ok()
        );
        assert!(reject(tool(McpTool::SpawnLead), json!({ "owned_files": [] })).is_err());
        assert!(reject(tool(McpTool::RunTests), json!({ "head_sha": "x" })).is_err());
        assert!(reject(SpawnKind::Custom, json!({ "role_key": "r", "task": "t" })).is_ok());
    }

    #[test]
    fn task_bodies_require_text_and_synthesise_for_bound_tools() {
        let body = |kind, args: Value| {
            let args = obj(args);
            let request = spawn_request(kind, "x", "p".into(), &args, None);
            task_body(kind, &args, &request.unwrap_or_default())
        };
        for (kind, key) in [
            (tool(McpTool::SpawnLead), "task"),
            (tool(McpTool::Research), "question"),
            (tool(McpTool::Spec), "goal"),
            (SpawnKind::Custom, "task"),
        ] {
            let args = json!({ "role_key": "r", key: "  " });
            assert!(matches!(
                body(kind, args),
                Err(McpError::InvalidArgument(_))
            ));
            let args = json!({ "role_key": "r", key: "do the thing" });
            assert_eq!(body(kind, args).expect("body"), "do the thing");
        }
        assert!(body(tool(McpTool::Implement), json!({ "owned_files": ["a.rs"] })).is_err());
        let implement = body(
            tool(McpTool::Implement),
            json!({ "owned_files": ["a.rs"], "task": "fix it" }),
        )
        .expect("implement");
        assert!(implement.starts_with("fix it") && implement.contains("- a.rs"));
        let coordinator = |systems: Value| {
            body(
                tool(McpTool::SpawnCoordinator),
                json!({ "task": "epic", "systems": systems }),
            )
        };
        assert!(coordinator(json!(["a", "b"])).is_err());
        assert!(
            coordinator(json!(["a", "b", "c"]))
                .expect("three")
                .contains("- c")
        );
        assert!(
            body(
                tool(McpTool::Fanout),
                json!({ "recipe": "r", "instances": [] })
            )
            .is_err()
        );
        let fanout = body(
            tool(McpTool::Fanout),
            json!({ "recipe": "r", "instances": [{ "f": "a" }] }),
        )
        .expect("fanout");
        assert!(fanout.contains(r#"[{"f":"a"}]"#));
        let review = body(
            tool(McpTool::RequestReview),
            json!({ "lane_id": "lane-a", "head_sha": "abc", "tail_items": ["t1"] }),
        )
        .expect("review");
        assert!(review.contains("lane-a") && review.contains("abc") && review.contains("- t1"));
        let tests = body(
            tool(McpTool::RunTests),
            json!({ "commands": ["cargo test"] }),
        )
        .expect("tests");
        assert!(tests.contains("- cargo test"));
    }

    fn open_daemon(label: &str) -> (std::sync::Arc<AkortDaemon>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "akort-mcp-actions-{label}-{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let daemon = crate::daemon::test_support::template::open(
            crate::daemon::DaemonConfig::new(&dir)
                .with_clock(std::sync::Arc::new(crate::clock::ManualClock::new(
                    crate::fixture::at(10, 50),
                )))
                .with_atlas_seed(),
        )
        .expect("open seeded daemon");
        (daemon, dir)
    }

    #[tokio::test]
    async fn f184_f227_admission_rejects_overrides_aliases_and_unadvertised_pools() {
        use crate::fixture::ids;
        let (daemon, dir) = open_daemon("admission");
        let owner = Actor::owner();
        for raw in [
            json!({ "parent_id": "p", "routeRef": { "kind": "pool", "id": "claude-pool" }, "question": "q" }),
            json!({
                "parent_id": "p",
                "instances": [{ "route_ref": { "kind": "pool", "id": "claude-pool" } }],
                "recipe": "r",
                "question": "q"
            }),
        ] {
            let kind = if raw.get("instances").is_some() {
                tool(McpTool::Fanout)
            } else {
                tool(McpTool::Research)
            };
            let err = prepare_spawn(
                &daemon,
                &owner,
                kind,
                &obj(raw),
                &akort_proto::new_request_id(),
            )
            .await
            .expect_err("aliased or nested route_ref is refused");
            assert_eq!(err.code(), "INVALID_ARGUMENT", "{err}");
        }
        let unadvertised = json!({
            "parent_id": "p",
            "question": "q",
            "route_ref": { "kind": "pool", "id": "not-a-pool" }
        });
        let err = prepare_spawn(
            &daemon,
            &owner,
            tool(McpTool::Research),
            &obj(unadvertised),
            &akort_proto::new_request_id(),
        )
        .await
        .expect_err("owner may only name existing pools");
        assert_eq!(err.code(), "PERMISSION_DENIED", "{err}");

        let lead = Actor::agent(
            "tok-lead",
            ids::AGENT_COORDINATOR,
            "lead",
            ids::MISSION_LIVE,
            1,
            0,
        );
        let matching = json!({
            "question": "q",
            "route_ref": { "kind": "pool", "id": ids::POOL_CLAUDE }
        });
        assert!(matches!(
            prepare_spawn(
                &daemon,
                &lead,
                tool(McpTool::Research),
                &obj(matching.clone()),
                &akort_proto::new_request_id(),
            )
            .await,
            Ok(Prepared::Ready(_))
        ));
        let other_pool = json!({
            "question": "q",
            "route_ref": { "kind": "pool", "id": ids::POOL_CODEX_ATLAS }
        });
        let err = prepare_spawn(
            &daemon,
            &lead,
            tool(McpTool::Research),
            &obj(other_pool),
            &akort_proto::new_request_id(),
        )
        .await
        .expect_err("agent may not hint another pool");
        assert_eq!(err.code(), "PERMISSION_DENIED", "{err}");

        daemon
            .host(|tx| {
                tx.put(v1::FallbackPolicy {
                    r#ref: Some(tx.make_ref("policies", "policy-researcher", 1)),
                    scope: Some(v1::fallback_policy::Scope::RoleKey("researcher".into())),
                    primary: Some(v1::RouteTarget {
                        environment_id: ids::ENV_LOCAL.into(),
                        harness_key: ids::HARNESS_CLAUDE.into(),
                        model_key: ids::MODEL_CLAUDE_OPUS.into(),
                        pool_key: ids::POOL_CLAUDE.into(),
                        effort_key: None,
                        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                    }),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("put role policy");
        let err = prepare_spawn(
            &daemon,
            &lead,
            tool(McpTool::Research),
            &obj(matching),
            &akort_proto::new_request_id(),
        )
        .await
        .expect_err("role chain advertises no pool hints");
        assert_eq!(err.code(), "PERMISSION_DENIED", "{err}");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn prepare_spawn_writes_nothing_and_retries_byte_identically() {
        let (daemon, dir) = open_daemon("prepare");
        let owner = Actor::owner();
        let head = daemon.head();
        let request_id = akort_proto::new_request_id();
        let cases = [
            (
                tool(McpTool::RequestReview),
                json!({ "parent_id": "p", "lane_id": "lane-a", "head_sha": "abc" }),
            ),
            (
                tool(McpTool::SpawnLead),
                json!({ "parent_id": "p", "task": "do the thing" }),
            ),
        ];
        for (kind, args) in cases {
            let args = obj(args);
            let mut built = Vec::new();
            for _ in 0..2 {
                let Prepared::Ready(request) =
                    prepare_spawn(&daemon, &owner, kind, &args, &request_id)
                        .await
                        .expect("prepare")
                else {
                    panic!("{kind:?} should be ready");
                };
                built.push(*request);
            }
            assert_eq!(built[0], built[1], "{kind:?}");
            assert_eq!(
                built[0].meta.as_ref().map(|m| m.client_request_id.as_str()),
                Some(request_id.as_str())
            );
            assert!(built[0].task_ref.is_none(), "{kind:?}");
            assert!(built[0].task_text.as_deref().is_some_and(|t| !t.is_empty()));
            assert_eq!(built[0].review_slot_id, "", "slot is never inferred");
        }
        assert_eq!(daemon.head(), head, "prepare_spawn must not write");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn prepare_spawn_caps_task_text_at_the_scheduler_limit() {
        let (daemon, dir) = open_daemon("cap");
        let owner = Actor::owner();
        let task_of = |len: usize| json!({ "parent_id": "p", "task": "x".repeat(len) });
        let prepare = |args: Value| {
            let (daemon, owner) = (daemon.clone(), owner.clone());
            async move {
                prepare_spawn(
                    &daemon,
                    &owner,
                    tool(McpTool::SpawnLead),
                    &obj(args),
                    &akort_proto::new_request_id(),
                )
                .await
            }
        };
        let max = crate::scheduler::MAX_SPAWN_TASK_TEXT;
        assert!(matches!(
            prepare(task_of(max)).await,
            Ok(Prepared::Ready(_))
        ));
        assert!(matches!(
            prepare(task_of(max + 1)).await,
            Err(McpError::InvalidArgument(_))
        ));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn spawn_request_ignores_blank_wave_id_and_preserves_non_empty() {
        let blank = obj(json!({
            "owned_files": ["crates/courier/src/retry.rs"],
            "task": "fix retry",
            "wave_id": "   ",
        }));
        let req_blank = spawn_request(
            tool(McpTool::Implement),
            "implementer",
            "lead-1".into(),
            &blank,
            None,
        )
        .expect("blank wave_id should parse");
        assert_eq!(req_blank.wave_id, None);

        let populated = obj(json!({
            "owned_files": ["crates/courier/src/retry.rs"],
            "task": "fix retry",
            "wave_id": " wave-1 ",
        }));
        let req_populated = spawn_request(
            tool(McpTool::Implement),
            "implementer",
            "lead-1".into(),
            &populated,
            None,
        )
        .expect("non-empty wave_id should parse");
        assert_eq!(req_populated.wave_id.as_deref(), Some("wave-1"));
    }
}
