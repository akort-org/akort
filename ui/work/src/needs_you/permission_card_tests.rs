use super::{approval_scope_label, has_provider_request_ref};
use crate::v1;

#[test]
fn provider_request_ref_requires_non_empty_value() {
    let none = v1::ApprovalBody::default();
    assert!(!has_provider_request_ref(&none));

    let empty = v1::ApprovalBody {
        provider_request_ref: Some(String::new()),
        ..Default::default()
    };
    assert!(!has_provider_request_ref(&empty));

    let present = v1::ApprovalBody {
        provider_request_ref: Some("ask-1".to_owned()),
        ..Default::default()
    };
    assert!(has_provider_request_ref(&present));
}

#[test]
fn approval_scope_label_uses_tool_name_or_falls_back_to_this() {
    let with_tool = |summary: &str| v1::ApprovalBody {
        summary: summary.to_owned(),
        provider_request_ref: Some("ask-1".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        approval_scope_label(&with_tool("Allow Bash?")),
        "Always allow Bash in this session"
    );
    assert_eq!(
        approval_scope_label(&with_tool("Allow map snapshots?")),
        "Always allow map snapshots in this session"
    );
    assert_eq!(
        approval_scope_label(&with_tool("Run cargo test")),
        "Always allow this in this session"
    );
    assert_eq!(
        approval_scope_label(&with_tool("")),
        "Always allow this in this session"
    );
    assert_eq!(
        approval_scope_label(&with_tool("Allow ?")),
        "Always allow this in this session"
    );
}
