//! Safe primary action selection for Decision and ActionPrompt requests.

use super::*;

#[test]
fn safe_primary_action_matches_decision_and_action_prompt_only() {
    let decision = make_request(
        "d1",
        None,
        true,
        1,
        Some(Body::Decision(v1::DecisionBody {
            question: "Pick".to_owned(),
            options: vec![
                v1::DecisionOption {
                    option_key: "a".to_owned(),
                    label: "Option A".to_owned(),
                    recommended: false,
                },
                v1::DecisionOption {
                    option_key: "b".to_owned(),
                    label: "  Every 5s  ".to_owned(),
                    recommended: true,
                },
            ],
        })),
    );
    assert_eq!(
        safe_primary_action(&decision),
        Some(RequestPrimaryAction::DecisionOption {
            option_key: "b".to_owned(),
            label: "Every 5s".to_owned(),
        })
    );

    let unrecommended = make_request(
        "d2",
        None,
        true,
        1,
        Some(Body::Decision(v1::DecisionBody {
            options: vec![v1::DecisionOption {
                option_key: "a".to_owned(),
                label: "Option A".to_owned(),
                recommended: false,
            }],
            ..Default::default()
        })),
    );
    assert_eq!(safe_primary_action(&unrecommended), None);

    let blank_recommended = make_request(
        "d3",
        None,
        true,
        1,
        Some(Body::Decision(v1::DecisionBody {
            options: vec![v1::DecisionOption {
                option_key: "a".to_owned(),
                label: "   ".to_owned(),
                recommended: true,
            }],
            ..Default::default()
        })),
    );
    assert_eq!(safe_primary_action(&blank_recommended), None);

    let single_primary = prompt_action(
        "ok",
        "Retry",
        Some(v1::PromptActionStyle::Primary),
        Some(Behavior::Resolve(true)),
    );
    let secondary = prompt_action(
        "alt",
        "Skip",
        Some(v1::PromptActionStyle::Secondary),
        Some(Behavior::Resolve(true)),
    );
    let danger = prompt_action(
        "wipe",
        "Delete",
        Some(v1::PromptActionStyle::Danger),
        Some(Behavior::Resolve(true)),
    );
    let nav = prompt_action(
        "open",
        "Settings",
        Some(v1::PromptActionStyle::Primary),
        Some(Behavior::NavigateRoute("settings:app".to_owned())),
    );
    let unknown_style = prompt_action("unk", "Go", None, Some(Behavior::Resolve(true)));

    let ap_primary = make_request(
        "p1",
        None,
        false,
        1,
        Some(prompt_body(
            v1::PromptSurface::NeedsYou,
            vec![single_primary.clone(), secondary.clone(), nav.clone()],
        )),
    );
    assert_eq!(
        safe_primary_action(&ap_primary),
        Some(RequestPrimaryAction::ActionPrompt(single_primary.clone()))
    );

    let ap_single_secondary = make_request(
        "p2",
        None,
        false,
        1,
        Some(prompt_body(
            v1::PromptSurface::NeedsYou,
            vec![secondary.clone(), nav],
        )),
    );
    assert_eq!(
        safe_primary_action(&ap_single_secondary),
        Some(RequestPrimaryAction::ActionPrompt(secondary.clone()))
    );

    let ap_ambiguous = make_request(
        "p3",
        None,
        false,
        1,
        Some(prompt_body(
            v1::PromptSurface::NeedsYou,
            vec![single_primary.clone(), single_primary],
        )),
    );
    assert_eq!(safe_primary_action(&ap_ambiguous), None);

    let ap_danger = make_request(
        "p4",
        None,
        false,
        1,
        Some(prompt_body(v1::PromptSurface::NeedsYou, vec![danger])),
    );
    assert_eq!(safe_primary_action(&ap_danger), None);

    let ap_unknown_style = make_request(
        "p5",
        None,
        false,
        1,
        Some(prompt_body(
            v1::PromptSurface::NeedsYou,
            vec![unknown_style],
        )),
    );
    assert_eq!(safe_primary_action(&ap_unknown_style), None);

    for body in [
        Body::Approval(v1::ApprovalBody::default()),
        Body::Grant(v1::GrantBody::default()),
        Body::FailedCi(v1::FailedCiBody::default()),
        Body::Escalation(v1::EscalationBody::default()),
        Body::ModelApproval(v1::ModelApprovalBody::default()),
        Body::BrowserOrigin(v1::BrowserOriginApprovalBody::default()),
    ] {
        let req = make_request("other", None, true, 1, Some(body));
        assert_eq!(safe_primary_action(&req), None);
    }
    assert_eq!(
        safe_primary_action(&make_request("none", None, true, 1, None)),
        None
    );
}

#[test]
fn primary_resolve_action_returns_none_for_secondary_and_ghost_without_primary() {
    let prompt = v1::ActionPromptBody {
        title: "Choose a browser tab to attach".to_owned(),
        surface: Some(v1::PromptSurface::NeedsYou as i32),
        actions: vec![
            prompt_action(
                "tab-1",
                "Attach tab",
                Some(v1::PromptActionStyle::Secondary),
                Some(Behavior::Resolve(true)),
            ),
            prompt_action(
                "skip",
                "Continue without browser",
                Some(v1::PromptActionStyle::Ghost),
                Some(Behavior::Resolve(true)),
            ),
        ],
        ..Default::default()
    };

    assert_eq!(primary_resolve_action(&prompt), None);
    let req = make_request("p-tabs", None, false, 1, Some(Body::ActionPrompt(prompt)));
    assert_eq!(safe_primary_action(&req), None);
}
