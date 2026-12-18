use serde_json::json;

use super::*;

fn binding_json() -> Value {
    json!({
        "binding_id": "b-1",
        "actor_id": "agent-1",
        "mission_id": "m-1",
        "profile_id": "default",
        "tab_id": "7",
        "frame_id": "0",
        "document_id": "doc-1",
        "origin": "https://example.com",
        "attachment": "akort_tab_group",
    })
}

fn code_of(value: Value) -> ErrorCode {
    parse_message(&value).unwrap_err().error.code
}

#[test]
fn all_sixteen_tools_map_one_to_one_to_proto() {
    assert_eq!(BROWSER_TOOLS.len(), 16);
    for (index, (name, tool)) in BROWSER_TOOLS.iter().enumerate() {
        assert_eq!(*tool as i32, index as i32, "{name}");
        assert_eq!(tool_from_name(name), Some(*tool));
        assert_eq!(tool_name(*tool), *name);
        let proto = tool.as_str_name().strip_prefix("BROWSER_TOOL_").unwrap();
        assert_eq!(proto.to_ascii_lowercase(), *name);
    }
    assert_eq!(tool_from_name("BROWSER_TOOL_NAVIGATE"), None);
    assert_eq!(tool_from_name("Navigate"), None);
}

#[test]
fn error_codes_match_the_extension_list() {
    let names: Vec<&str> = ErrorCode::ALL.iter().map(|code| code.as_str()).collect();
    assert_eq!(
        names,
        [
            "bad_json",
            "frame_too_large",
            "unsupported_version",
            "unknown_type",
            "invalid_binding",
            "not_bound",
            "identity_mismatch",
            "tool_unavailable",
            "approval_denied",
            "daemon_unavailable",
            "stopped",
            "internal",
        ]
    );
}

#[test]
fn origins_are_bare_http_origins() {
    for (input, expected) in [
        ("https://example.com", "https://example.com"),
        ("http://localhost:3000", "http://localhost:3000"),
        ("HTTPS://Example.COM:443", "https://example.com"),
        ("http://example.com:80", "http://example.com"),
        ("http://[::1]:8080", "http://[::1]:8080"),
        (
            "https://xn--bcher-kva.example",
            "https://xn--bcher-kva.example",
        ),
    ] {
        assert_eq!(validate_origin(input).unwrap(), expected, "{input}");
    }
    for bad in [
        "",
        "https://",
        "https://example.com/",
        "https://example.com/path",
        "https://user:pass@example.com",
        "https://user@example.com",
        "https://example.com?q=1",
        "https://example.com#frag",
        "https://exa mple.com",
        " https://example.com",
        "https://example.com\t",
        "https://example.com\\evil",
        "https://example.com:99999",
        "ftp://example.com",
        "chrome-extension://abcdef",
        "file:///etc/passwd",
        "null",
    ] {
        let error = validate_origin(bad).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidBinding, "{bad:?}");
    }
}

#[test]
fn binding_requires_every_identity_field() {
    let full = Binding::parse(&binding_json(), BindingMode::Bound).unwrap();
    assert_eq!(full.id(), "b-1");
    assert_eq!(full.attachment, Some(Attachment::AkortTabGroup));
    assert_eq!(full.to_json(), binding_json());
    for key in BINDING_KEYS[..8].iter().copied() {
        let mut missing = binding_json();
        missing.as_object_mut().unwrap().remove(key);
        let error = Binding::parse(&missing, BindingMode::Bound).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidBinding, "{key}");
        let mut empty = binding_json();
        empty[key] = json!("");
        assert!(Binding::parse(&empty, BindingMode::Bound).is_err(), "{key}");
    }
    let mut extra = binding_json();
    extra["tab_url"] = json!("https://example.com/x");
    assert_eq!(
        Binding::parse(&extra, BindingMode::Bound).unwrap_err().code,
        ErrorCode::InvalidBinding
    );
    let mut bad_attachment = binding_json();
    bad_attachment["attachment"] = json!("pinned");
    assert!(Binding::parse(&bad_attachment, BindingMode::Bound).is_err());
    assert!(Binding::parse(&json!("b-1"), BindingMode::Bound).is_err());
}

