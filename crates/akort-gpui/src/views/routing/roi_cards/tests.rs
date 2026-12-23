use super::roi_usage::tests::populated_usage;
use super::*;

fn populated_roi() -> v1::MissionRoiSummary {
    v1::MissionRoiSummary {
        observed_cost_micros: 56_450_000,
        coordinator_cost_micros: 8_180_000,
        routing_savings_micros: 17_830_000,
        paired_cost_micros: 56_450_000,
        context_counterfactual_low_micros: 60_000_000,
        context_counterfactual_mid_micros: 75_000_000,
        context_counterfactual_high_micros: 90_000_000,
        compactions_observed: 0,
        compactions_avoided_200k: 22,
        spec_catches: 3,
        spec_spend_micros: 520_000,
        repo_median_fix_round_micros: Some(3_510_000),
        repo_fix_round_sample_count: 7,
        paired_delta_review_savings_pct: Some(31.5),
        file_lock_conflicts_prevented: 4,
        stratified_first_pass_approve: vec![
            v1::StratifiedApprovalBucket {
                bucket_key: "4-10".to_owned(),
                planned_sample_count: 12,
                planned_first_pass_approves: 9,
                adhoc_sample_count: 3,
                adhoc_first_pass_approves: 1,
            },
            v1::StratifiedApprovalBucket {
                bucket_key: "1-3".to_owned(),
                planned_sample_count: 4,
                planned_first_pass_approves: 4,
                adhoc_sample_count: 2,
                adhoc_first_pass_approves: 0,
            },
        ],
        ..Default::default()
    }
}

#[test]
fn roi_cards_render_four_honest_cards_from_populated_summary() {
    let cards = roi_cards(Some(&populated_roi()), &populated_usage(), false);
    assert_eq!(
        cards.each_ref().map(|c| c.label),
        ["Tokens", "Spend", "Saved by routing", "Context and specs",]
    );
    assert_eq!(cards[0].value, "151.10M in · 1.90M out");
    assert_eq!(cards[0].sub, ["96% cached · 0 compactions observed"]);
    assert_eq!(cards[1].value, "$56.45");
    assert_eq!(cards[1].sub, ["Coordinator $8.18 (14%), agents $48.27"]);
    assert_eq!(cards[2].value, "$17.83 saved (24%)");
    assert_eq!(
        cards[2].sub,
        ["Compared with using the main model for everything"]
    );
    assert_eq!(cards[3].value, "3 spec catches ($0.52)");
    assert_eq!(
        cards[3].sub,
        [
            "22 compactions avoided (estimate)",
            "One long thread would cost 33% more (estimate)",
            "Median fix-round cost: $3.51 (7 measured)",
        ]
    );
}

#[test]
fn roi_cards_show_dash_for_missing_empty_and_single_model_data() {
    let no_data = ["—"; 4];
    for cards in [
        roi_cards(None, &UsageBreakdown::default(), false),
        roi_cards(
            Some(&v1::MissionRoiSummary::default()),
            &UsageBreakdown::default(),
            false,
        ),
    ] {
        assert_eq!(cards.each_ref().map(|c| c.value.as_str()), no_data);
    }

    let mut single_model = populated_roi();
    single_model.routing_savings_micros = 0;
    single_model.context_counterfactual_low_micros = 0;
    single_model.context_counterfactual_mid_micros = 0;
    single_model.context_counterfactual_high_micros = 0;
    single_model.compactions_avoided_200k = 0;
    let cards = roi_cards(Some(&single_model), &populated_usage(), false);
    assert_eq!(cards[1].value, "$56.45");
    assert_eq!(cards[2].value, "—");
    assert_eq!(
        cards[3].sub,
        ["Median fix-round cost: $3.51 (7 measured)"],
        "values without data are omitted"
    );
    let drawer = roi_drawer(Some(&single_model));
    assert!(drawer.counterfactuals.iter().all(|(_, v)| v == "—"));
}

