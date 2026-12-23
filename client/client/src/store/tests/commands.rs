use std::sync::Arc;

use super::helpers::{reference, seed, shadow_store};
use crate::{ClientError, v1};

#[test]
fn guarded_commands_resolve_the_daemon_cas_revision() {
    let store = shadow_store();
    seed(&store, |view| {
        Arc::make_mut(&mut view.plan_nodes).insert(
            "n".into(),
            v1::PlanNode {
                id: "n".into(),
                revision: 9,
                structural_revision: 4,
                ..Default::default()
            },
        );
        view.apply_import_manifest(v1::ImportManifest {
            r#ref: reference("import_manifest", "im", 3),
            ..Default::default()
        })
        .unwrap();
    });
    let (target, revision) = store.design_target("n");
    assert_eq!(revision, 4, "design gates guard structural_revision");
    assert_eq!(target.node_id.as_deref(), Some("n"));
    assert_eq!(target.entity_id.as_deref(), Some("n"));
    let manifest = |revision| v1::Ref {
        kind: "imports".into(),
        id: "im".into(),
        revision,
        environment_id: String::new(),
    };
    assert_eq!(store.import_manifest_revision(&manifest(0)), Ok(3));
    assert_eq!(store.import_manifest_revision(&manifest(7)), Ok(7));
    assert!(
        store
            .import_manifest_revision(&v1::Ref {
                id: "unknown".into(),
                ..manifest(0)
            })
            .is_err()
    );
}

#[tokio::test]
async fn unresolvable_guarded_commands_fail_before_the_outbox() {
    let store = shadow_store();
    let unknown = v1::Ref {
        kind: "imports".into(),
        id: "unknown".into(),
        revision: 0,
        environment_id: String::new(),
    };
    for result in [
        store
            .stage_import(unknown.clone(), v1::DuplicatePolicy::default())
            .await,
        store.commit_import(unknown.clone()).await,
        store.cancel_import(unknown.clone()).await,
        store.remove_import(unknown, 0).await,
        store
            .update_scope("agent-unknown", "", 1, Default::default())
            .await,
    ] {
        assert!(
            matches!(result, Err(ClientError::InvalidArgument(_))),
            "{result:?}"
        );
    }
    assert!(
        store
            .fetch_artifact(store.target(), "a", &"a".repeat(64), 1)
            .await
            .is_err()
    );
    assert!(store.snapshot().pending.is_empty());
}
