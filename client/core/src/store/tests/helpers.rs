use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use crate::client::idle::IdleClient;
use crate::outbox::DeviceScope;
use crate::store::cursor_flush::CursorLedger;
use crate::store::listing::ShortLists;
use crate::store::page_reads::PageReads;
use crate::store::scheduled::ScheduledTasksWatermark;
use crate::store::{AkortStore, State, StoreSnapshot};
use crate::sync::InterestTable;
use crate::v1;

pub(super) fn reference(kind: &str, id: &str, revision: u64) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.into(),
        id: id.into(),
        revision,
        environment_id: String::new(),
    })
}

pub(super) fn account_source(id: &str, generation: u64, priority: u32) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: reference("account_source", id, generation),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        harness_key: "claude".into(),
        upstream_identity: format!("upstream-{id}"),
        base_url: Some("https://api.example.com".into()),
        generation,
        priority,
        ..Default::default()
    }
}

pub(super) fn tab_binding(id: &str, mission_id: &str) -> v1::BrowserTabBinding {
    v1::BrowserTabBinding {
        r#ref: reference("tab_binding", id, 1),
        mission_id: mission_id.into(),
        actor_id: "actor".into(),
        origin: "https://example.test".into(),
        attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
        external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
        ..Default::default()
    }
}

pub(super) fn attachment(id: &str) -> v1::Attachment {
    v1::Attachment {
        id: id.into(),
        media_type: "image/png".into(),
        byte_size: 10,
        sha256: "a".repeat(64),
        artifact: reference("artifact", id, 1),
        ..Default::default()
    }
}

pub(super) fn guide(id: &str, pr_id: &str, ordinal: u64) -> v1::GuideEntry {
    v1::GuideEntry {
        r#ref: reference("guide_entry", id, 1),
        pr_id: pr_id.into(),
        title: format!("step {ordinal}"),
        ordinal,
        ..Default::default()
    }
}

pub(super) fn guide_witness() -> v1::RedBeforeGreen {
    v1::RedBeforeGreen {
        test_command: "cargo test".into(),
        test_ids: vec!["t".into()],
        red_at_sha: "a".repeat(40),
        red_exit_code: 1,
        red_output_digest: "d".repeat(64),
        green_at_sha: "b".repeat(40),
        green_output_digest: "d".repeat(64),
        ..Default::default()
    }
}

pub(super) fn update_status() -> v1::UpdateStatus {
    v1::UpdateStatus {
        current_version: "1.0.0".into(),
        ..Default::default()
    }
}

fn model_binding() -> v1::ModelApprovalBinding {
    v1::ModelApprovalBinding {
        route_spec: "claude/opus".into(),
        selected_model: "opus".into(),
        reasoning_effort: "high".into(),
        account_id: "acct".into(),
        account_generation: 1,
        policy_revision: 1,
        role_key: "role".into(),
    }
}

pub(super) fn model_request(id: &str) -> v1::OwnerRequest {
    v1::OwnerRequest {
        r#ref: reference("owner_request", id, 1),
        body: Some(v1::owner_request::Body::ModelApproval(
            v1::ModelApprovalBody {
                role_key: "role".into(),
                primary_model: "opus".into(),
                binding: Some(model_binding()),
            },
        )),
        ..Default::default()
    }
}

pub(super) fn browser_request(id: &str) -> v1::OwnerRequest {
    v1::OwnerRequest {
        r#ref: reference("owner_request", id, 1),
        body: Some(v1::owner_request::Body::BrowserOrigin(
            v1::BrowserOriginApprovalBody {
                binding: Some(tab_binding("tb", "m")),
                tool: Some(v1::BrowserTool::Navigate as i32),
                target_origin: "https://example.com".into(),
                summary: "open docs".into(),
            },
        )),
        ..Default::default()
    }
}

pub(super) fn test_state() -> State {
    State {
        view: StoreSnapshot::default(),
        table: InterestTable::new(String::from("env-local")),
        intents: BTreeMap::new(),
        unrecorded: BTreeMap::new(),
        digests: BTreeMap::new(),
        messages: BTreeMap::new(),
        cursors: CursorLedger::default(),
        seen: BTreeSet::new(),
        seen_order: VecDeque::new(),
        refresh_requests: 0,
        refresh_applied: BTreeMap::new(),
        refresh_scoped_latest: BTreeMap::new(),
        global_guide_invalidated_gen: 0,
        scheduled_tasks_watermark: ScheduledTasksWatermark::default(),
        project_sync: crate::project_sync::ProjectSyncState::default(),
        in_flight_project_reads: 0,
        short_lists: ShortLists::default(),
        page_reads: PageReads::default(),
        tails: Default::default(),
        feeds: Default::default(),
        prefetch: Default::default(),
    }
}

pub(super) fn shadow_store() -> AkortStore {
    AkortStore::new(
        Arc::new(IdleClient),
        DeviceScope {
            environment_id: "env-local".into(),
            principal_id: "owner".into(),
            device_id: "dev".into(),
        },
    )
}

pub(super) fn seed(store: &AkortStore, f: impl FnOnce(&mut StoreSnapshot)) {
    let mut state = store.inner.state.lock();
    f(&mut state.view);
    store.inner.publish(&mut state);
}
