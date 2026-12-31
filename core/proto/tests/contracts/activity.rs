// SPDX-License-Identifier: AGPL-3.0-only

use akort_proto::{
    ConversionError, MAX_ACTIVITY_DETAIL_BYTES, MAX_ACTIVITY_DRAFTS_PER_BUCKET,
    MAX_ACTIVITY_DRAFTS_PER_TX, MAX_ACTIVITY_PROJECT_NAME_BYTES, MAX_ACTIVITY_ROW_BYTES,
    MAX_ACTIVITY_ROWS, MAX_ACTIVITY_ROWS_PER_TX, MAX_ACTIVITY_TITLE_BYTES, v1,
};
use prost::Message;
use prost_types::field_descriptor_proto::{Label, Type};

use crate::contract_smoke::{assert_enum, assert_field, assert_rpc, message};

#[test]
fn activity_service_and_messages_match_wire_contract() {
    assert_rpc(
        "ActivityService",
        "GetActivity",
        "GetActivityRequest",
        "ActivityJournal",
    );

    assert_enum(
        "ActivityKind",
        &[
            "ACTIVITY_KIND_AGENT_FAILED",
            "ACTIVITY_KIND_ROUTE_ROLLOVER",
            "ACTIVITY_KIND_ROUTE_STOPPED",
            "ACTIVITY_KIND_ROUTE_FAILBACK",
            "ACTIVITY_KIND_PR_MERGED",
            "ACTIVITY_KIND_PR_MERGE_FAILED",
            "ACTIVITY_KIND_LEADS_RESUMED",
            "ACTIVITY_KIND_ACCOUNT_DISCONNECTED",
            "ACTIVITY_KIND_THREAD_FINISHED",
            "ACTIVITY_KIND_WAVE_FINISHED",
            "ACTIVITY_KIND_SCHEDULED_RUN_STARTED",
            "ACTIVITY_KIND_SCHEDULED_RUN_FAILED",
            "ACTIVITY_KIND_IMPORT_COMMITTED",
            "ACTIVITY_KIND_UPDATE_INSTALLED",
            "ACTIVITY_KIND_UPDATE_ROLLED_BACK",
            "ACTIVITY_KIND_UPDATE_FAILED",
            "ACTIVITY_KIND_EVENTS_NOT_RECORDED",
        ],
    );
    assert_enum(
        "ActivitySeverity",
        &[
            "ACTIVITY_SEVERITY_INFO",
            "ACTIVITY_SEVERITY_SUCCESS",
            "ACTIVITY_SEVERITY_WARNING",
            "ACTIVITY_SEVERITY_ERROR",
        ],
    );
    assert_enum(
        "ActivityAudience",
        &[
            "ACTIVITY_AUDIENCE_OWNER",
            "ACTIVITY_AUDIENCE_PRINCIPAL",
            "ACTIVITY_AUDIENCE_HOST_READERS",
        ],
    );

    let event = message("ActivityEvent");
    assert_field(&event, "ref", 1, Type::Message, Some(".akort.v1.Ref"));
    assert_field(
        &event,
        "kind",
        2,
        Type::Enum,
        Some(".akort.v1.ActivityKind"),
    );
    assert_field(
        &event,
        "severity",
        3,
        Type::Enum,
        Some(".akort.v1.ActivitySeverity"),
    );
    assert_field(
        &event,
        "occurred_at",
        4,
        Type::Message,
        Some(".google.protobuf.Timestamp"),
    );
    assert_field(&event, "mission_id", 5, Type::String, None);
    assert_field(&event, "mission_title", 6, Type::String, None);
    assert_field(&event, "agent_id", 7, Type::String, None);
    assert_field(&event, "agent_title", 8, Type::String, None);
    assert_field(&event, "project_id", 9, Type::String, None);
    assert_field(&event, "project_name", 10, Type::String, None);
    assert_field(&event, "subject", 11, Type::Message, Some(".akort.v1.Ref"));
    assert_field(&event, "subject_title", 12, Type::String, None);
    assert_field(&event, "detail", 13, Type::String, None);
    assert_field(&event, "count", 14, Type::Uint32, None);
    assert_field(
        &event,
        "audience",
        15,
        Type::Enum,
        Some(".akort.v1.ActivityAudience"),
    );
    assert_field(&event, "principal_id", 16, Type::String, None);
    assert_field(&event, "evicted_through", 17, Type::Uint64, None);
    assert_field(&event, "owning_manifest_id", 18, Type::String, None);

    for optional_name in [
        "kind",
        "severity",
        "mission_id",
        "agent_id",
        "project_id",
        "audience",
        "owning_manifest_id",
    ] {
        let f = event
            .field
            .iter()
            .find(|f| f.name() == optional_name)
            .unwrap();
        assert!(
            f.proto3_optional(),
            "ActivityEvent.{optional_name} optional"
        );
    }

    let req = message("GetActivityRequest");
    assert_field(&req, "target", 1, Type::Message, Some(".akort.v1.Target"));

    assert_eq!(req.field.len(), 1, "GetActivity has no pages");
    assert_eq!(req.field[0].label(), Label::Optional, "one target");

    let journal = message("ActivityJournal");
    assert_field(
        &journal,
        "rows",
        1,
        Type::Message,
        Some(".akort.v1.ActivityEvent"),
    );
    let rows = journal.field.iter().find(|f| f.name() == "rows").unwrap();
    assert_eq!(rows.label(), Label::Repeated);
    assert_field(&journal, "at", 2, Type::Message, Some(".akort.v1.Cursor"));
    assert_field(&journal, "evicted_through", 3, Type::Uint64, None);

    let stream_event = message("Event");
    assert_field(
        &stream_event,
        "activity",
        26,
        Type::Message,
        Some(".akort.v1.ActivityEvent"),
    );
}

