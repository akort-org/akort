use std::os::unix::fs::symlink;
use std::time::{Duration, SystemTime};

use super::*;
use crate::test_support::{World, chmod, write_executable};

const SCRIPT: &str = "#!/bin/sh\nexit 0\n";

fn lookup(world: &World) -> BinaryLookup {
    BinaryLookup {
        explicit: None,
        search_path: Some(world.bin().into_os_string()),
        user_home: Some(world.user_home()),
    }
}

fn versions(world: &World) -> PathBuf {
    let tool = T3_TOOL.iter().collect::<PathBuf>();
    let versions = world
        .user_home()
        .join(tool)
        .join(os_arch())
        .join("versions");
    std::fs::create_dir_all(&versions).unwrap();
    for dir in versions.ancestors().take(5) {
        chmod(dir, 0o755);
    }
    versions
}

fn install(world: &World, hash: &str, age_secs: u64) -> PathBuf {
    let dir = versions(world).join(hash);
    std::fs::create_dir(&dir).unwrap();
    chmod(&dir, 0o755);
    let path = dir.join(T3_BINARY);
    write_executable(&path, SCRIPT);
    let modified = SystemTime::now() - Duration::from_secs(age_secs);
    let file = std::fs::File::open(&path).unwrap();
    file.set_modified(modified).unwrap();
    path
}

fn found(lookup: &BinaryLookup) -> (PathBuf, Source) {
    let found = find_binary(lookup).unwrap();
    (found.path, found.source)
}

fn missing(lookup: &BinaryLookup) -> String {
    find_binary(lookup).unwrap_err().0
}

#[test]
fn sources_are_tried_in_order() {
    let world = World::new();
    let mut lookup = lookup(&world);
    let t3 = install(&world, "h1", 0);
    assert_eq!(found(&lookup), (t3, Source::T3Tools));

    let first = world.root.join("first");
    std::fs::create_dir(&first).unwrap();
    let dirs = [first.clone(), world.bin()];
    lookup.search_path = Some(std::env::join_paths(dirs).unwrap());
    write_executable(&first.join("agy"), SCRIPT);
    assert_eq!(found(&lookup), (first.join("agy"), Source::SearchPath));

    let named = world.bin().join("antigravity");
    write_executable(&named, SCRIPT);
    assert_eq!(found(&lookup), (named, Source::SearchPath));

    let own = world.root.join("own");
    write_executable(&own, SCRIPT);
    lookup.explicit = Some(own.clone());
    assert_eq!(found(&lookup), (own, Source::Explicit));
    lookup.explicit = Some("agy".into());
    assert_eq!(found(&lookup), (first.join("agy"), Source::Explicit));
}

#[test]
fn a_broken_explicit_binary_never_falls_through() {
    let world = World::new();
    install(&world, "h1", 0);
    write_executable(&world.bin().join("antigravity"), SCRIPT);
    let plain = world.root.join("plain");
    std::fs::write(&plain, SCRIPT).unwrap();
    let absent = world.root.join("absent");
    for explicit in [
        plain,
        absent,
        world.bin(),
        "bin/antigravity".into(),
        "./antigravity".into(),
        "other".into(),
    ] {
        let mut lookup = lookup(&world);
        lookup.explicit = Some(explicit.clone());
        let text = missing(&lookup);
        let named = format!("--adapter-bin antigravity={}", explicit.display());
        assert!(text.contains(&named), "{text}");
    }
    let mut lookup = lookup(&world);
    lookup.explicit = Some(PathBuf::new());
    assert!(missing(&lookup).contains("names no file"));
}

