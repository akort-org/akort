use super::*;

fn blockers(id: &str) -> v1::Ref {
    v1::Ref {
        kind: DESIGN_VERIFICATION_BUDGET.into(),
        id: id.into(),
        ..Default::default()
    }
}

#[test]
fn nodes_over_budget_are_named_beside_the_launch_count() {
    let accepted = name_over_budget(Accepted::intent(3, None), blockers(r#"["n4","n5"]"#), 2);
    assert_eq!(accepted.phase, Some(v1::ReceiptPhase::Accepted));
    assert_eq!(accepted.revision, 3);
    let issue = accepted.issue.expect("issue");
    assert_eq!(issue.code, Some(IssueCode::GateBlocked as i32));
    assert_eq!(issue.blockers, Some(blockers(r#"["n4","n5"]"#)));
    assert_eq!(issue.blocker_count, Some(2));
}

#[test]
fn a_run_within_budget_carries_no_issue() {
    let accepted = name_over_budget(Accepted::intent(3, None), blockers(""), 0);
    assert_eq!(accepted.issue, None);
}

#[test]
fn node_ids_survive_the_blocker_whatever_they_contain() {
    let ids = ["a,b", "c\"d", "[e]", ""].map(str::to_owned);
    assert_eq!(decode_node_ids(&encode_node_ids(&ids)).expect("ids"), ids);
    assert_eq!(
        encode_node_ids(&["n4".to_owned(), "n5".to_owned()]),
        r#"["n4","n5"]"#
    );
    assert!(decode_node_ids("n4,n5").is_err());
}
