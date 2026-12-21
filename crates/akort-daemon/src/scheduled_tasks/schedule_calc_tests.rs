use super::*;
use v1::scheduled_task_trigger::Kind;

fn utc_ms(year: i16, month: i8, day: i8, hour: i8, minute: i8, second: i8) -> i64 {
    DateTime::new(year, month, day, hour, minute, second, 0)
        .expect("valid utc datetime")
        .to_zoned(TimeZone::UTC)
        .expect("valid utc zoned")
        .timestamp()
        .as_millisecond()
}

fn cron_trigger(expression: &str, timezone: &str) -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(Kind::Cron(v1::CronTrigger {
            expression: expression.to_owned(),
            timezone: timezone.to_owned(),
        })),
    }
}

fn fixed_trigger(
    time_of_day: &str,
    weekdays: Vec<u32>,
    timezone: &str,
) -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(Kind::FixedTime(v1::FixedTimeTrigger {
            time_of_day: time_of_day.to_owned(),
            weekdays,
            timezone: timezone.to_owned(),
        })),
    }
}

fn interval_trigger(every_ms: u64) -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(Kind::Interval(v1::IntervalTrigger { every_ms })),
    }
}

fn once_trigger(run_at_ms: i64) -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(Kind::Once(v1::OnceTrigger { run_at_ms })),
    }
}

#[test]
fn interval_validates_minimum_and_advances() {
    let now = utc_ms(2026, 6, 1, 12, 0, 0);
    assert!(matches!(
        validate_trigger(&interval_trigger(59_999), now, true),
        Err(ScheduleError::InvalidInterval(_))
    ));
    assert!(matches!(
        validate_trigger(&interval_trigger(0), now, true),
        Err(ScheduleError::InvalidInterval(_))
    ));
    assert!(matches!(
        validate_trigger(&interval_trigger(u64::MAX), now, true),
        Err(ScheduleError::InvalidInterval(_))
    ));
    validate_trigger(&interval_trigger(60_000), now, true).expect("min interval valid");
    assert_eq!(
        next_run_after_ms(&interval_trigger(300_000), now).unwrap(),
        Some(now + 300_000)
    );
}

#[test]
fn once_rejects_past_when_required_and_returns_none_after() {
    let now = utc_ms(2026, 6, 1, 12, 0, 0);
    assert!(matches!(
        validate_trigger(&once_trigger(now), now, true),
        Err(ScheduleError::PastOnceTrigger)
    ));
    assert!(matches!(
        validate_trigger(&once_trigger(now - 1), now, true),
        Err(ScheduleError::PastOnceTrigger)
    ));
    validate_trigger(&once_trigger(now - 1), now, false).expect("past allowed when disabled");
    validate_trigger(&once_trigger(now + 1), now, true).expect("future once valid");
    assert_eq!(
        next_run_after_ms(&once_trigger(now + 5_000), now).unwrap(),
        Some(now + 5_000)
    );
    assert_eq!(next_run_after_ms(&once_trigger(now), now).unwrap(), None);
}

#[test]
fn cron_steps_ranges_lists_and_dow_seven() {
    let base = utc_ms(2026, 6, 1, 12, 0, 0);
    assert_eq!(
        next_run_after_ms(&cron_trigger("*/15 * * * *", "UTC"), base).unwrap(),
        Some(utc_ms(2026, 6, 1, 12, 15, 0))
    );
    assert_eq!(
        next_run_after_ms(&cron_trigger("5-25/10 12 * * *", ""), base).unwrap(),
        Some(utc_ms(2026, 6, 1, 12, 5, 0))
    );
    assert_eq!(
        next_run_after_ms(
            &cron_trigger("5-25/10 12 * * *", ""),
            utc_ms(2026, 6, 1, 12, 5, 0)
        )
        .unwrap(),
        Some(utc_ms(2026, 6, 1, 12, 15, 0))
    );
    assert_eq!(
        next_run_after_ms(&cron_trigger("1,15 12 * * *", "UTC"), base).unwrap(),
        Some(utc_ms(2026, 6, 1, 12, 1, 0))
    );
    let sun_0 = next_run_after_ms(&cron_trigger("0 9 * * 0", "UTC"), base).unwrap();
    let sun_7 = next_run_after_ms(&cron_trigger("0 9 * * 7", "UTC"), base).unwrap();
    assert_eq!(sun_0, Some(utc_ms(2026, 6, 7, 9, 0, 0)));
    assert_eq!(sun_7, sun_0);
    assert_eq!(
        next_run_after_ms(&cron_trigger("0 8 * * 5-7", "UTC"), base).unwrap(),
        Some(utc_ms(2026, 6, 5, 8, 0, 0))
    );
}

