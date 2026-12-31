// SPDX-License-Identifier: AGPL-3.0-only
//! Attaches that are answered from a receipt, or refused: what they read and what they leave on disk.

use std::sync::atomic::Ordering;

use akort_daemon_workspace::artifacts::read_artifact_blob;
use akort_daemon_workspace::design::gate::{
    AdmittedDesignAttachment, VerifiedDesign, attach_design_command,
};
use akort_proto::v1::{self, IssueCode};

use super::super::adopt_gate::{code, host, ui_lane};
use super::support::{EDITED, FILES, PATH, Workspace, attach_request};
use crate::common::*;

const LANE: &str = "attach";

async fn workspace(name: &str) -> (Workspace, String) {
    let workspace = Workspace::new(name, &FILES);
    ui_lane(&workspace.daemon, LANE).await;
    let digest = workspace.capture(PATH).bundle.digest();
    (workspace, digest)
}

async fn submit(workspace: &Workspace, request: v1::AttachDesignRequest) -> v1::Receipt {
    let submitted = workspace.daemon.submit(&owner(), request).await;
    submitted.expect("a receipt")
}

#[tokio::test]
async fn a_repeated_attach_gets_the_first_receipt_and_reads_nothing() {
    let (workspace, digest) = workspace("attach-retry").await;
    let captures = workspace.count_captures();
    let request = attach_request(LANE, PATH, &digest);
    let first = submit(&workspace, request.clone()).await;
    assert_accepted(&first);
    assert_eq!(captures.load(Ordering::SeqCst), 1);

    workspace.write(PATH, EDITED);
    assert_eq!(submit(&workspace, request.clone()).await, first);

    let mut other_path = request;
    other_path.source = Some(v1::attach_design_request::Source::Path(
        "design/screens/other.akd".into(),
    ));
    let conflict = submit(&workspace, other_path).await;
    assert_rejected(&conflict, IssueCode::IdempotencyConflict);

    assert_eq!(captures.load(Ordering::SeqCst), 1, "the file stays closed");
    assert_eq!((workspace.attached(), workspace.receipts()), (1, 1));
    assert_eq!(workspace.stored(), ["blob"]);
    read_artifact_blob(&workspace.state_dir(), &digest).expect("the first design");
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn an_answered_attach_without_its_receipt_is_a_conflict() {
    let (workspace, digest) = workspace("attach-replay-lost").await;
    let request = attach_request(LANE, PATH, &digest);
    let refused = host(&workspace.daemon, move |tx| {
        let admitted = AdmittedDesignAttachment {
            agent_id: None,
            fence: None,
            result: Ok(VerifiedDesign::Answered),
        };
        attach_design_command(tx, &request, admitted).map(drop)
    })
    .await
    .expect_err("nothing was captured");
    assert_eq!(code(&refused), Some(IssueCode::RevisionConflict));
    assert_eq!(workspace.attached(), 0);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_refused_attach_leaves_no_file() {
    let (workspace, digest) = workspace("attach-refused").await;
    let captured = workspace.capture(PATH);
    workspace.write(PATH, EDITED);
    let in_admission = submit(&workspace, attach_request(LANE, PATH, &digest)).await;
    assert_rejected(&in_admission, IssueCode::RevisionConflict);
    assert!(workspace.stored().is_empty());

    let on_the_writer = workspace.commit_attach(LANE, PATH, &captured).await;
    let refused = on_the_writer.expect_err("the files changed");
    assert_eq!(code(&refused), Some(IssueCode::RevisionConflict));
    assert!(workspace.stored().is_empty());
    assert_eq!(workspace.attached(), 0);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn the_owner_and_a_device_must_name_the_digest() {
    let (workspace, _) = workspace("attach-no-digest").await;
    let captures = workspace.count_captures();
    let device = akort_daemon_kernel::identity::Actor::device("phone", "phone");
    for actor in [owner(), device] {
        for source in [
            v1::attach_design_request::Source::Path(PATH.into()),
            v1::attach_design_request::Source::ExternalRef("figma:map".into()),
        ] {
            let request = v1::AttachDesignRequest {
                source: Some(source),
                ..attach_request(LANE, PATH, "")
            };
            let admitted = workspace
                .daemon
                .admit_design_attachment(&actor, &request)
                .await;
            let Err(refused) = admitted.result else {
                panic!("{actor:?} left the digest out");
            };
            assert_eq!(code(&refused), Some(IssueCode::InvalidArgument));
        }
    }
    let request = attach_request(LANE, PATH, "").meta.expect("meta");
    let receipt = workspace
        .daemon
        .attach_workspace_design(&owner(), request, PATH.into())
        .await
        .expect("a receipt");
    assert_rejected(&receipt, IssueCode::InvalidArgument);
    assert_eq!(captures.load(Ordering::SeqCst), 0);
    assert_eq!(workspace.attached(), 0);
    workspace.daemon.shutdown();
}
