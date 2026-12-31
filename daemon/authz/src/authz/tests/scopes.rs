use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;

use super::roles::{agent_actor, agent_command, authorize_spawn, spawn_tree};
use crate::authz::actions::{CommandAction, ReadScope};
use crate::authz::bearer::{parse_agent_bearer, parse_bridge_bearer};
use crate::authz::command::authorize_command_with_sql;
use crate::authz::fences::verify_agent_state_fences;
use crate::authz::read::{agent_can_see_wave_member, authorize_agent_read, authorize_read};
use crate::authz::roles::{BuiltInTool, CanonicalRole, agent_allowlist};
use crate::authz::visibility::{
    Viewer, agent_can_see_agent, agent_can_see_node, agent_can_see_search_hit,
    agent_can_see_thread, agent_can_see_watcher, contract_in_mission,
};
use crate::identity::{ActorKind, bridge_device_id};
use crate::state::DaemonState;

#[test]
fn footnote2_roles_reach_only_direct_children() {
    let state = spawn_tree(&[("grand", "tester", "implementer")]);
    for (caller, role, role_key, child, grandchild) in [
        ("lead", CanonicalRole::Lead, "lead", "implementer", "grand"),
        (
            "sub",
            CanonicalRole::SubCoordinator,
            "sub_coordinator",
            "lead",
            "implementer",
        ),
    ] {
        let control = |id: &str| {
            let target = v1::Target {
                entity_id: Some(id.to_owned()),
                ..Default::default()
            };
            agent_command(
                &state,
                None,
                (caller, role),
                &CommandAction::AgentControl {
                    queue_item_id: None,
                    allow_thread_fallback: false,
                },
                &target,
            )
        };
        let stop = |id: &str| {
            agent_command(
                &state,
                None,
                (caller, role),
                &CommandAction::StopSubtree {
                    scope_ref: Some(v1::Ref {
                        id: id.to_owned(),
                        kind: "agents".to_owned(),
                        ..Default::default()
                    }),
                },
                &v1::Target::default(),
            )
        };
        let read =
            |scope: ReadScope| authorize_agent_read(&state, None, role, None, caller, "m1", &scope);
        let subtree = |id: &str| ReadScope::Subtree {
            root_id: id.to_owned(),
        };
        let scoped = |id: &str| ReadScope::AgentScoped {
            target_agent_id: Some(id.to_owned()),
        };
        assert!(control(child).is_ok(), "{caller} control child");
        assert!(stop(child).is_ok(), "{caller} stop child");
        assert!(read(subtree(child)).is_ok(), "{caller} read child");
        assert!(read(subtree(caller)).is_ok(), "{caller} read self");
        assert!(read(scoped(child)).is_ok(), "{caller} scoped child");
        for denied in [
            control(grandchild),
            stop(grandchild),
            control(caller),
            read(subtree(grandchild)),
            read(scoped(grandchild)),
            read(ReadScope::Ancestors {
                agent_id: grandchild.to_owned(),
            }),
        ] {
            assert_eq!(denied.unwrap_err().code(), tonic::Code::PermissionDenied);
        }
        let actor = agent_actor(caller, role_key);
        assert!(agent_can_see_agent(
            &state,
            &Viewer::canonical(&actor),
            child
        ));
        assert!(!agent_can_see_agent(
            &state,
            &Viewer::canonical(&actor),
            grandchild
        ));
    }
    let root = agent_actor("root", "root");
    assert!(agent_can_see_agent(
        &state,
        &Viewer::canonical(&root),
        "grand"
    ));
    assert!(
        agent_command(
            &state,
            None,
            ("root", CanonicalRole::Root),
            &CommandAction::AgentControl {
                queue_item_id: None,
                allow_thread_fallback: false,
            },
            &v1::Target {
                entity_id: Some("grand".to_owned()),
                ..Default::default()
            },
        )
        .is_ok()
    );
}

