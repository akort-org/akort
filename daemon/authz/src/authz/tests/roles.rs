use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;
use tonic::Status;

use crate::authz::actions::{CommandAction, ReadScope};
use crate::authz::command::{AgentCall, authorize_agent_command};
use crate::authz::read::authorize_agent_read;
use crate::authz::roles::{BuiltInTool, CanonicalRole, capability_allowed, role_allowlist};
use crate::authz::scope::spawn_children;
use crate::authz::visibility::{Viewer, agent_can_see_agent};
use crate::identity::{ActorKind, agent_device_id};
use crate::state::DaemonState;

#[test]
fn capability_allowed_intersects_role_and_allowlist() {
    let allow = vec!["plan_read".to_owned()];
    let lead = CanonicalRole::Lead;
    assert!(capability_allowed(
        lead,
        Some(&allow),
        BuiltInTool::PlanRead
    ));
    assert!(!capability_allowed(
        lead,
        Some(&allow),
        BuiltInTool::PlanEdit
    ));
    let prefixed = vec!["akort.plan_read".to_owned()];
    assert!(capability_allowed(
        lead,
        Some(&prefixed),
        BuiltInTool::PlanRead
    ));
    for role in CanonicalRole::ALL {
        for cap in BuiltInTool::ALL {
            assert_eq!(capability_allowed(role, None, cap), role.has_tool(cap));
        }
    }
}

#[test]
fn capability_allowed_never_widens_beyond_role() {
    let lacking = CanonicalRole::ALL
        .into_iter()
        .flat_map(|role| BuiltInTool::ALL.into_iter().map(move |cap| (role, cap)))
        .find(|&(role, cap)| !role.has_tool(cap))
        .expect("some role lacks some capability");
    let allow = vec![lacking.1.name().to_owned()];
    assert!(!capability_allowed(lacking.0, Some(&allow), lacking.1));
}

#[test]
fn role_allowlist_reads_config_row() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .unwrap();
    assert_eq!(role_allowlist(&conn, "lead"), None);
    let put = |key: &str, value: &str| {
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)",
            [key, value],
        )
        .unwrap();
    };
    put(
        "role.config.lead",
        r#"{"allowed_builtin_tools":["plan_read"]}"#,
    );
    put("role.config.tester", r#"{"label":"x"}"#);
    put("role.config.bad", "not json");
    assert_eq!(
        role_allowlist(&conn, "lead"),
        Some(vec!["plan_read".to_owned()])
    );
    assert_eq!(role_allowlist(&conn, "tester"), None);
    assert_eq!(role_allowlist(&conn, "bad"), Some(Vec::new()));
}

#[test]
fn canonical_role_parse_covers_all_roles_and_aliases() {
    for role in CanonicalRole::ALL {
        assert_eq!(CanonicalRole::parse(role.as_str()), Some(role));
        assert_eq!(
            role.allowed_tools(),
            crate::mcp::catalog::role_capabilities(role)
        );
    }
    for (alias, role) in [
        ("coordinator", CanonicalRole::Root),
        ("worker", CanonicalRole::Implementer),
        ("mechanical", CanonicalRole::Implementer),
        ("speccer", CanonicalRole::Researcher),
    ] {
        assert_eq!(CanonicalRole::parse(alias), Some(role), "{alias}");
    }
    assert_eq!(CanonicalRole::parse("unknown"), None);
    assert!(CanonicalRole::SubCoordinator.is_subtree_coordinator());
    assert!(!CanonicalRole::SubCoordinator.is_leaf_worker());
}