#[test]
fn cron_vixie_dom_dow_union_and_stepped_wildcard_semantics() {
    // 2026-06-01 is Monday; 2026-06-03 is Wednesday; 2026-06-08 is Monday (even); 2026-06-15 is Monday (odd).
    let base = utc_ms(2026, 6, 1, 10, 0, 0);
    // Neither wildcard -> OR semantics: whichever comes first.
    assert_eq!(
        next_run_after_ms(&cron_trigger("0 9 15 * 3", "UTC"), base).unwrap(),
        Some(utc_ms(2026, 6, 3, 9, 0, 0))
    );
    assert_eq!(
        next_run_after_ms(
            &cron_trigger("0 9 15 * 3", "UTC"),
            utc_ms(2026, 6, 10, 9, 0, 0)
        )
        .unwrap(),
        Some(utc_ms(2026, 6, 15, 9, 0, 0))
    );
    assert_eq!(
        next_run_after_ms(&cron_trigger("0 9 15 * 1", "UTC"), base).unwrap(),
        Some(utc_ms(2026, 6, 8, 9, 0, 0))
    );
    // Stepped wildcard dom (*/2) + restricted dow (1) -> AND semantics: odd Mondays only (June 15, NOT June 3).
    assert_eq!(
        next_run_after_ms(&cron_trigger("0 9 */2 * 1", "UTC"), base).unwrap(),
        Some(utc_ms(2026, 6, 15, 9, 0, 0))
    );
    // Restricted dom (1) + stepped wildcard dow (*/2 = Sun/Tue/Thu/Sat) -> AND semantics: 2026-08-01 (Sat).
    assert_eq!(
        next_run_after_ms(&cron_trigger("0 9 1 * */2", "UTC"), base).unwrap(),
        Some(utc_ms(2026, 8, 1, 9, 0, 0))
    );
    // Pure wildcard on one side -> AND semantics.
    assert_eq!(
        next_run_after_ms(&cron_trigger("0 9 * * 1", "UTC"), base).unwrap(),
        Some(utc_ms(2026, 6, 8, 9, 0, 0))
    );
    assert_eq!(
        next_run_after_ms(&cron_trigger("0 9 15 * *", "UTC"), base).unwrap(),
        Some(utc_ms(2026, 6, 15, 9, 0, 0))
    );
}

#[test]
fn cron_leap_year_feb_29_and_impossible_date_rejected() {
    let base = utc_ms(2026, 3, 1, 0, 0, 0);
    assert_eq!(
        next_run_after_ms(&cron_trigger("0 0 29 2 *", "UTC"), base).unwrap(),
        Some(utc_ms(2028, 2, 29, 0, 0, 0))
    );
    assert!(matches!(
        validate_trigger(&cron_trigger("0 0 31 2 *", "UTC"), base, true),
        Err(ScheduleError::UnreachableSchedule)
    ));
    assert!(matches!(
        validate_trigger(&cron_trigger("0 0 31 4 *", "UTC"), base, true),
        Err(ScheduleError::UnreachableSchedule)
    ));
}

