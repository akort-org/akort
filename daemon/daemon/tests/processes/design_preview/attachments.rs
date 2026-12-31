use akort_daemon_kernel::import_scope::{ImportedThreadScope, encode_imported_author};
use akort_daemon_runtime::fixture::ids;
use akort_proto::MAX_RAW_DESIGN_BYTES;
use akort_proto::v1;
use akort_proto::v1::render_design_preview_request::Source;
use akort_proto::v1::transcript_item::Body;
use akort_rpc::v1::artifact_service_server::ArtifactService;
use tonic::Code;

use super::support::*;
use crate::common::{local, owner_request};

const OTHER_AGENT: &str = "agent-ai-root";
const OTHER_MISSION: &str = ids::MISSION_IMPORT;

/// One design file as a message lists it.
async fn upload(env: &Env, name: &str, bytes: Vec<u8>) -> v1::Attachment {
    let byte_size = bytes.len() as u64;
    let request = v1::UploadArtifactRequest {
        target: Some(local()),
        media_type: "application/octet-stream".into(),
        filename: name.into(),
        data: bytes,
        ..Default::default()
    };
    let stored = env
        .svc
        .upload_artifact(owner_request(&env.daemon, request))
        .await
        .expect("upload")
        .into_inner();
    let artifact = stored.artifact_ref.expect("artifact ref");
    v1::Attachment {
        id: artifact.id.clone(),
        media_type: "application/octet-stream".into(),
        byte_size,
        sha256: stored.sha256,
        name: name.into(),
        artifact: Some(artifact),
        ..Default::default()
    }
}

async fn post(env: &Env, item_id: &str, thread_id: &str, author: &str, listed: &v1::Attachment) {
    let (id, thread_id, author_id, listed) = (
        item_id.to_owned(),
        thread_id.to_owned(),
        author.to_owned(),
        listed.clone(),
    );
    env.daemon
        .host(move |tx| {
            let ordinal = tx.transcripts().max_ordinal(&thread_id).expect("ordinal") + 1;
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &id, 1)),
                thread_id,
                ordinal,
                body: Some(Body::Text(v1::TextSegment {
                    author_id,
                    text: "Here is the design".into(),
                    ..Default::default()
                })),
                attachments: vec![listed],
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("post");
}

fn thread_of(env: &Env, agent_id: &str) -> String {
    env.daemon.read(|state| {
        let agent = state.get::<v1::Agent>(agent_id).expect("seeded agent");
        agent.thread_id.clone()
    })
}

fn preview_of(
    item_id: &str,
    mission_id: Option<&str>,
    listed: &v1::Attachment,
) -> v1::RenderDesignPreviewRequest {
    v1::RenderDesignPreviewRequest {
        target: Some(v1::Target {
            mission_id: mission_id.map(str::to_owned),
            ..local()
        }),
        source: Some(Source::Attachment(v1::DesignAttachmentSource {
            item_id: item_id.into(),
            artifact_id: listed.id.clone(),
            sha256: listed.sha256.clone(),
        })),
        ..Default::default()
    }
}

fn artifact_ids(env: &Env) -> Vec<String> {
    env.daemon
        .read(|state| state.rows::<v1::Artifact>().keys().cloned().collect())
}

async fn refused(env: &Env, request: v1::RenderDesignPreviewRequest, code: Code, what: &str) {
    let before = artifact_ids(env);
    let status = env.preview(request).await.expect_err(what);
    assert_eq!(status.code(), code, "{what}: {status}");
    assert_eq!(artifact_ids(env), before, "{what} wrote a row");
}

async fn assert_hidden(env: &Env, agent: &Agent, drawn: &v1::RenderDesignPreviewResponse) {
    for (id, sha256) in [
        (&drawn.png_artifact_id, &drawn.png_sha256),
        (&drawn.bundle_artifact_id, &drawn.content_sha256),
    ] {
        let denied = agent.fetch(env, id, sha256).await;
        let denied = denied.expect_err("a preview of the owner alone");
        assert_eq!(denied.code(), Code::PermissionDenied, "{denied}");
    }
}

#[tokio::test]
async fn every_format_renders_from_a_message_in_any_case() {
    let env = Env::new("preview-attached");
    for (index, (name, bytes, entry)) in [
        ("home.akd", board("#3b82f6").into_bytes(), "attachment.akd"),
        (
            "Home.AkDesign",
            board("#ef4444").into_bytes(),
            "attachment.akdesign",
        ),
        ("Hero.FIG", BOARD_FIG.to_vec(), "attachment.fig"),
    ]
    .into_iter()
    .enumerate()
    {
        let listed = upload(&env, name, bytes).await;
        let item = format!("attached-{index}");
        post(&env, &item, ids::THREAD_COORDINATOR, "owner", &listed).await;
        let drawn = env
            .picture(preview_of(&item, Some(ids::MISSION_LIVE), &listed))
            .await;
        assert_eq!(drawn.title, name);
        env.fetch_png(&drawn).await;
        assert_eq!(bundle_paths(&env.fetch_bundle(&drawn).await), [entry]);
    }
}