#[test]
fn sub_coordinator_is_confined_to_its_own_subtree() {
    let mut state = DaemonState::default();
    for (id, parent) in [
        ("root", None),
        ("sub", Some("root")),
        ("sub-lead", Some("sub")),
        ("sibling-lead", Some("root")),
    ] {
        state.tables.agents.insert(
            id.to_owned(),
            v1::Agent {
                parent_id: parent.map(str::to_owned),
                ..Default::default()
            },
        );
        state.internal.agents.insert(
            id.to_owned(),
            crate::state::AgentMeta {
                mission_id: "m1".to_owned(),
                ..Default::default()
            },
        );
    }
    let role = CanonicalRole::SubCoordinator;
    let read = |root_id: &str| {
        authorize_agent_read(
            &state,
            None,
            role,
            None,
            "sub",
            "m1",
            &ReadScope::Subtree {
                root_id: root_id.to_owned(),
            },
        )
    };
    assert!(read("sub-lead").is_ok());
    let denied = read("sibling-lead").unwrap_err();
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);

    let actor = Actor {
        kind: ActorKind::Agent {
            token_id: "t".into(),
            agent_id: "sub".into(),
            role_key: "sub_coordinator".into(),
            mission_id: "m1".into(),
            owner_epoch: 0,
            pin_generation: 0,
        },
        ..Actor::default()
    };
    assert!(agent_can_see_agent(
        &state,
        &Viewer::canonical(&actor),
        "sub-lead"
    ));
    assert!(!agent_can_see_agent(
        &state,
        &Viewer::canonical(&actor),
        "sibling-lead"
    ));
}

const CHILD_KEYS: [&str; 16] = [
    "custom_role",
    "root",
    "coordinator",
    "sub_coordinator",
    "lead",
    "speccer",
    "implementer",
    "worker",
    "mechanical",
    "high_reasoning_implementer",
    "fanout",
    "researcher",
    "reviewer",
    "spec_reviewer",
    "tester",
    "watcher",
];

pub(super) fn spawn_tree(extra: &[(&str, &str, &str)]) -> DaemonState {
    let mut state = DaemonState::default();
    let base = [
        ("root", "root", ""),
        ("sub", "sub_coordinator", "root"),
        ("lead", "lead", "sub"),
        ("fanout", "fanout", "lead"),
        ("implementer", "implementer", "lead"),
        ("hri", "high_reasoning_implementer", "lead"),
        ("other-lead", "lead", "root"),
    ];
    for &(id, role_key, parent) in base.iter().chain(extra) {
        state.tables.agents.insert(
            id.to_owned(),
            v1::Agent {
                role_key: role_key.to_owned(),
                parent_id: (!parent.is_empty()).then(|| parent.to_owned()),
                ..Default::default()
            },
        );
        state.internal.agents.insert(
            id.to_owned(),
            crate::state::AgentMeta {
                mission_id: "m1".to_owned(),
                ..Default::default()
            },
        );
    }
    for (wave_id, parent) in [("w-fanout", "fanout"), ("w-lead", "lead")] {
        state.tables.waves.insert(
            wave_id.to_owned(),
            v1::Wave {
                parent_id: parent.to_owned(),
                ..Default::default()
            },
        );
    }
    state
}

pub(super) fn authorize_spawn(
    state: &DaemonState,
    caller: (&str, CanonicalRole),
    parent_id: &str,
    child: &str,
    action: Option<v1::SpawnAction>,
    wave_id: Option<&str>,
) -> Result<(), Status> {
    authorize_agent_command(&AgentCall {
        sql: None,
        state,
        role: caller.1,
        agent_id: caller.0,
        mission_id: "m1",
        actor_principal: "",
        actor_device: &agent_device_id(caller.0),
        action: &CommandAction::Spawn {
            parent_id: parent_id.to_owned(),
            child_role_key: child.to_owned(),
            wave_id: wave_id.map(str::to_owned),
            action: action.map(|a| a as i32),
            task_ref: None,
        },
        target: &v1::Target::default(),
        replay: None,
    })
}

fn caller_id(role: CanonicalRole) -> &'static str {
    match role {
        CanonicalRole::Root => "root",
        CanonicalRole::SubCoordinator => "sub",
        CanonicalRole::Lead => "lead",
        CanonicalRole::Fanout => "fanout",
        CanonicalRole::Implementer => "implementer",
        CanonicalRole::HighReasoningImplementer => "hri",
        _ => "leaf",
    }
}