#[test]
fn activity_limit_constants_match_spec() {
    assert_eq!(MAX_ACTIVITY_ROWS, 1_000);
    assert_eq!(MAX_ACTIVITY_ROW_BYTES, 1_024);
    assert_eq!(MAX_ACTIVITY_TITLE_BYTES, 96);
    assert_eq!(MAX_ACTIVITY_PROJECT_NAME_BYTES, 96);
    assert_eq!(MAX_ACTIVITY_DETAIL_BYTES, 64);
    assert_eq!(MAX_ACTIVITY_DRAFTS_PER_TX, 63);
    assert_eq!(MAX_ACTIVITY_ROWS_PER_TX, 64);
    assert_eq!(MAX_ACTIVITY_DRAFTS_PER_BUCKET, 8);
}

#[test]
fn activity_event_round_trips_and_rejects_unknown_enums() {
    let row = v1::ActivityEvent {
        r#ref: Some(v1::Ref {
            kind: "activity".into(),
            id: "00000000000000000042-01960000-0000-7000-8000-000000000001".into(),
            revision: 1,
            environment_id: "env-1".into(),
        }),
        kind: Some(v1::ActivityKind::PrMergeFailed as i32),
        severity: Some(v1::ActivitySeverity::Error as i32),
        occurred_at: Some(prost_types::Timestamp {
            seconds: 1_765_620_000,
            nanos: 0,
        }),
        mission_id: Some("m-1".into()),
        mission_title: "Live courier tracking".into(),
        agent_id: None,
        agent_title: String::new(),
        project_id: Some("p-1".into()),
        project_name: "Atlas".into(),
        subject: Some(v1::Ref {
            kind: "pull_request".into(),
            id: "pr-7".into(),
            revision: 2,
            environment_id: "env-1".into(),
        }),
        subject_title: "PR #7".into(),
        detail: "merge_failed".into(),
        count: 1,
        audience: Some(v1::ActivityAudience::HostReaders as i32),
        principal_id: String::new(),
        evicted_through: 0,
        owning_manifest_id: None,
    };

    let journal = v1::ActivityJournal {
        rows: vec![row.clone()],
        at: Some(v1::Cursor {
            environment_id: "env-1".into(),
            cursor: 42,
            stream_epoch: "epoch-1".into(),
        }),
        evicted_through: 0,
    };
    let decoded_journal =
        v1::ActivityJournal::decode(journal.encode_to_vec().as_slice()).expect("journal decodes");
    assert_eq!(decoded_journal, journal);

    let event = v1::Event {
        event_id: "ev-activity-1".into(),
        client_request_id: None,
        change: Some(v1::event::Change::Activity(row)),
    };
    let decoded_event = v1::Event::decode(event.encode_to_vec().as_slice()).expect("event decodes");
    assert_eq!(decoded_event, event);

    let unknown = v1::ActivityEvent {
        kind: Some(999),
        severity: Some(999),
        audience: Some(999),
        ..Default::default()
    };
    let decoded_unknown =
        v1::ActivityEvent::decode(unknown.encode_to_vec().as_slice()).expect("decodes");
    assert_eq!(
        akort_proto::require_enum::<v1::ActivityKind>("ActivityEvent.kind", decoded_unknown.kind),
        Err(ConversionError::UnknownEnum {
            field: "ActivityEvent.kind",
            value: 999,
        })
    );
    assert_eq!(
        akort_proto::require_enum::<v1::ActivitySeverity>(
            "ActivityEvent.severity",
            decoded_unknown.severity
        ),
        Err(ConversionError::UnknownEnum {
            field: "ActivityEvent.severity",
            value: 999,
        })
    );
    assert_eq!(
        akort_proto::optional_enum::<v1::ActivityAudience>(
            "ActivityEvent.audience",
            decoded_unknown.audience
        ),
        Err(ConversionError::UnknownEnum {
            field: "ActivityEvent.audience",
            value: 999,
        })
    );
}
