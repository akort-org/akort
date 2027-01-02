// SPDX-License-Identifier: AGPL-3.0-only

use std::time::{Duration, UNIX_EPOCH};

use crate::time::{of_file, parse};

#[test]
fn every_spelling_of_a_time_gives_the_same_moment() {
    for raw in [
        "2026-04-01T10:11:12.345Z",
        "2026-04-01T12:11:12.345+02:00",
        "2026-04-01 10:11:12.345",
        "2026-04-01T10:11:12.345",
        " 1775038272345 ",
    ] {
        assert_eq!(parse(raw), Some(1_775_038_272_345), "{raw}");
    }
    for raw in ["2026-04-01 10:11:12", "2026-04-01T10:11:12", "1775038272"] {
        assert_eq!(parse(raw), Some(1_775_038_272_000), "{raw}");
    }
    assert_eq!(parse("2026-04-01"), Some(1_775_001_600_000));
}

#[test]
fn what_no_timestamp_can_hold_is_no_time() {
    for raw in [
        "",
        "soon",
        "0",
        "-5",
        "253402300800000",
        "9223372036854775807",
        "2026-13-01",
    ] {
        assert_eq!(parse(raw), None, "{raw}");
    }
    let of = |ms| of_file(UNIX_EPOCH + Duration::from_millis(ms));
    assert_eq!(of(1_775_038_272_345), Some(1_775_038_272_345));
    assert_eq!(of(0), None);
    assert_eq!(of(253_402_300_800_000), None);
    assert_eq!(of_file(UNIX_EPOCH - Duration::from_secs(1)), None);
}