#[test]
fn spawn_matrix_allows_exactly_the_doc07_pairs() {
    use CanonicalRole as R;
    use v1::SpawnAction as A;
    let allowed: &[(R, A, &str)] = &[
        (R::Root, A::SpawnCoordinator, "sub_coordinator"),
        (R::Root, A::SpawnLead, "lead"),
        (R::Root, A::Research, "researcher"),
        (R::Root, A::Spec, "speccer"),
        (R::Root, A::RequestSpecReview, "spec_reviewer"),
        (R::SubCoordinator, A::SpawnLead, "lead"),
        (R::SubCoordinator, A::Research, "researcher"),
        (R::SubCoordinator, A::Spec, "speccer"),
        (R::SubCoordinator, A::RequestSpecReview, "spec_reviewer"),
        (R::Lead, A::Implement, "implementer"),
        (R::Lead, A::Implement, "high_reasoning_implementer"),
        (R::Lead, A::Fanout, "fanout"),
        (R::Lead, A::Fanout, "mechanical"),
        (R::Lead, A::Research, "researcher"),
        (R::Lead, A::Spec, "speccer"),
        (R::Lead, A::RequestSpecReview, "spec_reviewer"),
        (R::Lead, A::RequestReview, "reviewer"),
        (R::Lead, A::RunTests, "tester"),
        (R::Implementer, A::RunTests, "tester"),
        (R::HighReasoningImplementer, A::RunTests, "tester"),
        (R::Fanout, A::Fanout, "mechanical"),
        (R::Root, A::DelegateCustom, "custom_role"),
        (R::SubCoordinator, A::DelegateCustom, "custom_role"),
        (R::Lead, A::DelegateCustom, "custom_role"),
    ];
    let state = spawn_tree(&[("leaf", "researcher", "lead")]);
    let mut seen = 0;
    for caller in CanonicalRole::ALL {
        for raw in 0..=9 {
            let action = A::try_from(raw).expect("spawn action");
            for child in CHILD_KEYS {
                let expected = allowed.contains(&(caller, action, child));
                seen += usize::from(expected);
                if action != A::DelegateCustom {
                    assert_eq!(
                        spawn_children(caller, action).contains(&child),
                        expected,
                        "matrix {caller:?} {action:?} {child}"
                    );
                }
                let canonical_via_custom = action == A::DelegateCustom
                    && matches!(caller, R::Root | R::SubCoordinator | R::Lead)
                    && CanonicalRole::parse(child).is_some();
                let id = caller_id(caller);
                let wave = (caller == R::Fanout).then_some("w-fanout");
                let result = authorize_spawn(&state, (id, caller), id, child, Some(action), wave);
                match result {
                    Ok(()) => assert!(expected, "allowed {caller:?} {action:?} {child}"),
                    Err(status) => {
                        assert!(
                            !expected,
                            "denied {caller:?} {action:?} {child}: {status:?}"
                        );
                        let code = if canonical_via_custom {
                            tonic::Code::InvalidArgument
                        } else {
                            tonic::Code::PermissionDenied
                        };
                        assert_eq!(status.code(), code, "{caller:?} {action:?} {child}");
                    }
                }
            }
        }
    }
    assert_eq!(seen, allowed.len());
}

#[test]
fn spawn_requires_a_typed_action() {
    let state = spawn_tree(&[]);
    let root = ("root", CanonicalRole::Root);
    let denied = authorize_spawn(&state, root, "root", "lead", None, None).unwrap_err();
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    assert!(
        authorize_spawn(
            &state,
            root,
            "root",
            "lead",
            Some(v1::SpawnAction::SpawnLead),
            None
        )
        .is_ok()
    );
}