#[test]
fn tester_placement_excludes_fanout_branches() {
    use CanonicalRole as R;
    use v1::SpawnAction as A;
    let state = spawn_tree(&[("mech", "mechanical", "fanout")]);
    let run = |caller: (&str, R), parent: &str, child: &str, action: A| {
        authorize_spawn(&state, caller, parent, child, Some(action), None)
    };
    let mech = ("mech", R::Implementer);
    let lead = ("lead", R::Lead);
    for denied in [
        run(mech, "mech", "tester", A::RunTests),
        run(lead, "mech", "tester", A::RunTests),
        run(lead, "fanout", "tester", A::RunTests),
        run(lead, "fanout", "implementer", A::Implement),
        run(lead, "fanout", "researcher", A::Research),
    ] {
        assert_eq!(denied.unwrap_err().code(), tonic::Code::PermissionDenied);
    }
    assert!(
        run(
            ("implementer", R::Implementer),
            "implementer",
            "tester",
            A::RunTests
        )
        .is_ok()
    );
    assert!(run(lead, "implementer", "tester", A::RunTests).is_ok());
    assert!(run(lead, "fanout", "mechanical", A::Fanout).is_ok());
}

#[test]
fn review_submit_is_bound_to_lane_and_head_sha() {
    let mut state = spawn_tree(&[
        ("rev", "reviewer", "lead"),
        ("spec-rev", "spec_reviewer", "lead"),
        ("unbound", "reviewer", "lead"),
    ]);
    for node in ["lane-a", "lane-b", "plan-1"] {
        state.tables.plan_nodes.insert(
            node.to_owned(),
            v1::PlanNode {
                id: node.to_owned(),
                ..Default::default()
            },
        );
        state.internal.nodes.insert(
            node.to_owned(),
            crate::state::NodeMeta {
                mission_id: "m1".to_owned(),
                ..Default::default()
            },
        );
    }
    let bind = |state: &mut DaemonState, id: &str, binding: crate::state::ReviewBinding| {
        state.internal.agents.get_mut(id).unwrap().review_binding = Some(binding);
    };
    bind(
        &mut state,
        "rev",
        crate::state::ReviewBinding {
            lane_id: "lane-a".to_owned(),
            head_sha: "sha-a".to_owned(),
            review_slot_id: "slot-a".to_owned(),
            round: 2,
            ..Default::default()
        },
    );
    bind(
        &mut state,
        "spec-rev",
        crate::state::ReviewBinding {
            plan_id: "plan-1".to_owned(),
            review_slot_id: "slot-spec".to_owned(),
            round: 1,
            ..Default::default()
        },
    );
    let submit = |caller: (&str, CanonicalRole), node: &str, sha: &str, slot: &str, round| {
        agent_command(
            &state,
            None,
            caller,
            &CommandAction::ReviewSubmit {
                reviewed_sha: sha.to_owned(),
                review_slot_id: slot.to_owned(),
                review_round: round,
                verdict: Some(v1::ReviewVerdict::default()),
            },
            &v1::Target {
                node_id: Some(node.to_owned()),
                ..Default::default()
            },
        )
    };
    let rev = ("rev", CanonicalRole::Reviewer);
    let spec = ("spec-rev", CanonicalRole::SpecReviewer);
    assert!(submit(rev, "lane-a", "sha-a", "slot-a", 2).is_ok());
    assert!(submit(spec, "plan-1", "any", "slot-spec", 1).is_ok());
    for denied in [
        submit(rev, "lane-a", "sha-a", "slot-a", 1),
        submit(rev, "lane-a", "sha-a", "slot-a", 3),
        submit(rev, "lane-b", "sha-a", "slot-a", 2),
        submit(rev, "lane-a", "sha-other", "slot-a", 2),
        submit(rev, "lane-a", "sha-a", "slot-fresh", 2),
        submit(rev, "lane-a", "sha-a", "", 2),
        submit(spec, "plan-1", "any", "slot-fresh", 1),
        submit(spec, "lane-a", "any", "slot-spec", 1),
        submit(
            ("unbound", CanonicalRole::Reviewer),
            "lane-a",
            "sha-a",
            "slot-a",
            1,
        ),
    ] {
        assert_eq!(denied.unwrap_err().code(), tonic::Code::PermissionDenied);
    }
}

