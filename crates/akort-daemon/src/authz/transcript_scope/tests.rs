use akort_proto::v1::transcript_item::Body;
use rusqlite::Connection;

use super::*;
use crate::authz::{
    CanonicalRole, CommandAction, ReadScope, agent_can_see_artifact, agent_can_see_thread,
    authorize_command_with_sql, authorize_read,
};
use crate::daemon::Actor;
use crate::import::encode_imported_author;
use crate::state::{AgentMeta, MissionMeta};
use crate::transcript::test_support::seed;

const THREAD: &str = "import-i";

fn sql() -> Connection {
    Connection::open_in_memory().expect("open")
}

fn reference(kind: &str, id: &str) -> v1::Ref {
    v1::Ref {
        kind: kind.into(),
        id: id.into(),
        ..Default::default()
    }
}

fn author(creator: &str, scrubbed: bool) -> String {
    encode_imported_author(&ImportedThreadScope {
        import_id: "i".into(),
        creator: creator.into(),
        mission_id: Some("m1".into()),
        scrubbed,
    })
}

fn text(author_id: String) -> Option<Body> {
    Some(Body::Text(v1::TextSegment {
        author_id,
        ..Default::default()
    }))
}

fn item(id: &str, thread_id: &str, body: Option<Body>) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: Some(reference("transcript", id)),
        thread_id: thread_id.into(),
        body,
        ..Default::default()
    }
}

/// One live root per mission, each on `thread-<mission>`, plus `items`.
fn state(sql: &Connection, items: impl IntoIterator<Item = v1::TranscriptItem>) -> DaemonState {
    let mut state = DaemonState::default();
    for mission in ["m1", "m2"] {
        let id = format!("root-{mission}");
        state.tables.agents.insert(
            id.clone(),
            v1::Agent {
                thread_id: format!("thread-{mission}"),
                role_key: "root".into(),
                ..Default::default()
            },
        );
        let meta = AgentMeta {
            mission_id: mission.into(),
            ..Default::default()
        };
        state.internal.agents.insert(id.clone(), meta);
        let pin = v1::Pin {
            agent_id: id.clone(),
            generation: 1,
            ..Default::default()
        };
        state.tables.pins.insert(id, pin);
        let meta = MissionMeta {
            owner_epoch: 1,
            ..Default::default()
        };
        state.internal.missions.insert(mission.into(), meta);
    }
    for item in items {
        seed(&mut state, sql, item);
    }
    state
}

fn root(mission: &str) -> Actor {
    Actor::agent("tok", format!("root-{mission}"), "root", mission, 1, 1)
}

fn viewer<'a>(actor: &'a Actor, transcripts: Option<Transcripts<'a>>) -> Viewer<'a> {
    let role = matches!(actor.kind, ActorKind::Agent { .. }).then_some(CanonicalRole::Root);
    Viewer::new(actor, role, None, transcripts)
}

/// Whether row filters, the requested scope and the event gate each show the imported thread.
fn shown(
    state: &DaemonState,
    actor: &Actor,
    transcripts: Option<Transcripts<'_>>,
) -> (bool, bool, bool) {
    let scope = ReadScope::Thread {
        thread_id: Some(THREAD.into()),
    };
    let event = item("event", THREAD, text(author("a", true)));
    (
        agent_can_see_thread(state, &viewer(actor, transcripts), THREAD),
        authorize_read(state, &viewer(actor, transcripts), &scope).is_ok(),
        imported_transcript_item_visible_to(&viewer(actor, transcripts), &event),
    )
}

fn audience() -> [Actor; 3] {
    [Actor::owner(), Actor::device("a", "dev-a"), root("m1")]
}

#[test]
fn an_agreeing_import_is_shown_to_its_owner_creator_and_mission_only() {
    let sql = sql();
    let state = state(
        &sql,
        [
            item("1", THREAD, text(author("a", true))),
            item("2", THREAD, text(author("a", true))),
        ],
    );
    let reader = Some(Transcripts::new(&state, &sql));
    for actor in audience() {
        assert_eq!(
            shown(&state, &actor, reader),
            (true, true, true),
            "{actor:?}"
        );
    }
    for actor in [Actor::device("b", "dev-b"), root("m2")] {
        assert_eq!(
            shown(&state, &actor, reader),
            (false, false, false),
            "{actor:?}"
        );
    }
}

#[test]
fn conflicting_unscrubbed_non_text_and_empty_imports_stay_hidden() {
    let marker = Some(Body::Marker(v1::MarkerNotice::default()));
    for (why, bad) in [
        ("conflicting", text(author("b", true))),
        ("unscrubbed", text(author("a", false))),
        ("malformed", text("import:i".into())),
        ("non-text", marker),
        ("bodyless", None),
    ] {
        let sql = sql();
        let state = state(
            &sql,
            [
                item("1", THREAD, text(author("a", true))),
                item("2", THREAD, bad),
            ],
        );
        let reader = Some(Transcripts::new(&state, &sql));
        for actor in audience() {
            let owner = actor.kind == ActorKind::Owner;
            assert_eq!(
                shown(&state, &actor, reader),
                (false, owner, false),
                "{why} {actor:?}"
            );
        }
    }
    let sql = sql();
    let state = state(&sql, []);
    let reader = Some(Transcripts::new(&state, &sql));
    for actor in audience() {
        let owner = actor.kind == ActorKind::Owner;
        assert_eq!(
            shown(&state, &actor, reader),
            (false, owner, true),
            "a removed import's event still carries its own scope: {actor:?}"
        );
    }
}