#[test]
fn cron_rejects_invalid_syntax() {
    let now = utc_ms(2026, 6, 1, 12, 0, 0);
    for bad in [
        "",
        "* * * *",
        "* * * * * *",
        "*/0 * * * *",
        "0-30/0 * * * *",
        "30-10 * * * *",
        "60 * * * *",
        "* 24 * * *",
        "* * 0 * *",
        "* * 32 * *",
        "* * * 0 *",
        "* * * 13 *",
        "* * * * 8",
        "1, * * * *",
        "5/10 * * * *",
        "abc * * * *",
        "0 0 * * * extra",
    ] {
        assert!(
            validate_trigger(&cron_trigger(bad, "UTC"), now, true).is_err(),
            "expected invalid cron: {bad:?}"
        );
    }
    assert!(matches!(
        validate_trigger(&cron_trigger("* * * * *", "Mars/Olympus"), now, true),
        Err(ScheduleError::InvalidTimezone(_))
    ));
    let long_tz = "A".repeat(akort_proto::MAX_SCHEDULE_TIMEZONE_BYTES + 1);
    assert!(matches!(
        validate_trigger(&cron_trigger("* * * * *", &long_tz), now, true),
        Err(ScheduleError::InvalidTimezone(_))
    ));
}

#[test]
fn cron_and_fixed_time_handle_iana_dst_transitions() {
    let ny = parse_timezone("America/New_York").unwrap();
    // Sanity-check candidate resolver on gap (1 shifted instant) vs fold (2 instants).
    assert_eq!(
        resolve_local_candidates_ms(&ny, Date::new(2026, 3, 8).unwrap(), 2, 30).unwrap(),
        (utc_ms(2026, 3, 8, 7, 30, 0), None)
    );
    assert_eq!(
        resolve_local_candidates_ms(&ny, Date::new(2026, 11, 1).unwrap(), 1, 30).unwrap(),
        (
            utc_ms(2026, 11, 1, 5, 30, 0),
            Some(utc_ms(2026, 11, 1, 6, 30, 0))
        )
    );

    // Spring forward 2026-03-08: 02:00 EST -> 03:00 EDT (07:00Z); 02:30 shifts to 03:30 EDT (07:30Z).
    let before_spring = utc_ms(2026, 3, 8, 6, 59, 0);
    let during_spring = utc_ms(2026, 3, 8, 7, 10, 0);
    let after_spring = utc_ms(2026, 3, 8, 7, 30, 0);
    for trigger in [
        fixed_trigger("02:30", vec![], "America/New_York"),
        cron_trigger("30 2 * * *", "America/New_York"),
    ] {
        assert_eq!(
            next_run_after_ms(&trigger, before_spring).unwrap(),
            Some(utc_ms(2026, 3, 8, 7, 30, 0))
        );
        assert_eq!(
            next_run_after_ms(&trigger, during_spring).unwrap(),
            Some(utc_ms(2026, 3, 8, 7, 30, 0))
        );
        assert_eq!(
            next_run_after_ms(&trigger, after_spring).unwrap(),
            Some(utc_ms(2026, 3, 9, 6, 30, 0))
        );
    }

    // Fall back 2026-11-01: 01:00..=01:59 repeats (05:00Z..=05:59Z EDT, then 06:00Z..=06:59Z EST).
    let end_first_hour = utc_ms(2026, 11, 1, 5, 59, 0);
    assert_eq!(
        next_run_after_ms(
            &cron_trigger("* * * * *", "America/New_York"),
            end_first_hour
        )
        .unwrap(),
        Some(utc_ms(2026, 11, 1, 6, 0, 0))
    );
    let second_half = utc_ms(2026, 11, 1, 6, 15, 0);
    assert_eq!(
        next_run_after_ms(&cron_trigger("* * * * *", "America/New_York"), second_half).unwrap(),
        Some(utc_ms(2026, 11, 1, 6, 16, 0))
    );
    let end_second_hour = utc_ms(2026, 11, 1, 6, 59, 0);
    assert_eq!(
        next_run_after_ms(
            &cron_trigger("* * * * *", "America/New_York"),
            end_second_hour
        )
        .unwrap(),
        Some(utc_ms(2026, 11, 1, 7, 0, 0))
    );

    // Specific cron during fold hits both 01:30 EDT (05:30Z) and 01:30 EST (06:30Z) in UTC order.
    let before_fold = utc_ms(2026, 11, 1, 5, 0, 0);
    let cron_130 = cron_trigger("30 1 * * *", "America/New_York");
    assert_eq!(
        next_run_after_ms(&cron_130, before_fold).unwrap(),
        Some(utc_ms(2026, 11, 1, 5, 30, 0))
    );
    assert_eq!(
        next_run_after_ms(&cron_130, utc_ms(2026, 11, 1, 5, 30, 0)).unwrap(),
        Some(utc_ms(2026, 11, 1, 6, 30, 0))
    );
    assert_eq!(
        next_run_after_ms(&cron_130, utc_ms(2026, 11, 1, 6, 30, 0)).unwrap(),
        Some(utc_ms(2026, 11, 2, 6, 30, 0))
    );

    // Daily FixedTime during fold fires once on the earlier offset (05:30Z), then next day (06:30Z).
    let fixed_130 = fixed_trigger("01:30", vec![], "America/New_York");
    let first_occ = next_run_after_ms(&fixed_130, before_fold).unwrap();
    assert_eq!(first_occ, Some(utc_ms(2026, 11, 1, 5, 30, 0)));
    assert_eq!(
        next_run_after_ms(&fixed_130, first_occ.unwrap()).unwrap(),
        Some(utc_ms(2026, 11, 2, 6, 30, 0))
    );
    assert_eq!(
        next_run_after_ms(&fixed_130, utc_ms(2026, 11, 1, 6, 0, 0)).unwrap(),
        Some(utc_ms(2026, 11, 2, 6, 30, 0))
    );
}

