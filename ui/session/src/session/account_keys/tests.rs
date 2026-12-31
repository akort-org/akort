use super::*;

fn key(text: &str) -> Option<AccountKey> {
    AccountKey::from_clipboard(ClipboardItem::new_string(text.to_owned()))
}

#[test]
fn a_key_is_the_copied_text_without_the_space_around_it() {
    let plain = key("sk-one").expect("a key");
    assert!(plain.same_as(&key("  sk-one\n").expect("a key")));
    assert!(plain.same_as(&plain.duplicate()));
    assert!(!plain.same_as(&key("sk-two").expect("a key")));
    assert!(key(" \n").is_none());
    let nothing = ClipboardItem {
        entries: Vec::new(),
    };
    assert!(AccountKey::from_clipboard(nothing).is_none());
}

#[test]
fn the_hosts_reason_is_shown_without_the_error_around_it() {
    let reason = "the client key must differ from the management key";
    let refused = format!("account source field secret is invalid: {reason}");
    assert_eq!(host_text(&ClientError::InvalidArgument(refused)), reason);
    let busy = "account claude-a is being moved";
    assert_eq!(host_text(&ClientError::InvalidPageCut(busy.into())), busy);
}

#[test]
fn a_refused_reconnect_says_what_to_do_next() {
    let refused = |code: v1::IssueCode| {
        reconnect_answer(&v1::Receipt {
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: Some(v1::Issue {
                code: Some(code as i32),
                ..Default::default()
            }),
            ..Default::default()
        })
    };
    let text = |text: &str| Err(text.to_owned());
    assert_eq!(refused(v1::IssueCode::GateBlocked), text(STILL_REJECTED));
    assert_eq!(refused(v1::IssueCode::Unsupported), text(PROXY_SILENT));
    assert_eq!(
        refused(v1::IssueCode::RevisionConflict),
        text(ACCOUNT_CHANGED)
    );
    let completed = v1::Receipt {
        phase: Some(v1::ReceiptPhase::Completed as i32),
        ..Default::default()
    };
    assert_eq!(reconnect_answer(&completed), Ok(()));
}
