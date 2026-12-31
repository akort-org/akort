use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;

use super::roles::{agent_actor, spawn_tree};
use crate::authz::actions::ReadScope;
use crate::authz::read::authorize_read;
use crate::authz::transcript_scope::artifact_readable_by_mission;
use crate::authz::visibility::{Viewer, agent_can_see_thread};
use crate::identity::ActorKind;
use crate::state::{DaemonState, ref_id};
use crate::transcript::Transcripts;
use crate::transcript::test_support::{ledger, seed};

#[test]
fn owner_and_device_artifacts_are_readable_only_through_thread_attachments() {
    let mut state = DaemonState::default();
    for (id, mission, thread) in [
        ("agent-m1", "m1", "thread-m1"),
        ("agent-m2", "m2", "thread-m2"),
    ] {
        state.tables.agents.insert(
            id.to_owned(),
            v1::Agent {
                thread_id: thread.to_owned(),
                ..Default::default()
            },
        );
        state.internal.agents.insert(
            id.to_owned(),
            crate::state::AgentMeta {
                mission_id: mission.to_owned(),
                ..Default::default()
            },
        );
    }
    state.tables.devices.insert(
        "dev-a".to_owned(),
        v1::Device {
            r#ref: Some(v1::Ref {
                kind: "devices".into(),
                id: "dev-a".into(),
                ..Default::default()
            }),
            principal_id: "principal-a".into(),
            ..Default::default()
        },
    );
    let artifact = |id: &str, author: &str| v1::Artifact {
        r#ref: Some(v1::Ref {
            kind: "artifacts".into(),
            id: id.into(),
            ..Default::default()
        }),
        author_id: author.into(),
        ..Default::default()
    };
    let authors = [
        ("art-owner", "owner"),
        ("art-principal", "principal-a"),
        ("art-device", "dev-a"),
        ("art-unknown", "retired-agent"),
    ];
    let artifacts: Vec<_> = authors.iter().map(|(id, a)| artifact(id, a)).collect();
    for item in &artifacts {
        state
            .tables
            .artifacts
            .insert(ref_id(&item.r#ref), item.clone());
    }
    let sql = ledger();
    let readable = |state: &DaemonState, mission: &str, agent: &str, a: &v1::Artifact| {
        let transcripts = Some(Transcripts::new(&sql));
        artifact_readable_by_mission(state, transcripts, mission, agent, a)
    };

    for item in &artifacts {
        assert!(
            !readable(&state, "m1", "agent-m1", item),
            "unlinked {item:?}"
        );
    }

    let attachment = |id: &str| v1::Attachment {
        id: id.into(),
        artifact: Some(v1::Ref {
            kind: "artifacts".into(),
            id: id.into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    seed(
        &sql,
        v1::TranscriptItem {
            r#ref: Some(v1::Ref {
                kind: "transcript".into(),
                id: "tx-1".into(),
                ..Default::default()
            }),
            thread_id: "thread-m1".into(),
            attachments: authors.iter().map(|(id, _)| attachment(id)).collect(),
            ..Default::default()
        },
    );

    for item in &artifacts[..3] {
        assert!(readable(&state, "m1", "agent-m1", item), "linked {item:?}");
        assert!(
            !readable(&state, "m2", "agent-m2", item),
            "foreign {item:?}"
        );
    }
    assert!(!readable(&state, "m1", "agent-m1", &artifacts[3]));

    let mut env_artifact = artifact("art-env", "owner");
    env_artifact.r#ref.as_mut().unwrap().environment_id = "env-a".into();
    state
        .tables
        .artifacts
        .insert("art-env".to_owned(), env_artifact.clone());
    seed(
        &sql,
        v1::TranscriptItem {
            r#ref: Some(v1::Ref {
                kind: "transcript".into(),
                id: "tx-2".into(),
                ..Default::default()
            }),
            thread_id: "thread-m1".into(),
            attachments: vec![v1::Attachment {
                id: "art-env".into(),
                artifact: Some(v1::Ref {
                    kind: "artifacts".into(),
                    id: "art-env".into(),
                    environment_id: "env-b".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    assert!(
        !readable(&state, "m1", "agent-m1", &env_artifact),
        "attachment ref from another environment must not link the artifact"
    );
}

#[test]
fn imported_thread_visibility_requires_scrubbed_scope_matching_creator_and_mission() {
    let state = spawn_tree(&[]);
    let sql = ledger();
    let put_item = |id: &str, thread: &str, author: String| {
        seed(
            &sql,
            v1::TranscriptItem {
                r#ref: Some(v1::Ref {
                    kind: "transcript".into(),
                    id: id.into(),
                    ..Default::default()
                }),
                thread_id: thread.into(),
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: author,
                    text: "scrubbed text".into(),
                    ..Default::default()
                })),
                ..Default::default()
            },
        );
    };

    let scoped_author =
        crate::import_scope::encode_imported_author(&crate::import_scope::ImportedThreadScope {
            import_id: "imp-1".into(),
            creator: "principal-a".into(),
            mission_id: Some("m1".into()),
            scrubbed: true,
        });
    put_item("tx-1", "import-imp-1", scoped_author);

    // Legacy unscrubbed import row must fail closed for every caller.
    put_item("tx-legacy", "import-legacy", "import:legacy".into());

    let owner = Actor::owner();
    let creator_device = Actor::device("principal-a", "dev-a");
    let other_device = Actor::device("principal-b", "dev-b");
    let root_m1 = agent_actor("root", "root");
    let impl_m1 = agent_actor("implementer", "implementer");
    let mut root_m2 = agent_actor("root", "root");
    if let ActorKind::Agent { mission_id, .. } = &mut root_m2.kind {
        *mission_id = "m2".into();
    }

    let viewer = |actor| Viewer::canonical(actor).reading(Transcripts::new(&sql));
    assert!(agent_can_see_thread(
        &state,
        &viewer(&owner),
        "import-imp-1"
    ));
    assert!(agent_can_see_thread(
        &state,
        &viewer(&creator_device),
        "import-imp-1"
    ));
    assert!(!agent_can_see_thread(
        &state,
        &viewer(&other_device),
        "import-imp-1"
    ));
    assert!(agent_can_see_thread(
        &state,
        &viewer(&root_m1),
        "import-imp-1"
    ));
    assert!(!agent_can_see_thread(
        &state,
        &viewer(&impl_m1),
        "import-imp-1"
    ));
    assert!(!agent_can_see_thread(
        &state,
        &viewer(&root_m2),
        "import-imp-1"
    ));

    for actor in [&owner, &creator_device, &other_device, &root_m1] {
        assert!(!agent_can_see_thread(
            &state,
            &viewer(actor),
            "import-legacy"
        ));
    }
    assert_eq!(
        authorize_read(
            &state,
            &viewer(&other_device),
            &ReadScope::Thread {
                thread_id: Some("import-imp-1".into()),
            },
        )
        .unwrap_err()
        .code(),
        tonic::Code::PermissionDenied
    );
}