#[test]
fn unmeasured_specs_and_an_unreported_coordinator_are_not_zero() {
    let only_cost = v1::MissionRoiSummary {
        observed_cost_micros: 8_420_000,
        ..Default::default()
    };
    let cards = roi_cards(Some(&only_cost), &populated_usage(), false);
    assert_eq!(cards[1].value, "$8.42");
    assert_eq!(cards[1].sub, ["Coordinator share not reported"]);
    assert_eq!(cards[3].value, "—");
    assert_eq!(cards[3].sub, ["No reviews or specs measured yet"]);
    let drawer = roi_drawer(Some(&only_cost));
    for label in ["Problems caught in specs", "Median fix-round cost"] {
        assert_eq!(lookup_in(&drawer, label), Some("—"), "{label}");
    }
}

fn savings_value(summary: &v1::MissionRoiSummary, usage: &UsageBreakdown, partial: bool) -> String {
    roi_cards(Some(summary), usage, partial)[2].value.clone()
}

#[test]
fn routing_savings_percent_divides_by_the_paired_root_cost() {
    // $17.83 saved against $56.45 paired spend: the same calls on the root model would cost $74.28.
    assert_eq!(
        savings_value(&populated_roi(), &populated_usage(), false),
        "$17.83 saved (24%)"
    );
    let mut costlier = populated_roi();
    costlier.observed_cost_micros = 25_000_000;
    costlier.paired_cost_micros = 25_000_000;
    costlier.routing_savings_micros = -5_000_000;
    assert_eq!(
        savings_value(&costlier, &populated_usage(), false),
        "$5.00 more (25%)"
    );
    let mut unpaired = populated_roi();
    unpaired.observed_cost_micros = 120_000_000;
    assert_eq!(
        savings_value(&unpaired, &populated_usage(), false),
        "$17.83 saved (24%)",
        "spend without a root-model price stays out of the denominator"
    );
    let mut zero = populated_roi();
    zero.routing_savings_micros = 0;
    assert_eq!(savings_value(&zero, &populated_usage(), false), "—");
}

#[test]
fn routing_savings_percent_ignores_client_usage_paging() {
    assert_eq!(
        savings_value(&populated_roi(), &UsageBreakdown::default(), true),
        savings_value(&populated_roi(), &populated_usage(), false),
    );
}

#[test]
fn roi_cards_label_partial_usage_on_the_token_and_spend_cards() {
    let partial = roi_cards(Some(&populated_roi()), &populated_usage(), true);
    assert_eq!(
        partial[0].sub.last().map(String::as_str),
        Some("This thread, still loading")
    );
    assert_eq!(
        partial[1].sub.last().map(String::as_str),
        Some("This thread, still loading")
    );
    let complete = roi_cards(Some(&populated_roi()), &populated_usage(), false);
    assert_eq!(complete[0].sub.len(), 1);
    assert_eq!(complete[1].sub.len(), 1);
    let no_usage = roi_cards(None, &UsageBreakdown::default(), true);
    assert!(
        no_usage
            .iter()
            .all(|c| c.sub.iter().all(|l| !l.contains("still loading")))
    );
}

#[test]
fn roi_drawer_shows_counterfactual_range_and_gates_strata_on_sample_size() {
    let drawer = roi_drawer(Some(&populated_roi()));
    assert_eq!(
        drawer.counterfactuals,
        [
            ("Compacting at 200K tokens (low)", "$60.00".to_owned()),
            ("Growing to 367K tokens (middle)", "$75.00".to_owned()),
            ("Using a 1M window (high)", "$90.00".to_owned()),
        ]
    );
    let lookup = |label: &str| {
        drawer
            .guardrails
            .iter()
            .find(|(l, _)| l == label)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(
        lookup("Saved by reviewing only changes"),
        Some("31.5% (paired)")
    );
    assert_eq!(lookup("File conflicts prevented"), Some("4"));
    assert_eq!(
        lookup("Approved on first review, 4-10 files"),
        Some("Planned 9/12, ad-hoc —")
    );
    assert_eq!(lookup("Approved on first review, 1-3 files"), None);

    let empty = roi_drawer(None);
    assert_eq!(
        lookup_in(&empty, "Approved on first review"),
        Some("— (needs n ≥ 10 per side)")
    );
    assert!(empty.guardrails.iter().all(|(_, v)| v.starts_with('—')));
}

fn lookup_in<'a>(drawer: &'a RoiDrawer, label: &str) -> Option<&'a str> {
    drawer
        .guardrails
        .iter()
        .find(|(l, _)| l == label)
        .map(|(_, v)| v.as_str())
}