#[test]
fn update_role_allowlist_narrows_command_and_read_gates() {
    let mut state = spawn_tree(&[]);
    state.tables.plan_nodes.insert(
        "lane".to_owned(),
        v1::PlanNode {
            id: "lane".to_owned(),
            owner: "implementer".to_owned(),
            ..Default::default()
        },
    );
    state.internal.nodes.insert(
        "lane".to_owned(),
        crate::state::NodeMeta {
            mission_id: "m1".to_owned(),
            ..Default::default()
        },
    );
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .unwrap();
    let lead = ("lead", CanonicalRole::Lead);
    let edit = |sql| {
        agent_command(
            &state,
            sql,
            lead,
            &CommandAction::PlanEdit { patch_ref: None },
            &v1::Target {
                node_id: Some("lane".to_owned()),
                ..Default::default()
            },
        )
    };
    assert!(edit(Some(&conn)).is_ok());
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('role.config.lead', ?1)",
        [r#"{"allowed_builtin_tools":["plan_read"]}"#],
    )
    .unwrap();
    assert_eq!(
        edit(Some(&conn)).unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    let allow = agent_allowlist(Some(&conn), &state, "lead");
    let read = |scope: &ReadScope| {
        authorize_agent_read(
            &state,
            None,
            CanonicalRole::Lead,
            allow.as_deref(),
            "lead",
            "m1",
            scope,
        )
    };
    assert!(
        read(&ReadScope::Plan {
            mission_id: None,
            node_id: Some("lane".to_owned()),
        })
        .is_ok()
    );
    assert!(
        read(&ReadScope::Subtree {
            root_id: "implementer".to_owned(),
        })
        .is_err()
    );
}

#[test]
fn update_role_allowlist_narrows_pr_watcher_and_row_visibility() {
    let state = spawn_tree(&[]);
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .unwrap();
    let denial = |caller: (&str, CanonicalRole), action: &CommandAction| {
        agent_command(&state, Some(&conn), caller, action, &v1::Target::default())
            .unwrap_err()
            .message()
            .to_owned()
    };
    let pr = CommandAction::PrMutate {
        pr_id: Some("missing".to_owned()),
        thread_id: None,
    };
    let watcher_set = CommandAction::SetWatcher {
        rule_ref: None,
        action: None,
    };
    let lead = ("lead", CanonicalRole::Lead);
    let root = ("root", CanonicalRole::Root);
    assert!(!denial(lead, &pr).contains("restricted to root or lead"));
    assert!(!denial(root, &watcher_set).contains("requires root or owner"));
    for key in ["lead", "root"] {
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)",
            [
                format!("role.config.{key}"),
                r#"{"allowed_builtin_tools":["plan_read"]}"#.to_owned(),
            ],
        )
        .unwrap();
    }
    assert!(denial(lead, &pr).contains("restricted to root or lead"));
    assert!(denial(root, &watcher_set).contains("requires root or owner"));

    let narrowed = || Some(vec!["plan_read".to_owned()]);
    let lead_actor = agent_actor("lead", "lead");
    let root_actor = agent_actor("root", "root");
    let watcher = v1::Watcher {
        root_id: "root".to_owned(),
        ..Default::default()
    };
    let full_lead = Viewer::new(&lead_actor, Some(CanonicalRole::Lead), None, None);
    let narrow_lead = Viewer::new(&lead_actor, Some(CanonicalRole::Lead), narrowed(), None);
    assert!(agent_can_see_agent(&state, &full_lead, "implementer"));
    assert!(!agent_can_see_agent(&state, &narrow_lead, "implementer"));
    assert!(agent_can_see_agent(&state, &narrow_lead, "lead"));
    let full_root = Viewer::new(&root_actor, Some(CanonicalRole::Root), None, None);
    let narrow_root = Viewer::new(&root_actor, Some(CanonicalRole::Root), narrowed(), None);
    assert!(agent_can_see_watcher(&state, &full_root, &watcher));
    assert!(!agent_can_see_watcher(&state, &narrow_root, &watcher));
    assert!(!agent_can_see_thread(
        &state,
        &narrow_root,
        "no-such-thread"
    ));
}