#[test]
fn spawn_enforces_subtree_and_zero_nesting() {
    use CanonicalRole as R;
    use v1::SpawnAction as A;
    let state = spawn_tree(&[("tester", "tester", "implementer")]);
    let denied = |caller: (&str, R), parent: &str, child: &str, action: A, wave: Option<&str>| {
        let status = authorize_spawn(&state, caller, parent, child, Some(action), wave)
            .expect_err(&format!("{caller:?} -> {parent}/{child}"));
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
    };
    let root = ("root", R::Root);
    let lead = ("lead", R::Lead);
    denied(root, "sub", "sub_coordinator", A::SpawnCoordinator, None);
    denied(root, "lead", "lead", A::SpawnLead, None);
    denied(root, "fanout", "lead", A::SpawnLead, None);
    denied(
        ("sub", R::SubCoordinator),
        "lead",
        "lead",
        A::SpawnLead,
        None,
    );
    denied(
        ("sub", R::SubCoordinator),
        "other-lead",
        "researcher",
        A::Research,
        None,
    );
    denied(lead, "fanout", "fanout", A::Fanout, None);
    denied(lead, "implementer", "implementer", A::Implement, None);
    denied(lead, "other-lead", "implementer", A::Implement, None);
    denied(
        ("implementer", R::Implementer),
        "lead",
        "tester",
        A::RunTests,
        None,
    );
    denied(
        ("implementer", R::Implementer),
        "hri",
        "tester",
        A::RunTests,
        None,
    );
    denied(("tester", R::Tester), "tester", "tester", A::RunTests, None);
    denied(
        ("fanout", R::Fanout),
        "fanout",
        "mechanical",
        A::Fanout,
        None,
    );
    denied(
        ("fanout", R::Fanout),
        "fanout",
        "mechanical",
        A::Fanout,
        Some("w-lead"),
    );
    denied(
        ("fanout", R::Fanout),
        "lead",
        "mechanical",
        A::Fanout,
        Some("w-fanout"),
    );

    let allowed = |caller: (&str, R), parent: &str, child: &str, action: A| {
        authorize_spawn(&state, caller, parent, child, Some(action), None)
            .unwrap_or_else(|status| panic!("{caller:?} -> {parent}/{child}: {status:?}"));
    };
    allowed(root, "sub", "lead", A::SpawnLead);
    allowed(root, "lead", "researcher", A::Research);
    allowed(lead, "fanout", "mechanical", A::Fanout);
    allowed(lead, "implementer", "tester", A::RunTests);
    allowed(
        ("hri", R::HighReasoningImplementer),
        "hri",
        "tester",
        A::RunTests,
    );
    allowed(
        ("sub", R::SubCoordinator),
        "lead",
        "custom_role",
        A::DelegateCustom,
    );
    denied(lead, "other-lead", "custom_role", A::DelegateCustom, None);
    denied(root, "implementer", "custom_role", A::DelegateCustom, None);
    denied(
        ("fanout", R::Fanout),
        "fanout",
        "custom_role",
        A::DelegateCustom,
        Some("w-fanout"),
    );
}

pub(super) fn agent_command(
    state: &DaemonState,
    sql: Option<&rusqlite::Connection>,
    caller: (&str, CanonicalRole),
    action: &CommandAction,
    target: &v1::Target,
) -> Result<(), Status> {
    authorize_agent_command(&AgentCall {
        sql,
        state,
        role: caller.1,
        agent_id: caller.0,
        mission_id: "m1",
        actor_principal: "",
        actor_device: &agent_device_id(caller.0),
        action,
        target,
        replay: None,
    })
}

pub(super) fn agent_actor(agent_id: &str, role_key: &str) -> Actor {
    Actor {
        kind: ActorKind::Agent {
            token_id: "t".into(),
            agent_id: agent_id.into(),
            role_key: role_key.into(),
            mission_id: "m1".into(),
            owner_epoch: 0,
            pin_generation: 0,
        },
        ..Actor::default()
    }
}
