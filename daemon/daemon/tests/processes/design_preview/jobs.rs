use std::sync::mpsc;
use std::time::{Duration, Instant};

use akort_daemon_runtime::design::preview::DesignPreviewConfig;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::RenderDesignPreviewResponse;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tonic::Code;

use super::support::*;

const DEADLINE: Duration = Duration::from_secs(1);
const HELD: &str = "held.akd";
const OTHER: &str = "other.akd";

/// The key the previewer gives an owner's request for `path` in a project.
fn source_key(project_id: &str, path: &str) -> String {
    format!("{:?}", ("path", None::<&str>, Some(project_id), path))
}

/// Asks again while the slot is taken; a slow machine may also run into the short deadline.
async fn once_free(env: &Env, path: &str) -> RenderDesignPreviewResponse {
    let ask = async {
        loop {
            match env.preview(at_path(ids::PROJECT_ATLAS, path)).await {
                Err(status)
                    if matches!(
                        status.code(),
                        Code::ResourceExhausted | Code::DeadlineExceeded
                    ) =>
                {
                    tokio::task::yield_now().await;
                }
                answer => return answer.expect("preview after the stall"),
            }
        }
    };
    timeout(PATIENCE, ask).await.expect("the slot stays taken")
}

#[tokio::test]
async fn a_stalled_design_holds_its_slot_and_key_until_its_thread_ends() {
    let env = Env::with(
        "preview-stall",
        DesignPreviewConfig {
            timeout: DEADLINE,
            slots: 1,
            ..Default::default()
        },
    );
    let workspace = Workspace::new("preview-stall-ws");
    workspace.write(HELD, board("#3b82f6"));
    workspace.write(OTHER, board("#ef4444"));
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;

    let (started, has_started) = oneshot::channel();
    let (release, released) = mpsc::channel::<()>();
    let key = source_key(ids::PROJECT_ATLAS, HELD);
    let begun = Instant::now();
    let stall = env.daemon.design_jobs().run(key, move || {
        let _ = started.send(());
        // Ends when the test drops or uses the sender, so a failed test leaves no thread behind.
        let _ = released.recv_timeout(PATIENCE);
        Ok(())
    });
    let while_stalled = async {
        has_started.await.expect("the job starts");
        tokio::join!(
            env.preview(at_path(ids::PROJECT_ATLAS, HELD)),
            env.preview(at_path(ids::PROJECT_ATLAS, OTHER)),
        )
    };
    let all = async { tokio::join!(stall, while_stalled) };
    let (stalled, (equal, other)) = timeout(PATIENCE, all).await.expect("answers in time");
    assert!(begun.elapsed() >= DEADLINE);
    assert_eq!(stalled.expect_err("a stall").code(), "DEADLINE_EXCEEDED");
    let later = env.preview(at_path(ids::PROJECT_ATLAS, HELD)).await;
    for (answer, reason) in [
        (equal, "STALLED: "),
        (other, "BUSY: "),
        (later, "STALLED: "),
    ] {
        let refused = answer.expect_err("the slot is taken");
        assert_eq!(refused.code(), Code::ResourceExhausted, "{refused}");
        assert!(refused.message().starts_with(reason), "{refused}");
    }

    release.send(()).expect("the job still waits");
    for path in [HELD, OTHER] {
        assert_drawn(&once_free(&env, path).await);
    }
}

#[tokio::test]
async fn two_equal_requests_at_once_draw_one_picture() {
    let env = Env::new("preview-equal");
    let workspace = Workspace::new("preview-equal-ws");
    workspace.write(HELD, board("#3b82f6"));
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;
    let request = || at_path(ids::PROJECT_ATLAS, HELD);
    let (first, second) = tokio::join!(env.picture(request()), env.picture(request()));
    assert_ne!(first.cache_hit, second.cache_hit, "one waits for the other");
    assert_eq!(first.png_artifact_id, second.png_artifact_id);
    assert_eq!(first.bundle_artifact_id, second.bundle_artifact_id);
}

#[tokio::test]
async fn a_panic_in_one_job_leaves_the_next_preview_alone() {
    let env = Env::with(
        "preview-panic",
        DesignPreviewConfig {
            timeout: PATIENCE,
            slots: 1,
            ..Default::default()
        },
    );
    let workspace = Workspace::new("preview-panic-ws");
    workspace.write(HELD, board("#3b82f6"));
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;
    let key = source_key(ids::PROJECT_ATLAS, HELD);
    let jobs = env.daemon.design_jobs();
    let panicked = jobs.run::<()>(key, || panic!("staged")).await;
    assert_eq!(panicked.expect_err("a panic").code(), "PANICKED");
    env.picture(at_path(ids::PROJECT_ATLAS, HELD)).await;
}