#[test]
fn wave_members_follow_wave_manage_and_wave_scope_not_subtree_read() {
    let mut state = spawn_tree(&[]);
    state.tables.waves.insert(
        "w-foreign".to_owned(),
        v1::Wave {
            parent_id: "other-lead".to_owned(),
            ..Default::default()
        },
    );
    let lead_actor = agent_actor("lead", "lead");
    let allow = |caps: &[&str]| Some(caps.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>());
    let viewer =
        |caps: Option<Vec<String>>| Viewer::new(&lead_actor, Some(CanonicalRole::Lead), caps, None);
    let narrowed = viewer(allow(&["wave_manage"]));
    assert!(!narrowed.has(BuiltInTool::SubtreeRead));
    for own in ["w-lead", "w-fanout"] {
        assert!(agent_can_see_wave_member(&state, &narrowed, own), "{own}");
        let scope = ReadScope::Waves {
            parent_id: None,
            wave_id: Some(own.to_owned()),
        };
        authorize_agent_read(
            &state,
            None,
            CanonicalRole::Lead,
            narrowed.allow.as_deref(),
            "lead",
            "m1",
            &scope,
        )
        .unwrap();
    }
    assert!(!agent_can_see_wave_member(&state, &narrowed, "w-foreign"));
    assert!(!agent_can_see_wave_member(&state, &narrowed, "w-missing"));
    let foreign = ReadScope::Waves {
        parent_id: None,
        wave_id: Some("w-foreign".to_owned()),
    };
    assert!(
        authorize_agent_read(
            &state,
            None,
            CanonicalRole::Lead,
            narrowed.allow.as_deref(),
            "lead",
            "m1",
            &foreign
        )
        .is_err()
    );
    let no_wave_manage = viewer(allow(&["subtree_read"]));
    assert!(!agent_can_see_wave_member(
        &state,
        &no_wave_manage,
        "w-lead"
    ));
    assert!(agent_can_see_wave_member(&state, &viewer(None), "w-lead"));
}

#[test]
fn token_without_live_pin_is_denied() {
    let mut state = spawn_tree(&[]);
    let mut lead = state.tables.agents.remove("lead").unwrap();
    lead.r#ref = Some(v1::Ref {
        id: "lead".to_owned(),
        ..Default::default()
    });
    state.tables.agents.insert("lead".to_owned(), lead);
    state
        .internal
        .missions
        .insert("m1".to_owned(), crate::state::MissionMeta::default());
    let denied = verify_agent_state_fences(
        &state,
        "lead",
        "lead",
        Some(CanonicalRole::Lead),
        "m1",
        0,
        0,
    )
    .unwrap_err();
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    assert!(denied.message().contains("no live pin"));
    state.tables.pins.insert(
        "lead".to_owned(),
        v1::Pin {
            agent_id: "lead".to_owned(),
            ..Default::default()
        },
    );
    assert!(
        verify_agent_state_fences(
            &state,
            "lead",
            "lead",
            Some(CanonicalRole::Lead),
            "m1",
            0,
            0
        )
        .is_ok()
    );
}

#[test]
fn parse_agent_bearer_validates_format() {
    assert_eq!(
        parse_agent_bearer("akort-agent:tok-1:deadbeef0123"),
        Some(("tok-1", "deadbeef0123"))
    );
    assert_eq!(parse_agent_bearer("akort-agent::deadbeef"), None);
    assert_eq!(parse_agent_bearer("akort-agent:tok-1:"), None);
    assert_eq!(parse_agent_bearer("akort-agent:tok-1:not-hex!"), None);
    assert_eq!(parse_agent_bearer("akort-agent:tok-1:aa:bb"), None);
    assert_eq!(parse_agent_bearer("other:tok-1:deadbeef"), None);
}

#[test]
fn parse_bridge_bearer_validates_format() {
    assert_eq!(
        parse_bridge_bearer("akort-bridge:tok-1:c0ffee"),
        Some(("tok-1", "c0ffee"))
    );
    for bad in [
        "akort-bridge::c0ffee",
        "akort-bridge:tok-1:",
        "akort-bridge:tok-1:aa:bb",
        "akort-bridge:tok 1:c0ffee",
        "akort-bridge:tok-1:c0 ffee",
        "akort-bridge:tok-1",
        "akort-agent:tok-1:c0ffee",
    ] {
        assert_eq!(parse_bridge_bearer(bad), None, "{bad:?}");
    }
    assert_eq!(bridge_device_id("tok-1"), "bridge:tok-1");
}