#[test]
fn bind_requests_may_omit_id_but_never_pre_decide_approval() {
    let mut request = binding_json();
    request.as_object_mut().unwrap().remove("binding_id");
    let parsed = Binding::parse(&request, BindingMode::BindRequest).unwrap();
    assert_eq!(parsed.binding_id, None);
    assert!(Binding::parse(&request, BindingMode::Bound).is_err());

    request["external_origin_approval"] = json!("not_required");
    assert!(Binding::parse(&request, BindingMode::BindRequest).is_ok());
    for decided in ["pending", "approved", "denied"] {
        request["external_origin_approval"] = json!(decided);
        assert_eq!(
            Binding::parse(&request, BindingMode::BindRequest)
                .unwrap_err()
                .code,
            ErrorCode::InvalidBinding,
            "{decided}"
        );
        assert!(Binding::parse(&request, BindingMode::Echo).is_ok());
    }
    request["external_origin_approval"] = json!("maybe");
    assert!(Binding::parse(&request, BindingMode::Echo).is_err());
    request["external_origin_approval"] = json!("not_required");
    request["binding_id"] = json!(7);
    assert!(Binding::parse(&request, BindingMode::BindRequest).is_err());
}

#[test]
fn envelope_validation_matches_protocol_ts() {
    assert_eq!(code_of(json!([1])), ErrorCode::BadJson);
    assert_eq!(code_of(json!({"type": "hello"})), ErrorCode::BadJson);
    assert_eq!(
        code_of(json!({"v": "1", "type": "hello"})),
        ErrorCode::BadJson
    );
    let unsupported = parse_message(&json!({"v": 2, "id": "9", "type": "hello"})).unwrap_err();
    assert_eq!(unsupported.error.code, ErrorCode::UnsupportedVersion);
    assert_eq!(unsupported.id, ReplyId::Id("9".into()));
    assert!(unsupported.error.code.is_fatal());
    assert_eq!(
        code_of(json!({"v": 1, "type": "ping"})),
        ErrorCode::UnknownType
    );
    assert_eq!(code_of(json!({"v": 1})), ErrorCode::UnknownType);
    assert_eq!(
        code_of(
            json!({"v": 1, "id": "1", "type": "hello", "extension_version": "1", "browser": "chrome", "extra": 1})
        ),
        ErrorCode::BadJson
    );
    assert_eq!(
        code_of(
            json!({"v": 1, "id": "1", "type": "hello", "extension_version": "1", "browser": "safari"})
        ),
        ErrorCode::BadJson
    );
    assert_eq!(
        code_of(json!({"v": 1, "type": "hello", "extension_version": "1", "browser": "chrome"})),
        ErrorCode::BadJson
    );
    assert!(matches!(
        parse_message(
            &json!({"v": 1.0, "id": "1", "type": "hello", "extension_version": "1", "browser": "firefox"})
        ),
        Ok(Message::Hello {
            browser: BrowserKind::Firefox,
            ..
        })
    ));
}

#[test]
fn invoke_validation_orders_codes_like_protocol_ts() {
    let invoke = |tool: Value, binding: Value| json!({"v": 1, "id": "4", "type": "invoke", "call_id": "c", "tool": tool, "arguments": {}, "binding": binding});
    assert!(matches!(
        parse_message(&invoke(json!("navigate"), binding_json())),
        Ok(Message::Invoke {
            tool: v1::BrowserTool::Navigate,
            ..
        })
    ));
    assert_eq!(
        code_of(invoke(json!("teleport"), binding_json())),
        ErrorCode::ToolUnavailable
    );
    assert_eq!(
        code_of(invoke(json!(3), binding_json())),
        ErrorCode::BadJson
    );
    let mut unbound = binding_json();
    unbound.as_object_mut().unwrap().remove("binding_id");
    let rejected = parse_message(&invoke(json!("find"), unbound)).unwrap_err();
    assert_eq!(rejected.error.code, ErrorCode::InvalidBinding);
    assert_eq!(rejected.binding.unwrap().binding_id, None);
    let mut args = invoke(json!("find"), binding_json());
    args["arguments"] = json!([1, 2]);
    assert_eq!(code_of(args), ErrorCode::BadJson);
}

#[test]
fn optional_ids_on_stop_and_event() {
    let stop = parse_message(&json!({"v": 1, "type": "stop", "binding": binding_json()})).unwrap();
    assert!(matches!(
        stop,
        Message::Stop {
            id: ReplyId::Absent,
            ..
        }
    ));
    let stop =
        parse_message(&json!({"v": 1, "id": null, "type": "stop", "binding": binding_json()}))
            .unwrap();
    assert!(matches!(
        stop,
        Message::Stop {
            id: ReplyId::Null,
            ..
        }
    ));
    assert_eq!(
        code_of(json!({"v": 1, "id": "", "type": "stop", "binding": binding_json()})),
        ErrorCode::BadJson
    );
    assert_eq!(
        code_of(json!({"v": 1, "type": "event", "event": "exploded", "binding": binding_json()})),
        ErrorCode::BadJson
    );
    assert_eq!(
        code_of(
            json!({"v": 1, "type": "event", "event": "tab_closed", "binding": binding_json(), "detail": 3})
        ),
        ErrorCode::BadJson
    );
}

