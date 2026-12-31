use std::ffi::OsStr;

use super::super::probe::tests::fake_tools;
use super::*;

fn placement() -> Placement {
    Placement {
        slice: "akort0-p1.slice".to_owned(),
        unit: "akort0-a2-3.scope".to_owned(),
    }
}

fn unit(prefix: &LaunchPrefix) -> String {
    let argv = prefix.argv.iter().filter_map(|arg| arg.to_str());
    argv.filter_map(|arg| arg.strip_prefix("--unit=")).collect()
}

#[test]
fn the_prefix_is_the_exact_launcher() {
    let prefix = LaunchPrefix::new(&fake_tools(), &placement());
    let script = r#"g=/sys/fs/cgroup$(/t/sed -n "s/^0:://p" /proc/self/cgroup)
/t/mkdir "$g/main" && echo 0 >"$g/main/cgroup.procs" && echo "+memory" >"$g/cgroup.subtree_control" || exit 94
unset XDG_RUNTIME_DIR; exec "$@""#;
    let expected = [
        "/t/systemd-run",
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "--expand-environment=no",
        "--slice=akort0-p1.slice",
        "--unit=akort0-a2-3.scope",
        "--description=akort0-a2-3.scope",
        "-p",
        "Delegate=yes",
        "-p",
        "OOMPolicy=continue",
        "--",
        "/t/sh",
        "-c",
        script,
        "sh",
    ];
    assert_eq!(prefix.argv, expected.map(OsStr::new));
    let env = ("XDG_RUNTIME_DIR", "/run/user/7");
    let env = (OsString::from(env.0), OsString::from(env.1));
    assert_eq!(prefix.env, vec![env]);
}

#[test]
fn a_launch_without_a_permit_is_refused() {
    let placements = Placements::new(Some(fake_tools()));
    assert!(placements.take("a").is_err());
    let grant = placements.grant("a", Some(placement())).unwrap();
    assert!(placements.take("a").unwrap().is_some());
    assert!(placements.take("b").is_err(), "a grant is for one agent");
    drop(grant);
    assert!(placements.take("a").is_err());
}

#[test]
fn launches_of_one_permit_never_share_a_unit() {
    let placements = Placements::new(Some(fake_tools()));
    let grant = placements.grant("a", Some(placement())).unwrap();
    assert_eq!(grant.taken(), 0);
    let units: Vec<_> = (0..3)
        .map(|_| unit(&placements.take("a").unwrap().unwrap()))
        .collect();
    assert_eq!(
        units,
        [
            "akort0-a2-3.scope",
            "akort0-a2-3-2.scope",
            "akort0-a2-3-3.scope"
        ]
    );
    let stem = unit_stem(&placement().unit).to_owned();
    assert!(units.iter().all(|unit| unit.starts_with(&stem)));
    assert_eq!(grant.taken(), 3);
    assert_eq!(grant.withdraw(), 3);
    assert!(placements.take("a").is_err());
}

#[test]
fn a_permit_may_allow_running_outside_a_scope() {
    let placements = Placements::new(None);
    let grant = placements.grant("a", None).unwrap();
    assert!(!placements.supported());
    assert_eq!(placements.take("a").unwrap(), None);
    assert_eq!(grant.taken(), 1);
    assert!(
        placements.grant("b", Some(placement())).is_err(),
        "nothing can be placed here"
    );
}

#[test]
fn a_second_permit_waits_for_the_first() {
    let placements = Placements::new(Some(fake_tools()));
    let first = placements.grant("a", Some(placement())).unwrap();
    assert!(placements.grant("a", Some(placement())).is_err());
    first.withdraw();
    let _second = placements.grant("a", Some(placement())).unwrap();
    assert!(
        placements.take("a").is_ok(),
        "the first one's drop leaves the second alone"
    );
}