#[test]
fn bridge_actor_reaches_only_browser_bindings_and_sees_no_rows() {
    let state = DaemonState::default();
    let bridge = Actor {
        principal: "owner".into(),
        device: bridge_device_id("tok-1"),
        kind: ActorKind::Bridge {
            token_id: "tok-1".into(),
            profile_id: "default".into(),
        },
    };
    let viewer = Viewer::canonical(&bridge);
    assert!(
        authorize_read(
            &state,
            &viewer,
            &ReadScope::Browser {
                mission_id: None,
                node_id: None
            }
        )
        .is_ok()
    );
    for scope in [
        ReadScope::Plan {
            mission_id: None,
            node_id: None,
        },
        ReadScope::OwnerOnly,
        ReadScope::HostAdmin,
        ReadScope::Thread { thread_id: None },
        ReadScope::Search { mission_id: None },
        ReadScope::Contracts { mission_id: None },
    ] {
        let denied = authorize_read(&state, &viewer, &scope).expect_err("bridge read");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{scope:?}");
    }
    let target = v1::Target::default();
    assert!(
        authorize_command_with_sql(
            None,
            &state,
            &bridge,
            &CommandAction::BrowserBinding("BindTabRequest"),
            &target
        )
        .is_ok()
    );
    for action in [
        CommandAction::OwnerOnly("RevokeBridgeTokenRequest"),
        CommandAction::OwnerOrDeviceOnly("X"),
        CommandAction::StageBatch,
        CommandAction::SetPermissions,
    ] {
        let denied = authorize_command_with_sql(None, &state, &bridge, &action, &target)
            .expect_err("bridge command");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{action:?}");
    }
    assert!(!agent_can_see_node(&state, &viewer, "n1"));
    assert!(!agent_can_see_thread(&state, &viewer, "t1"));
    assert!(!agent_can_see_agent(&state, &viewer, "a1"));
    assert!(!agent_can_see_search_hit(
        &state,
        &viewer,
        &v1::SearchHit::default()
    ));
    assert!(!contract_in_mission(&viewer, &v1::Contract::default()));
    let owner = Actor::owner();
    assert!(agent_can_see_node(&state, &Viewer::canonical(&owner), "n1"));
}

#[test]
fn scope_capabilities_and_docs_project_binding_hold_for_agents() {
    let mut state = spawn_tree(&[]);
    for (mission, project) in [("m1", "p1"), ("m2", "p2")] {
        state.tables.missions.insert(
            mission.to_owned(),
            v1::Mission {
                project_id: project.to_owned(),
                ..Default::default()
            },
        );
    }
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .unwrap();
    let lead = ("lead", CanonicalRole::Lead);
    let own_ledger = v1::Target {
        entity_id: Some("lead".to_owned()),
        ..Default::default()
    };
    let update = |sql| {
        agent_command(
            &state,
            Some(sql),
            lead,
            &CommandAction::UpdateScope { criteria: vec![] },
            &own_ledger,
        )
    };
    assert!(update(&conn).is_ok());
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('role.config.lead', ?1)",
        [r#"{"allowed_builtin_tools":["docs"]}"#],
    )
    .unwrap();
    assert_eq!(
        update(&conn).unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    let allow = agent_allowlist(Some(&conn), &state, "lead");
    let read = |role, allow: Option<&[String]>, scope: &ReadScope| {
        authorize_agent_read(&state, None, role, allow, "lead", "m1", scope)
    };
    let scope_read = ReadScope::Scope {
        mission_id: None,
        agent_id: Some("lead".to_owned()),
    };
    assert!(read(CanonicalRole::Lead, None, &scope_read).is_ok());
    assert_eq!(
        read(CanonicalRole::Lead, allow.as_deref(), &scope_read)
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );

    let docs = |project: Option<&str>| ReadScope::Docs {
        mission_id: None,
        project_id: project.map(str::to_owned),
    };
    assert!(read(CanonicalRole::Implementer, None, &docs(Some("p1"))).is_ok());
    for denied in [docs(Some("p2")), docs(None)] {
        assert_eq!(
            read(CanonicalRole::Implementer, None, &denied)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
    }
    let write =
        |target: v1::Target| agent_command(&state, None, lead, &CommandAction::DocsWrite, &target);
    assert!(
        write(v1::Target {
            mission_id: Some("m1".to_owned()),
            ..Default::default()
        })
        .is_ok()
    );
    for denied in [
        v1::Target {
            project_id: Some("p2".to_owned()),
            ..Default::default()
        },
        v1::Target {
            mission_id: Some("m2".to_owned()),
            ..Default::default()
        },
        v1::Target::default(),
    ] {
        assert_eq!(
            write(denied).unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
    }
}