#[test]
fn frame_encoding_is_little_endian_and_capped() {
    let frame = encode_frame(b"{}").unwrap();
    assert_eq!(frame, [2, 0, 0, 0, b'{', b'}']);
    assert_eq!(
        encode_frame(&vec![b' '; MAX_FRAME_BYTES]).unwrap().len(),
        MAX_FRAME_BYTES + 4
    );
    assert_eq!(
        encode_frame(&vec![b' '; MAX_FRAME_BYTES + 1])
            .unwrap_err()
            .code,
        ErrorCode::FrameTooLarge
    );
    let huge =
        json!({"v": 1, "id": "big", "type": "result", "result": "x".repeat(MAX_FRAME_BYTES)});
    let frame = encode_message(&huge).unwrap_err().error_frame;
    let len = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
    assert_eq!(len, frame.len() - 4);
    let reply: Value = serde_json::from_slice(&frame[4..]).unwrap();
    assert_eq!(reply["code"], "frame_too_large");
    assert_eq!(reply["id"], "big");

    let huge_id = json!({"v": 1, "id": "i".repeat(MAX_FRAME_BYTES), "type": "result"});
    let frame = encode_message(&huge_id).unwrap_err().error_frame;
    let reply: Value = serde_json::from_slice(&frame[4..]).unwrap();
    assert_eq!(reply["code"], "frame_too_large");
    assert!(reply.get("id").is_none());

    let empty_id =
        json!({"v": 1, "id": "", "type": "result", "result": "x".repeat(MAX_FRAME_BYTES)});
    let frame = encode_message(&empty_id).unwrap_err().error_frame;
    let reply: Value = serde_json::from_slice(&frame[4..]).unwrap();
    assert!(reply.get("id").is_none(), "{reply}");

    let small = json!({"v": 1, "id": "s", "type": "result", "outcome": "ok", "stopped": true});
    let frame = encode_message(&small).unwrap();
    assert_eq!(
        frame,
        encode_frame(&serde_json::to_vec(&small).unwrap()).unwrap()
    );
}

#[test]
fn bounded_writer_refuses_instead_of_growing_past_its_cap() {
    use std::io::Write;
    let mut writer = BoundedVecWriter::new(8);
    writer.write_all(b"12345").unwrap();
    let error = writer.write_all(b"6789").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WriteZero);
    writer.write_all(b"678").unwrap();
    let buf = writer.into_inner();
    assert_eq!(buf, b"12345678");
    assert!(buf.capacity() <= 8);

    let mut writer = BoundedVecWriter::new(FRAME_CAP_FOR_TEST);
    let huge = json!({"x": "y".repeat(4 * MAX_FRAME_BYTES)});
    assert!(serde_json::to_writer(&mut writer, &huge).is_err());
    assert!(writer.into_inner().capacity() <= FRAME_CAP_FOR_TEST);
}

const FRAME_CAP_FOR_TEST: usize = MAX_FRAME_BYTES + 4;

#[test]
fn empty_ids_are_never_echoed() {
    let rejected = parse_message(&json!({"v": 1, "id": "", "type": "unbind"})).unwrap_err();
    assert_eq!(rejected.id, ReplyId::Absent);
    let frame = error_frame(&rejected.id, rejected.error.code, "m", None);
    assert!(frame.get("id").is_none());
    assert_eq!(ReplyId::from(""), ReplyId::Absent);
    assert!(
        error_frame(&"".into(), ErrorCode::Internal, "m", None)
            .get("id")
            .is_none()
    );
}

fn reply_of(value: Value) -> Reply {
    match parse_message(&value) {
        Ok(Message::Reply(reply)) => reply,
        other => panic!("{value}: {other:?}"),
    }
}

