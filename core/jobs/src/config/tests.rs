use super::*;

#[test]
fn the_defaults_are_nine_gb_and_at_most_fifteen() {
    let config = Config::default();
    assert_eq!(config.memory_for(None), Ok(9 * GIB));
    assert_eq!(config.memory_for(Some(15 * GIB)), Ok(15 * GIB));
    assert!(config.memory_for(Some(15 * GIB + 1)).is_err());
    assert_eq!(Config::parse(""), Ok(config));
}

#[test]
fn a_file_changes_only_what_it_names() {
    let text = "# mine\nmem = 512M\n\npipe_wait = 2s # short\nmax_mem=1G\n";
    let wanted = Config {
        mem: 512 << 20,
        pipe_wait: Duration::from_secs(2),
        max_mem: GIB,
    };
    assert_eq!(Config::parse(text), Ok(wanted));
}

#[test]
fn a_wrong_line_is_refused_with_its_number() {
    for (text, place) in [
        ("mem = 9G\nmemory = 1G", "line 2: "),
        ("mem", "line 1: "),
        ("mem = 9", "line 1: "),
        ("mem = 0G", "line 1: "),
        ("large_places = 4", "line 1: "),
        ("pipe_wait = 15", "line 1: "),
        ("mem = 99999999999999G", "line 1: "),
        ("mem = 16G", "mem: "),
    ] {
        let error = Config::parse(text).expect_err(text);
        assert!(error.starts_with(place), "{text}: {error}");
    }
}
