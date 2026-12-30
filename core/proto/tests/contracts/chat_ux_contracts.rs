// SPDX-License-Identifier: AGPL-3.0-only

use akort_proto::{
    ConversionError, FILE_DESCRIPTOR_SET, MAX_ATTACHMENTS_PER_ITEM, MAX_CITATION_COMMENT_BYTES,
    MAX_CITATION_CONTEXT_BYTES, MAX_CITATION_ID_BYTES, MAX_CITATION_QUOTED_TEXT_BYTES,
    MAX_CITATION_SOURCE_ITEM_ID_BYTES, MAX_CITATIONS_PER_MESSAGE, PACKAGE, v1, validate_citations,
    validate_send_request, validate_transcript_item,
};
use prost::Message;
use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet};

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn files() -> Vec<FileDescriptorProto> {
    FileDescriptorSet::decode(FILE_DESCRIPTOR_SET)
        .unwrap()
        .file
        .into_iter()
        .filter(|f| f.package() == PACKAGE)
        .collect()
}
fn msg(name: &str) -> DescriptorProto {
    files()
        .into_iter()
        .flat_map(|f| f.message_type)
        .find(|m| m.name() == name)
        .unwrap()
}
fn fld<'a>(m: &'a DescriptorProto, name: &str) -> &'a FieldDescriptorProto {
    m.field.iter().find(|f| f.name() == name).unwrap()
}
fn check(m: &DescriptorProto, name: &str, num: i32, kind: Type, ty: Option<&str>) {
    let f = fld(m, name);
    assert_eq!((f.number(), f.r#type()), (num, kind), "{}.{name}", m.name());
    if let Some(expected) = ty {
        assert_eq!(f.type_name(), expected, "{}.{name}", m.name());
    }
}
fn round_trip<M: Message + Default + PartialEq + std::fmt::Debug>(value: M) {
    assert_eq!(M::decode(value.encode_to_vec().as_slice()).unwrap(), value);
}
fn meta() -> v1::CommandMeta {
    v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        ..Default::default()
    }
}
fn ref_of(kind: &str, id: &str) -> v1::Ref {
    v1::Ref {
        kind: kind.into(),
        id: id.into(),
        ..Default::default()
    }
}

fn citation(id: &str) -> v1::MessageCitation {
    v1::MessageCitation {
        id: id.into(),
        source_item_id: "item-42".into(),
        quoted_text: "use backoff with jitter".into(),
        comment: "cap retries at 3".into(),
        start_offset: 10,
        end_offset: 33,
        prefix: "always ".into(),
        suffix: " on 503".into(),
    }
}
fn rej(edit: impl FnOnce(&mut v1::MessageCitation), field: &str) {
    let mut c = citation("c1");
    edit(&mut c);
    let err = validate_citations(&[c]).expect_err("must reject");
    assert!(err.to_string().contains(field), "err={err} field={field}");
}
fn miss<T>(field: &'static str) -> Result<T, ConversionError> {
    Err(ConversionError::Missing { field })
}

#[test]
fn proto_descriptor_matches_chat_ux_trio_contract() {
    let mc = msg("MessageCitation");
    assert_eq!(mc.field.len(), 8);
    for (n, num, k) in [
        ("id", 1, Type::String),
        ("source_item_id", 2, Type::String),
        ("quoted_text", 3, Type::String),
        ("comment", 4, Type::String),
        ("start_offset", 5, Type::Uint32),
        ("end_offset", 6, Type::Uint32),
        ("prefix", 7, Type::String),
        ("suffix", 8, Type::String),
    ] {
        check(&mc, n, num, k, None);
    }

    let c_ty = Some(".akort.v1.MessageCitation");
    let m_ty = Some(".akort.v1.SendDeliveryMode");
    let r_ty = Some(".akort.v1.Ref");
    for (mn, fnm, num, k, ty) in [
        ("TranscriptItem", "citations", 15, Type::Message, c_ty),
        ("Mission", "title_locked_by_user", 11, Type::Bool, None),
        (
            "Mission",
            "last_title_regeneration_at_ms",
            12,
            Type::Uint64,
            None,
        ),
        ("SendRequest", "citations", 3, Type::Message, c_ty),
        ("SendRequest", "delivery_mode", 4, Type::Enum, m_ty),
        ("SendRequest", "fresh_context", 5, Type::Bool, None),
        ("SendRequest", "expected_turn_id", 6, Type::String, None),
        ("SendRequest", "attachment_refs", 7, Type::Message, r_ty),
        ("Mission", "owner_epoch", 14, Type::Uint64, None),
        ("RenameMissionRequest", "title", 2, Type::String, None),
        ("MarkerNotice", "marker_id", 1, Type::String, None),
        ("MarkerNotice", "label", 2, Type::String, None),
    ] {
        check(&msg(mn), fnm, num, k, ty);
    }
    assert_eq!(
        fld(&msg("TranscriptItem"), "citations").label(),
        Label::Repeated
    );
    assert_eq!(
        fld(&msg("SendRequest"), "citations").label(),
        Label::Repeated
    );
    assert_eq!(
        fld(&msg("SendRequest"), "attachment_refs").label(),
        Label::Repeated
    );
    assert!(fld(&msg("SendRequest"), "delivery_mode").proto3_optional());
    assert!(fld(&msg("SendRequest"), "expected_turn_id").proto3_optional());
    assert_eq!(msg("MarkerNotice").field.len(), 2);

    let all = files();
    let en = all
        .iter()
        .flat_map(|f| &f.enum_type)
        .find(|e| e.name() == "SendDeliveryMode")
        .unwrap();
    let vals: Vec<_> = en.value.iter().map(|v| (v.name(), v.number())).collect();
    assert_eq!(
        vals,
        [
            ("SEND_DELIVERY_MODE_AUTO", 0),
            ("SEND_DELIVERY_MODE_QUEUE", 1),
            ("SEND_DELIVERY_MODE_STEER", 2),
            ("SEND_DELIVERY_MODE_RESTART", 3),
        ]
    );

    let svc = all
        .iter()
        .flat_map(|f| &f.service)
        .find(|s| s.name() == "MissionService")
        .unwrap();
    let meta_ty = Some(".akort.v1.CommandMeta");
    for (rpc, req) in [
        ("RenameMission", "RenameMissionRequest"),
        ("RegenerateMissionTitle", "RegenerateMissionTitleRequest"),
        ("ClearContext", "ClearContextRequest"),
    ] {
        let m = svc.method.iter().find(|m| m.name() == rpc).unwrap();
        assert_eq!(m.input_type(), format!(".akort.v1.{req}"));
        assert_eq!(m.output_type(), ".akort.v1.Receipt");
        assert!(!m.client_streaming() && !m.server_streaming());
        check(&msg(req), "meta", 1, Type::Message, meta_ty);
    }
}

#[test]
fn wire_round_trip() {
    round_trip(v1::SendRequest {
        meta: Some(meta()),
        message_ref: Some(ref_of("staged", "m1")),
        citations: vec![citation("c1")],
        delivery_mode: Some(v1::SendDeliveryMode::Restart as i32),
        fresh_context: true,
        expected_turn_id: None,
        attachment_refs: vec![ref_of("artifacts", "a1"), ref_of("artifacts", "a2")],
    });
    round_trip(v1::Mission {
        title: "Wire seam".into(),
        title_locked_by_user: true,
        last_title_regeneration_at_ms: 1_765_620_000_000,
        owner_epoch: 3,
        ..Default::default()
    });
    round_trip(v1::TranscriptItem {
        thread_id: "t1".into(),
        ordinal: 7,
        citations: vec![citation("c1")],
        ..Default::default()
    });
}

#[test]
fn validate_citations_enforces_bounds_and_invariants() {
    let mut ok: Vec<_> = (0..MAX_CITATIONS_PER_MESSAGE)
        .map(|i| citation(&format!("c{i}")))
        .collect();
    assert_eq!(validate_citations(&ok), Ok(()));
    ok.push(citation("c16"));
    let max_err = ConversionError::AboveMaximum {
        field: "citations",
        value: 17,
        max: 16,
    };
    assert_eq!(validate_citations(&ok), Err(max_err));

    let mut ml = citation("c1");
    ml.quoted_text = "line1\nline2".into();
    ml.comment.clear();
    assert_eq!(validate_citations(&[ml]), Ok(()));

    for bad_id in ["   ", "a b", "a\nb", "a\0b"] {
        rej(|c| c.id = bad_id.into(), "citations.id");
    }
    let big = |n| "x".repeat(n + 1);
    let (id, src, qt) = (
        "citations.id",
        "citations.source_item_id",
        "citations.quoted_text",
    );
    let (cm, pr, sf) = ("citations.comment", "citations.prefix", "citations.suffix");
    let (ms, ctx) = (
        MAX_CITATION_SOURCE_ITEM_ID_BYTES,
        MAX_CITATION_CONTEXT_BYTES,
    );
    rej(|c| c.id = big(MAX_CITATION_ID_BYTES), id);
    rej(|c| c.source_item_id = "  ".into(), src);
    rej(|c| c.source_item_id = big(ms), src);
    rej(|c| c.source_item_id = "item\n1".into(), src);
    rej(|c| c.quoted_text = " \n\t ".into(), qt);
    rej(|c| c.quoted_text = big(MAX_CITATION_QUOTED_TEXT_BYTES), qt);
    rej(|c| c.comment = big(MAX_CITATION_COMMENT_BYTES), cm);
    rej(
        |c| (c.start_offset, c.end_offset) = (20, 19),
        "citations.end_offset",
    );
    rej(|c| c.prefix = big(ctx), pr);
    rej(|c| c.suffix = big(ctx), sf);
    let dup = validate_citations(&[citation("d"), citation("d")]).unwrap_err();
    assert!(dup.to_string().contains("duplicate citation id"));
}

#[test]
fn validate_send_request_and_transcript_item_invariants() {
    let mk = |mode, fresh| v1::SendRequest {
        citations: vec![citation("c1")],
        delivery_mode: mode,
        fresh_context: fresh,
        ..Default::default()
    };
    for mode in [None, Some(0), Some(1), Some(3)] {
        assert_eq!(validate_send_request(&mk(mode, true)), Ok(()));
    }
    let steer_ok = mk(Some(v1::SendDeliveryMode::Steer as i32), false);
    let steer_fresh = mk(Some(v1::SendDeliveryMode::Steer as i32), true);
    assert_eq!(validate_send_request(&steer_ok), Ok(()));
    assert_eq!(
        validate_send_request(&steer_fresh),
        Err(ConversionError::Invalid {
            field: "fresh_context",
            reason: "fresh_context cannot be combined with Steer delivery mode",
        })
    );
    let unk = ConversionError::UnknownEnum {
        field: "delivery_mode",
        value: 77,
    };
    assert_eq!(validate_send_request(&mk(Some(77), false)), Err(unk));

    let attach = |send: &v1::SendRequest, refs| {
        validate_send_request(&v1::SendRequest {
            attachment_refs: refs,
            ..send.clone()
        })
    };
    let refs = |count: usize| -> Vec<_> {
        (0..count)
            .map(|i| ref_of("artifacts", &format!("a{i}")))
            .collect()
    };
    let e_fresh = attach(&steer_fresh, refs(1)).unwrap_err();
    assert!(e_fresh.to_string().contains("fresh_context"));
    assert_eq!(attach(&steer_ok, refs(MAX_ATTACHMENTS_PER_ITEM)), Ok(()));
    assert_eq!(
        attach(&steer_ok, refs(MAX_ATTACHMENTS_PER_ITEM + 1)),
        Err(ConversionError::AboveMaximum {
            field: "attachment_refs",
            value: MAX_ATTACHMENTS_PER_ITEM as u64 + 1,
            max: MAX_ATTACHMENTS_PER_ITEM as u64,
        })
    );
    assert_eq!(
        attach(&steer_ok, vec![ref_of("artifacts", "")]),
        miss("attachment_refs.id")
    );
    assert_eq!(
        attach(
            &steer_ok,
            vec![ref_of("artifacts", "a1"), ref_of("artifacts", "a1")]
        ),
        Err(ConversionError::Invalid {
            field: "attachment_refs.id",
            reason: "duplicate attachment ref id",
        })
    );

    let mut item = v1::TranscriptItem {
        attachments: vec![v1::Attachment {
            id: "a1".into(),
            media_type: "image/png".into(),
            byte_size: 100,
            sha256: DIGEST.into(),
            artifact: Some(ref_of("artifact", "art-1")),
            ..Default::default()
        }],
        citations: vec![citation("c1")],
        ..Default::default()
    };
    assert_eq!(validate_transcript_item(&item), Ok(()));
    item.citations[0].quoted_text.clear();
    assert_eq!(
        validate_transcript_item(&item),
        miss("citations.quoted_text")
    );
}

#[test]
fn expected_turn_travels_with_a_restart_or_steer_only() {
    let restart = v1::SendRequest {
        message_ref: Some(ref_of("staged", "m1")),
        delivery_mode: Some(v1::SendDeliveryMode::Restart as i32),
        fresh_context: true,
        expected_turn_id: Some("turn-7".into()),
        ..Default::default()
    };
    round_trip(restart.clone());
    assert_eq!(validate_send_request(&restart), Ok(()));
    let steer = v1::SendRequest {
        delivery_mode: Some(v1::SendDeliveryMode::Steer as i32),
        fresh_context: false,
        ..restart.clone()
    };
    round_trip(steer.clone());
    assert_eq!(validate_send_request(&steer), Ok(()));

    let refused = |request: v1::SendRequest| match validate_send_request(&request) {
        Err(ConversionError::Invalid { field, .. }) => field,
        other => panic!("{other:?}"),
    };
    let empty = v1::SendRequest {
        expected_turn_id: Some(String::new()),
        ..restart.clone()
    };
    assert_eq!(refused(empty), "expected_turn_id");
    for mode in [
        None,
        Some(v1::SendDeliveryMode::Auto),
        Some(v1::SendDeliveryMode::Queue),
    ] {
        let other = v1::SendRequest {
            delivery_mode: mode.map(|m| m as i32),
            fresh_context: false,
            ..restart.clone()
        };
        assert_eq!(refused(other), "expected_turn_id", "{mode:?}");
    }
}