#[test]
fn fixed_time_weekdays_bounds_and_canonicalization() {
    let mon_morning = utc_ms(2026, 6, 1, 8, 0, 0);
    assert_eq!(
        next_run_after_ms(&fixed_trigger("09:30", vec![3, 5], "UTC"), mon_morning).unwrap(),
        Some(utc_ms(2026, 6, 3, 9, 30, 0))
    );
    assert_eq!(
        next_run_after_ms(&fixed_trigger("08:00", vec![1], "UTC"), mon_morning).unwrap(),
        Some(utc_ms(2026, 6, 8, 8, 0, 0))
    );
    for bad_tod in ["9:30", "24:00", "12:60", "12:3", "ab:cd", "12:00:00", ""] {
        assert!(
            validate_trigger(&fixed_trigger(bad_tod, vec![], "UTC"), mon_morning, true).is_err(),
            "expected invalid time_of_day: {bad_tod:?}"
        );
    }
    assert!(matches!(
        validate_trigger(&fixed_trigger("09:00", vec![7], "UTC"), mon_morning, true),
        Err(ScheduleError::InvalidFixedTime(_))
    ));
    // Oversized weekday lists (> MAX_SCHEDULE_WEEKDAYS) are rejected even with duplicates.
    let mut oversized = fixed_trigger("09:00", vec![1, 1, 1, 1, 1, 1, 1, 1], "UTC");
    assert!(matches!(
        canonicalize_trigger(&mut oversized),
        Err(ScheduleError::InvalidFixedTime(_))
    ));
    assert!(matches!(
        validate_trigger(&oversized, mon_morning, true),
        Err(ScheduleError::InvalidFixedTime(_))
    ));
    // Valid unsorted/duplicate weekday lists <= 7 canonicalize to sorted & deduplicated.
    let mut duped = fixed_trigger("09:00", vec![5, 1, 3, 1, 5], "UTC");
    canonicalize_trigger(&mut duped).expect("canonicalize valid weekdays");
    match duped.kind {
        Some(Kind::FixedTime(ft)) => assert_eq!(ft.weekdays, vec![1, 3, 5]),
        other => panic!("unexpected trigger kind: {other:?}"),
    }
}