#[test]
fn relative_empty_and_unusable_path_entries_are_skipped() {
    let world = World::new();
    let mut lookup = lookup(&world);
    let entries = |lookup: &mut BinaryLookup, text: String| lookup.search_path = Some(text.into());
    std::fs::write(world.bin().join("antigravity"), SCRIPT).unwrap();
    std::fs::create_dir(world.bin().join("agy")).unwrap();
    // Root may run a file with any execute bit.
    let mode = if rustix::process::geteuid().is_root() {
        0o600
    } else {
        0o611
    };
    let others_only = world.root.join("others-only");
    std::fs::create_dir(&others_only).unwrap();
    write_executable(&others_only.join("agy"), SCRIPT);
    chmod(&others_only.join("agy"), mode);
    entries(
        &mut lookup,
        format!(":.:src:{}:{}", world.bin().display(), others_only.display()),
    );
    assert!(missing(&lookup).starts_with("No Antigravity CLI found."));

    let runnable = world.root.join("runnable");
    std::fs::create_dir(&runnable).unwrap();
    write_executable(&runnable.join("antigravity"), SCRIPT);
    let working_folder = std::env::current_dir().unwrap();
    let up: PathBuf = working_folder.components().skip(1).map(|_| "..").collect();
    let target = std::fs::canonicalize(&runnable).unwrap();
    let relative = up.join(target.strip_prefix("/").unwrap());
    assert!(relative.is_relative());
    assert_eq!(check_runnable(&relative.join("antigravity")), Ok(()));
    entries(&mut lookup, relative.display().to_string());
    assert!(missing(&lookup).starts_with("No Antigravity CLI found."));
}

#[test]
fn the_newest_t3_version_wins() {
    let world = World::new();
    install(&world, "a", 300);
    let newest = install(&world, "b", 100);
    install(&world, "c", 200);
    std::fs::create_dir(versions(&world).join("d-half-installed")).unwrap();
    let search = search_t3(&world.user_home(), current_uid());
    assert_eq!(search.newest, Some(newest));
    assert_eq!(search.skipped, [""; 0]);
}

#[test]
fn unsafe_t3_versions_are_passed_over_by_name() {
    let world = World::new();
    let good = install(&world, "good", 900);
    let root = versions(&world);
    chmod(install(&world, "open-folder", 1).parent().unwrap(), 0o777);
    chmod(&install(&world, "open-file", 1), 0o757);
    chmod(&install(&world, "no-exec", 1), 0o655);
    std::fs::create_dir(root.join("linked-file")).unwrap();
    symlink(&good, root.join("linked-file").join(T3_BINARY)).unwrap();
    symlink(good.parent().unwrap(), root.join("linked-folder")).unwrap();

    let search = search_t3(&world.user_home(), current_uid());
    assert_eq!(search.newest, Some(good));
    let reasons = [
        ("linked-file", "must not be a symlink"),
        ("linked-folder", "must not be a symlink"),
        ("no-exec", "is not executable"),
        ("open-file", "can be changed by other users"),
        ("open-folder", "can be changed by other users"),
    ];
    assert_eq!(search.skipped.len(), reasons.len(), "{:?}", search.skipped);
    for (line, (name, reason)) in search.skipped.iter().zip(reasons) {
        assert!(line.contains(name) && line.contains(reason), "{line}");
    }
}

#[test]
fn a_foreign_linked_or_open_folder_on_the_way_is_refused() {
    let world = World::new();
    install(&world, "h1", 0);
    let foreign = search_t3(&world.user_home(), current_uid().wrapping_add(1));
    assert_eq!(foreign.newest, None);
    assert!(foreign.skipped[0].contains("belongs to another user"));

    let tools = world.user_home().join(".t3/tools");
    chmod(&tools, 0o777);
    let text = missing(&lookup(&world));
    let named = format!("Not used: {} can be changed", tools.display());
    assert!(text.contains(&named), "{text}");
    chmod(&tools, 0o755);
    assert!(find_binary(&lookup(&world)).is_ok());

    let moved = world.root.join("moved");
    std::fs::rename(&tools, &moved).unwrap();
    symlink(&moved, &tools).unwrap();
    let text = missing(&lookup(&world));
    assert!(text.contains("tools must not be a symlink"), "{text}");
}

#[test]
fn more_versions_than_the_limit_are_reported() {
    let world = World::new();
    for index in 0..=MAX_VERSIONS {
        std::fs::create_dir(versions(&world).join(index.to_string())).unwrap();
    }
    let search = search_t3(&world.user_home(), current_uid());
    assert!(search.skipped[0].contains("more than 64 entries"));
}

#[test]
fn the_failure_names_every_place_and_the_way_out() {
    let world = World::new();
    let expected = format!(
        "No Antigravity CLI found. Looked for `antigravity` and `agy` on PATH and in ~/.t3/tools/antigravity-acp/{}/versions. Install it, or start akortd with --adapter-bin antigravity=<path>.",
        os_arch()
    );
    assert_eq!(missing(&lookup(&world)), expected);
    assert_eq!(missing(&BinaryLookup::default()), expected);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    assert_eq!(os_arch(), "linux-x64");
}
