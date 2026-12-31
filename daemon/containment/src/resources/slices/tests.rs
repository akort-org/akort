use super::*;

fn names() -> Names {
    Names::new(Path::new("/state"))
}

#[test]
fn names_follow_the_layout() {
    let names = names();
    // The first 12 digits of `printf %s /state | sha256sum`, and of `proj` and `agent`.
    let (r, k, a) = (short(b"/state"), short(b"proj"), short(b"agent"));
    assert_eq!(r.len(), 12);
    assert_eq!(short(b"abc"), "ba7816bf8f01");
    let id = Uuid::from_u128(0xab);
    let hex = "000000000000000000000000000000ab";
    assert_eq!(names.root(), format!("akort{r}.slice"));
    assert_eq!(names.own("proj"), format!("akort{r}-p{k}.slice"));
    assert_eq!(names.shared(), format!("akort{r}-shared.slice"));
    assert_eq!(
        names.shared_child("proj"),
        format!("akort{r}-shared-p{k}.slice")
    );
    assert_eq!(
        names.session("agent", id),
        format!("akort{r}-a{a}-{hex}.scope")
    );
    assert_eq!(names.verify(id, 3, 1), format!("akort{r}-v{hex}-3-1.scope"));
    assert_eq!(names.verify_prefix(id), format!("akort{r}-v{hex}-"));
    assert_eq!(names.prefix(), format!("akort{r}-"));
}

#[test]
fn dashes_nest_as_systemd_reads_them() {
    let names = names();
    let (root, shared, child) = (names.root(), names.shared(), names.shared_child("proj"));
    assert_eq!(names.slice_path(&root).unwrap(), Path::new(&root));
    assert_eq!(
        names.slice_path(&child).unwrap(),
        Path::new(&root).join(shared).join(&child)
    );
    let own = names.own("proj");
    assert_eq!(names.slice_path(&own).unwrap(), Path::new(&root).join(&own));
}

#[test]
fn foreign_names_are_refused() {
    let names = names();
    let base = names.root().replace(".slice", "");
    let other = Names::new(Path::new("/other"));
    for slice in [
        other.root(),
        other.own("proj"),
        "app.slice".to_owned(),
        String::new(),
        format!("{base}x.slice"),
        format!("{base}-../x.slice"),
        format!("{base}-..slice"),
        format!("{base}--p.slice"),
        format!("{base}-.slice"),
        names.session("agent", Uuid::nil()),
        format!("{}/", names.root()),
    ] {
        assert!(names.slice_path(&slice).is_err(), "{slice:?}");
    }
    assert!(names.check(&names.prefix()).is_ok());
    assert!(names.check(&other.prefix()).is_err());
}

#[test]
fn kernel_files_are_parsed() {
    assert_eq!(parse_limit("max\n").unwrap(), None);
    assert_eq!(parse_limit("4096\n").unwrap(), Some(4096));
    assert!(parse_limit("").is_err());
    let events = "low 0\noom 4\noom_kill 3\noom_group_kill 2\n";
    assert_eq!(parse_event(events, "oom_kill").unwrap(), 3);
    assert_eq!(parse_event(events, "oom").unwrap(), 4);
    assert!(parse_event(events, "populated").is_err());
}

#[test]
fn limits_round_down_to_pages() {
    assert_eq!(page_floor(1 << 30, 4096), 1 << 30);
    assert_eq!(page_floor((1 << 30) + 4095, 4096), 1 << 30);
    assert_eq!(page_floor((1 << 30) + 1, 16384), 1 << 30);
}

#[cfg(target_os = "linux")]
mod with_systemd {
    use std::io::ErrorKind;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::time::Instant;

    use super::super::super::launch::{LaunchPrefix, Placement, unit_stem};
    use super::super::super::probe::Tools;
    use super::super::super::probe::tests::real_host;
    use super::*;

    const LIMIT: Duration = Duration::from_secs(5);

    struct Rig {
        slices: SystemdSlices,
        tools: Arc<Tools>,
        names: Names,
    }

    impl Rig {
        fn new() -> Option<Self> {
            let (tools, manager) = real_host()?;
            let names = Names::new(Path::new(&format!("/test/{}", Uuid::now_v7())));
            Some(Self {
                slices: SystemdSlices::new(tools.clone(), names.clone(), &manager),
                tools,
                names,
            })
        }

        /// `sleep 20` behind the launcher prefix, seen in its scope.
        fn sleeper(&self, unit: &str) -> Child {
            let placement = Placement {
                slice: self.names.own("proj"),
                unit: unit.to_owned(),
            };
            let prefix = LaunchPrefix::new(&self.tools, &placement);
            let child = Command::new(&prefix.argv[0])
                .args(&prefix.argv[1..])
                .arg(&self.tools.sleep)
                .arg("20")
                .env_clear()
                .envs(prefix.env)
                .process_group(0)
                .stdin(Stdio::null())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + LIMIT;
            let command = format!("/proc/{}/comm", child.id());
            while std::fs::read_to_string(&command).unwrap().trim() != "sleep" {
                assert!(
                    Instant::now() < deadline,
                    "the launcher never reached sleep"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            child
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let discarded = self.slices.discard(&[&self.names.own("proj")]);
            if !std::thread::panicking() {
                discarded.unwrap();
            }
        }
    }

    #[test]
    fn limits_are_set_cleared_and_read_back() {
        let Some(rig) = Rig::new() else { return };
        let own = rig.names.own("proj");
        assert_eq!(rig.slices.read(&own).unwrap(), None);
        assert!(!rig.slices.populated(&own).unwrap());
        rig.slices
            .set(&own, Some((1 << 30) + 1), Some(900 << 20))
            .unwrap();
        let seen = rig.slices.read(&own).unwrap().unwrap();
        assert_eq!((seen.max, seen.high), (Some(1 << 30), Some(900 << 20)));
        rig.slices.set(&own, None, None).unwrap();
        let seen = rig.slices.read(&own).unwrap().unwrap();
        assert_eq!((seen.max, seen.high), (None, None));
        let refused = rig.slices.set(&own, Some(0), None).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidInput);
        assert!(rig.slices.set("app.slice", None, None).is_err());
    }

    #[test]
    fn scopes_are_found_by_prefix_and_ended_one_by_one() {
        let Some(rig) = Rig::new() else { return };
        let unit = rig.names.session("agent", Uuid::now_v7());
        let second = format!("{}-2.scope", unit_stem(&unit));
        let mut children = [rig.sleeper(&unit), rig.sleeper(&second)];
        let own = rig.names.own("proj");
        assert!(rig.slices.populated(&own).unwrap());
        let found = |prefix: &str| rig.slices.scopes_with_prefix(prefix).unwrap().len();
        assert_eq!(found(unit_stem(&unit)), 2);
        assert_eq!(found(&rig.names.prefix()), 2);
        assert_eq!(found(&rig.names.verify_prefix(Uuid::nil())), 0);
        assert!(rig.slices.end_scope(&unit, LIMIT).unwrap());
        assert!(!children[0].wait().unwrap().success());
        assert_eq!(found(unit_stem(&unit)), 1);
        assert!(
            children[1].try_wait().unwrap().is_none(),
            "only the named scope ends"
        );
        assert!(rig.slices.end_scope(&second, LIMIT).unwrap());
        children[1].wait().unwrap();
        assert!(!rig.slices.populated(&own).unwrap());
        assert!(rig.slices.end_scope(&unit, LIMIT).unwrap(), "gone already");
        assert!(rig.slices.end_scope("app.scope", LIMIT).is_err());
        assert!(rig.slices.end_scope(&own, LIMIT).is_err());
    }
}
