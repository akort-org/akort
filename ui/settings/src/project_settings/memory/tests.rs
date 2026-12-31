use akort_ui_kit::components::Tone;

use super::{
    format_mib_as_gb, memory_high_problem, memory_max_problem, memory_state_text, parse_limit_gb,
};
use crate::project_settings::{ProjectSettingsDraft, build_settings_patch, draft};
use crate::v1;

#[test]
fn gb_parses_with_one_decimal_and_round_trips_through_mib() {
    assert_eq!(parse_limit_gb(""), Ok(0));
    assert_eq!(parse_limit_gb("   "), Ok(0));
    assert_eq!(parse_limit_gb("1"), Ok(1024));
    assert_eq!(parse_limit_gb("26"), Ok(26 * 1024));
    assert_eq!(parse_limit_gb("26.5"), Ok(26 * 1024 + 512));
    assert_eq!(parse_limit_gb("2.1"), Ok(2150));

    assert_eq!(format_mib_as_gb(0), "");
    assert_eq!(format_mib_as_gb(1024), "1");
    assert_eq!(format_mib_as_gb(26 * 1024), "26");
    assert_eq!(format_mib_as_gb(26 * 1024 + 512), "26.5");
    assert_eq!(format_mib_as_gb(2150), "2.1");

    for tenths in 10..=640 {
        let input = if tenths % 10 == 0 {
            format!("{}", tenths / 10)
        } else {
            format!("{}.{}", tenths / 10, tenths % 10)
        };
        let mib = parse_limit_gb(&input).expect("valid tenth");
        assert_eq!(format_mib_as_gb(mib), input);
    }

    for bad in ["0", "0.0", "-4", "26.25", "abc", "26.", ".5", "1.2.3"] {
        assert!(parse_limit_gb(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn inline_validation_uses_shared_rules() {
    assert_eq!(memory_max_problem(""), None);
    assert_eq!(memory_max_problem("1"), None);
    assert_eq!(
        memory_max_problem("0.5").as_deref(),
        Some("Memory limit must be at least 1 GB.")
    );
    assert_eq!(memory_high_problem("", "10"), None);
    assert_eq!(memory_high_problem("26", ""), None);
    assert_eq!(memory_high_problem("26", "24"), None);
    assert_eq!(
        memory_high_problem("26", "26.5").as_deref(),
        Some("Slow down at cannot be higher than the memory limit.")
    );
}

#[test]
fn name_and_memory_go_into_one_patch_and_clearing_clears_both() {
    let mut d = ProjectSettingsDraft::default();
    draft::hydrate_draft(
        &mut d,
        "p-1",
        "Atlas",
        3,
        Some(&v1::ProjectSettings {
            memory_max_mib: 0,
            memory_high_mib: 0,
            ..Default::default()
        }),
    );

    d.name = "Harbor".to_owned();
    d.memory_max = "26".to_owned();
    d.memory_high = "24.5".to_owned();
    d.sync_dirty_flags();

    let patch = build_settings_patch(&d)
        .expect("valid")
        .expect("dirty patch");
    assert_eq!(patch.name.as_deref(), Some("Harbor"));
    assert_eq!(patch.memory_max_mib, Some(26 * 1024));
    assert_eq!(patch.memory_high_mib, Some(24 * 1024 + 512));

    // Hydrate with stored limits, then clear memory_max; untouched name is None.
    draft::hydrate_draft(
        &mut d,
        "p-1",
        "Harbor",
        4,
        Some(&v1::ProjectSettings {
            memory_max_mib: 26 * 1024,
            memory_high_mib: 24 * 1024,
            ..Default::default()
        }),
    );
    d.memory_max.clear();
    d.sync_dirty_flags();
    let clear = build_settings_patch(&d)
        .expect("valid clear")
        .expect("dirty clear");
    assert_eq!(clear.name, None);
    assert_eq!(clear.memory_max_mib, Some(0));
    assert_eq!(clear.memory_high_mib, None);
}

#[test]
fn each_limit_state_renders_expected_text() {
    let row = |state: v1::LimitState, max_gb: Option<u64>, detail: &str| v1::ProjectMemory {
        project_id: "p-1".to_owned(),
        used_bytes: 0,
        max_bytes: max_gb.map(|g| g << 30),
        high_bytes: None,
        state: Some(state as i32),
        detail: detail.to_owned(),
    };

    assert_eq!(
        memory_state_text(Some(&row(v1::LimitState::None, None, "")), 0),
        None
    );
    assert_eq!(
        memory_state_text(Some(&row(v1::LimitState::Applied, Some(26), "")), 26 * 1024),
        Some((Tone::Positive, "Limited to 26 GB.".to_owned()))
    );
    assert_eq!(
        memory_state_text(Some(&row(v1::LimitState::Capped, Some(26), "")), 26 * 1024),
        Some((
            Tone::Warn,
            "Limited to 26 GB. Protected from other projects once its running agents have stopped."
                .to_owned()
        ))
    );
    assert_eq!(
        memory_state_text(
            Some(&row(v1::LimitState::WaitingForAgents, Some(26), "")),
            0
        ),
        Some((
            Tone::Warn,
            "Removing the limit once its running agents have stopped.".to_owned()
        ))
    );
    assert_eq!(
        memory_state_text(
            Some(&row(v1::LimitState::WaitingForAgents, Some(26), "")),
            20 * 1024
        ),
        Some((
            Tone::Warn,
            "Waiting for running agents to stop before applying the new limit.".to_owned()
        ))
    );
    assert_eq!(
        memory_state_text(
            Some(&row(v1::LimitState::WaitingForMemory, Some(26), "")),
            20 * 1024
        ),
        Some((
            Tone::Warn,
            "Waiting for memory use to drop before lowering the limit.".to_owned()
        ))
    );
    assert_eq!(
        memory_state_text(
            Some(&row(
                v1::LimitState::Failed,
                Some(26),
                "systemctl set-property failed"
            )),
            26 * 1024
        ),
        Some((
            Tone::Danger,
            "Memory limit could not be applied: systemctl set-property failed".to_owned()
        ))
    );
}