#[test]
fn result_frames_are_validated_like_protocol_ts() {
    let ok = reply_of(
        json!({"v": 1, "id": "r1", "type": "result", "call_id": "c", "outcome": "ok",
        "result": {"a": 1}, "attachments": [{"id": "x"}], "binding": binding_json()}),
    );
    assert_eq!(ok.kind, ReplyKind::Result);
    assert_eq!(ok.id, ReplyId::Id("r1".into()));
    assert_eq!(ok.call_id.as_deref(), Some("c"));
    assert_eq!(ok.binding.unwrap().id(), "b-1");
    reply_of(json!({"v": 1, "type": "result", "outcome": "ok", "result": null}));
    reply_of(json!({"v": 1, "id": null, "type": "result", "outcome": "ok", "stopped": true}));
    reply_of(
        json!({"v": 1, "id": "r", "type": "result", "outcome": "approval_request",
        "approval_request": {"kind": "owner_request"}}),
    );
    reply_of(
        json!({"v": 1, "id": "r", "type": "result", "outcome": "error",
        "error": {"code": "x", "message": ""}}),
    );

    for bad in [
        json!({"v": 1, "id": "r", "type": "result", "outcome": "ok", "result": 1, "extra": 1}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "maybe", "result": 1}),
        json!({"v": 1, "id": "r", "type": "result", "result": 1}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "ok"}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "ok", "result": 1, "error": {"code": "x", "message": ""}}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "ok", "result": 1, "approval_request": {}}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "ok", "stopped": "yes"}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "ok", "receipt": []}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "approval_request"}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "approval_request", "approval_request": 3}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "approval_request", "approval_request": {}, "result": 1}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "approval_request", "approval_request": {}, "stopped": true}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "error"}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "error", "error": {"code": "", "message": ""}}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "error", "error": {"code": "x"}}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "error", "error": {"code": "x", "message": "", "why": 1}}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "error", "error": {"code": "x", "message": ""}, "receipt": {}}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "ok", "result": 1, "call_id": ""}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "ok", "result": 1, "attachments": {}}),
        json!({"v": 1, "id": "r", "type": "result", "outcome": "ok", "result": 1, "attachments": [1]}),
        json!({"v": 1, "id": "", "type": "result", "outcome": "ok", "result": 1}),
        json!({"v": 1, "id": 3, "type": "result", "outcome": "ok", "result": 1}),
    ] {
        assert_eq!(code_of(bad.clone()), ErrorCode::BadJson, "{bad}");
    }
    let mut unbound = binding_json();
    unbound.as_object_mut().unwrap().remove("binding_id");
    assert_eq!(
        code_of(
            json!({"v": 1, "id": "r", "type": "result", "outcome": "ok", "result": 1, "binding": unbound})
        ),
        ErrorCode::InvalidBinding
    );
}

#[test]
fn error_frames_are_validated_like_protocol_ts() {
    let error = reply_of(
        json!({"v": 1, "id": "e", "type": "error", "code": "stopped", "message": "m",
        "binding": binding_json()}),
    );
    assert_eq!(error.kind, ReplyKind::Error);
    assert_eq!(error.id, ReplyId::Id("e".into()));
    reply_of(json!({"v": 1, "type": "error", "code": "internal", "message": ""}));
    for bad in [
        json!({"v": 1, "id": "e", "type": "error", "code": "boom", "message": "m"}),
        json!({"v": 1, "id": "e", "type": "error", "message": "m"}),
        json!({"v": 1, "id": "e", "type": "error", "code": "internal"}),
        json!({"v": 1, "id": "e", "type": "error", "code": "internal", "message": 1}),
        json!({"v": 1, "id": "e", "type": "error", "code": "internal", "message": "m", "extra": 1}),
        json!({"v": 1, "id": "", "type": "error", "code": "internal", "message": "m"}),
    ] {
        assert_eq!(code_of(bad.clone()), ErrorCode::BadJson, "{bad}");
    }
    assert_eq!(
        code_of(
            json!({"v": 1, "type": "error", "code": "internal", "message": "m", "binding": {"tab_id": 1}})
        ),
        ErrorCode::InvalidBinding
    );
}

#[test]
fn bad_payloads_are_bad_json() {
    assert_eq!(
        parse_frame(&[0xff, 0xfe]).unwrap_err().error.code,
        ErrorCode::BadJson
    );
    assert_eq!(
        parse_frame(b"{not json").unwrap_err().error.code,
        ErrorCode::BadJson
    );
    assert_eq!(
        parse_frame(b"\"str\"").unwrap_err().error.code,
        ErrorCode::BadJson
    );
}

#[tokio::test]
async fn reader_rejects_oversized_and_empty_frames_without_allocating() {
    let mut oversized: &[u8] = &(MAX_FRAME_BYTES as u32 + 1).to_le_bytes();
    assert!(matches!(
        read_frame(&mut oversized).await,
        Err(FrameError::TooLarge(len)) if len as usize == MAX_FRAME_BYTES + 1
    ));
    let mut max: &[u8] = &u32::MAX.to_le_bytes();
    assert!(matches!(
        read_frame(&mut max).await,
        Err(FrameError::TooLarge(_))
    ));
    let mut empty: &[u8] = &[0, 0, 0, 0];
    assert!(matches!(
        read_frame(&mut empty).await,
        Err(FrameError::Empty)
    ));
    let mut eof: &[u8] = &[];
    assert!(read_frame(&mut eof).await.unwrap().is_none());
    let mut truncated: &[u8] = &[5, 0, 0, 0, b'{'];
    assert!(read_frame(&mut truncated).await.unwrap().is_none());
}