#[tokio::test]
async fn sizes_and_texts_that_cannot_work_are_refused_by_name() {
    let env = Env::new("preview-attached-limits");
    let mut fig = vec![0; MAX_RAW_DESIGN_BYTES];
    let largest = upload(&env, "largest.fig", fig.clone()).await;
    post(&env, "largest", ids::THREAD_COORDINATOR, "owner", &largest).await;
    let answer = env
        .preview(preview_of("largest", Some(ids::MISSION_LIVE), &largest))
        .await
        .expect("a file of the largest size is bundled");
    assert_ne!(answer.content_sha256, "", "{answer:?}");

    fig.push(0);
    for (name, bytes, reason) in [
        ("larger.fig", fig, "larger.fig"),
        ("long.akd", vec![b' '; 512 * 1024 + 1], "long.akd"),
        ("binary.akd", vec![0xff, 0xfe], "not UTF-8"),
        ("notes.txt", b"hello".to_vec(), "notes.txt"),
        (
            "themed.akd",
            themed_board().into_bytes(),
            "This design uses other files. Open it from the project instead.",
        ),
    ] {
        let listed = upload(&env, name, bytes).await;
        post(&env, name, ids::THREAD_COORDINATOR, "owner", &listed).await;
        let status = env
            .preview(preview_of(name, Some(ids::MISSION_LIVE), &listed))
            .await
            .expect_err(name);
        assert!(status.message().contains(reason), "{name}: {status}");
    }
}

#[tokio::test]
async fn only_the_person_who_asked_reads_the_preview() {
    let env = Env::new("preview-attached-private");
    let own = Agent::mint(&env, ids::AGENT_EVENTS, ids::MISSION_LIVE).await;
    let other = Agent::mint(&env, OTHER_AGENT, OTHER_MISSION).await;
    let listed = upload(&env, "home.akd", board("#3b82f6").into_bytes()).await;
    post(&env, "shared", ids::THREAD_COORDINATOR, "owner", &listed).await;
    let request = || preview_of("shared", Some(ids::MISSION_LIVE), &listed);

    for mission_id in [Some(OTHER_MISSION), None] {
        let foreign = preview_of("shared", mission_id, &listed);
        refused(&env, foreign, Code::PermissionDenied, "another mission").await;
    }
    let before = artifact_ids(&env);
    for agent in [&own, &other] {
        let denied = agent.preview(&env, request()).await.expect_err("an agent");
        assert_eq!(denied.code(), Code::PermissionDenied, "{denied}");
    }
    assert_eq!(artifact_ids(&env), before);

    let first = env.picture(request()).await;
    env.fetch_png(&first).await;
    for agent in [&own, &other] {
        assert_hidden(&env, agent, &first).await;
    }

    // Attached in a second mission, the original has no reader among the agents, and neither preview has one.
    let elsewhere = thread_of(&env, OTHER_AGENT);
    post(&env, "again", &elsewhere, "owner", &listed).await;
    let second = env
        .picture(preview_of("again", Some(OTHER_MISSION), &listed))
        .await;
    for agent in [&own, &other] {
        let denied = agent.fetch(&env, &listed.id, &listed.sha256).await;
        assert_eq!(
            denied.expect_err("ambiguous").code(),
            Code::PermissionDenied
        );
        assert_hidden(&env, agent, &first).await;
        assert_hidden(&env, agent, &second).await;
    }
}

#[tokio::test]
async fn only_what_a_message_lists_is_previewed() {
    let env = Env::new("preview-attached-listed");
    let listed = upload(&env, "home.akd", board("#3b82f6").into_bytes()).await;
    let unlisted = upload(&env, "other.akd", board("#ef4444").into_bytes()).await;
    post(&env, "message", ids::THREAD_COORDINATOR, "owner", &listed).await;
    let wrong_digest = v1::Attachment {
        sha256: unlisted.sha256.clone(),
        ..listed.clone()
    };
    for (item, asked, what) in [
        (
            "message",
            &unlisted,
            "an artifact the message does not list",
        ),
        ("message", &wrong_digest, "a wrong digest"),
        ("no-such-message", &listed, "a missing message"),
    ] {
        let request = preview_of(item, Some(ids::MISSION_LIVE), asked);
        refused(&env, request, Code::NotFound, what).await;
    }
}

#[tokio::test]
async fn an_imported_message_without_a_mission_previews_without_one() {
    let env = Env::new("preview-attached-import");
    let agent = Agent::mint(&env, ids::AGENT_EVENTS, ids::MISSION_LIVE).await;
    let author = encode_imported_author(&ImportedThreadScope {
        import_id: "one".into(),
        creator: "alice".into(),
        mission_id: None,
        scrubbed: true,
    });
    let listed = upload(&env, "home.akd", board("#3b82f6").into_bytes()).await;
    post(&env, "imported", "import-one", &author, &listed).await;
    let drawn = env.picture(preview_of("imported", None, &listed)).await;
    assert_hidden(&env, &agent, &drawn).await;

    // A device of someone else gets the answer of a message that does not exist.
    let stranger = akort_daemon_kernel::identity::Actor::device("bob", "bob-phone");
    let hidden = env
        .daemon
        .render_design_preview(&stranger, preview_of("imported", None, &listed))
        .await
        .expect_err("someone else's import");
    let missing = env
        .daemon
        .render_design_preview(&stranger, preview_of("nothing", None, &listed))
        .await
        .expect_err("no such message");
    assert_eq!(hidden.code(), Code::NotFound);
    assert_eq!(hidden.message(), missing.message());
}