#[test]
fn a_missing_or_failing_reader_hides_every_import_and_is_not_remembered() {
    let sql = sql();
    let state = state(&sql, [item("1", THREAD, text(author("a", true)))]);
    for reader in [None, Some(Transcripts::failing(&state, &sql))] {
        for actor in audience() {
            let owner = actor.kind == ActorKind::Owner;
            assert_eq!(
                shown(&state, &actor, reader),
                (false, owner, false),
                "{actor:?}"
            );
        }
    }
    let owner = Actor::owner();
    let mut recovering = viewer(&owner, Some(Transcripts::failing(&state, &sql)));
    assert!(!agent_can_see_thread(&state, &recovering, THREAD));
    recovering.transcripts = Some(Transcripts::new(&state, &sql));
    assert!(agent_can_see_thread(&state, &recovering, THREAD));
}

fn artifact(author_id: &str) -> v1::Artifact {
    v1::Artifact {
        r#ref: Some(reference("artifacts", "art")),
        author_id: author_id.into(),
        ..Default::default()
    }
}

/// `item` on `thread_id` linking the artifact as an attachment.
fn link(id: &str, thread_id: &str) -> v1::TranscriptItem {
    v1::TranscriptItem {
        attachments: vec![v1::Attachment {
            id: "upload".into(),
            artifact: Some(reference("artifacts", "art")),
            ..Default::default()
        }],
        ..item(id, thread_id, None)
    }
}

#[test]
fn an_unattributed_artifact_needs_links_from_exactly_one_mission() {
    for (threads, readers) in [
        (vec![], vec![]),
        (vec!["thread-m1"], vec!["m1"]),
        (vec!["thread-m1", "thread-m1"], vec!["m1"]),
        (vec!["thread-m1", "thread-m2"], vec![]),
        (vec!["thread-gone"], vec![]),
        (vec!["thread-gone", "thread-m1"], vec!["m1"]),
    ] {
        let rows = threads.iter().enumerate();
        let sql = sql();
        let mut state = state(&sql, rows.map(|(n, thread)| link(&n.to_string(), thread)));
        for author in ["", "owner", "host"] {
            let artifact = artifact(author);
            state
                .tables
                .artifacts
                .insert("art".into(), artifact.clone());
            for mission in ["m1", "m2"] {
                let actor = root(mission);
                let viewer = viewer(&actor, Some(Transcripts::new(&state, &sql)));
                assert_eq!(
                    agent_can_see_artifact(&state, &viewer, &artifact),
                    readers.contains(&mission),
                    "{threads:?} by {author:?} for {mission}"
                );
            }
        }
    }
}

#[test]
fn an_unreadable_transcript_denies_a_linked_artifact_but_not_an_authored_one() {
    let sql = sql();
    let mut state = state(&sql, [link("1", "thread-m1")]);
    state
        .tables
        .artifacts
        .insert("art".into(), artifact("owner"));
    let actor = root("m1");
    let scope = ReadScope::Artifacts {
        artifact_id: Some("art".into()),
        mission_id: None,
    };
    let decide = |reader: Option<Transcripts<'_>>, artifact: &v1::Artifact| {
        agent_can_see_artifact(&state, &viewer(&actor, reader), artifact)
    };
    let live = Some(Transcripts::new(&state, &sql));
    assert!(decide(live, &artifact("owner")));
    assert!(authorize_read(&state, &viewer(&actor, live), &scope).is_ok());
    for reader in [None, Some(Transcripts::failing(&state, &sql))] {
        assert!(!decide(reader, &artifact("owner")));
        assert!(authorize_read(&state, &viewer(&actor, reader), &scope).is_err());
        assert!(decide(reader, &artifact("root-m1")), "no transcript needed");
    }
}

#[test]
fn a_command_without_a_ledger_cannot_prove_an_artifact_link() {
    let mut conn = sql();
    crate::storage::migrate_through(&mut conn, i64::MAX).expect("migrate");
    let mut state = state(&conn, [link("1", "thread-m1")]);
    state
        .tables
        .artifacts
        .insert("art".into(), artifact("owner"));
    let agent = state.tables.agents.get_mut("root-m1").expect("agent");
    agent.role_key = "lead".into();
    let actor = Actor::agent("tok", "root-m1", "lead", "m1", 1, 1);
    let action = CommandAction::AskParent {
        context_ref: Some(reference("artifacts", "art")),
    };
    let target = v1::Target::default();
    let ask = |sql| authorize_command_with_sql(sql, &state, &actor, &action, &target);
    ask(Some(&conn)).expect("the ledger proves the link");
    let denied = ask(None).expect_err("no ledger");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    assert_eq!(
        denied.message(),
        "referenced artifact is outside caller mission scope"
    );
}
