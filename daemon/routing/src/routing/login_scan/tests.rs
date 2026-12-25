use std::os::unix::fs::symlink;

use akort_daemon_kernel::login_files::{SideFile, SidePlace};

use super::super::login_store::test_port::{Fixture, MAX, TestPort, key, snapshot, uid};
use super::super::provider_port::NoAccountProviders;
use super::*;

const EACH: CandidateFolder = CandidateFolder::EachChild {
    parent: &["profiles"],
    max_children: 64,
    then: &["login"],
};

fn scan(fix: &Fixture, port: &TestPort) -> LoginScan {
    scan_logins(port, Some(&fix.user), uid())
}

fn paths(fix: &Fixture, scan: &LoginScan) -> Vec<String> {
    let below = |login: &ScannedLogin| {
        let path = Path::new(&login.source_path).strip_prefix(&fix.user);
        path.unwrap().to_str().unwrap().to_owned()
    };
    scan.logins.iter().map(below).collect()
}

fn candidates(folders: Vec<CandidateFolder>) -> TestPort {
    TestPort::new(folders, Vec::new(), Vec::new())
}

fn traces(folder: CandidateFolder) -> TestPort {
    let files = &["one.json", "two.json"];
    let trace = UncopyableTrace {
        folder,
        files,
        reason: "it lives elsewhere",
    };
    TestPort::new(Vec::new(), Vec::new(), vec![trace])
}

#[test]
fn login_scan_collapses_folders_of_one_login_best_first() {
    let fix = Fixture::new();
    let port = candidates(vec![
        CandidateFolder::Fixed(&["best"]),
        CandidateFolder::Fixed(&["missing", "deeper"]),
        CandidateFolder::Fixed(&["same"]),
        EACH,
    ]);
    fix.put("best/first", format!("key={} key={}", key(1), key(2)));
    fix.put("same/second", format!("key={} key={}", key(9), key(2)));
    fix.put("profiles/b/login/first", format!("key={}", key(3)));
    fix.put("profiles/a/login/first", "nameless");
    fix.put("profiles/c/login/first", "nameless");
    fix.put("profiles/a-file", "no folder");
    std::fs::create_dir(fix.user.join("profiles/empty")).unwrap();
    let before = snapshot(&fix.user);
    let found = scan(&fix, &port);
    assert_eq!(found.issues, []);
    assert_eq!(
        paths(&fix, &found),
        [
            "best",
            "profiles/a/login",
            "profiles/b/login",
            "profiles/c/login"
        ]
    );
    assert_eq!(found.logins[0].keys.len(), 2);
    assert_eq!(snapshot(&fix.user), before);
}

#[test]
fn login_scan_names_every_refused_folder_and_goes_on() {
    let fix = Fixture::new();
    let port = candidates(vec![CandidateFolder::Fixed(&["linked", "login"]), EACH]);
    fix.put("real/login/first", "sekret");
    symlink(fix.user.join("real"), fix.user.join("linked")).unwrap();
    fix.put("profiles/bad/login/first", "bad sekret");
    fix.put("profiles/big/login/first", vec![b'x'; MAX + 1]);
    fix.put("profiles/clash/login/first", "conflict sekret");
    fix.put("profiles/fine/login/first", "ok");
    symlink(fix.user.join("real"), fix.user.join("profiles/link")).unwrap();
    let found = scan(&fix, &port);
    assert_eq!(paths(&fix, &found), ["profiles/fine/login"]);
    let shown: Vec<_> = found
        .issues
        .iter()
        .map(|issue| {
            let path = Path::new(&issue.source_path).strip_prefix(&fix.user);
            (path.unwrap().to_str().unwrap(), issue.reason.as_str())
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("linked/login", "linked must not be a symlink"),
            ("profiles/link/login", "link must not be a symlink"),
            ("profiles/bad/login", "the login file has no usable token"),
            ("profiles/big/login", "first exceeds 1024 bytes"),
            ("profiles/clash/login", "the files name two accounts"),
        ]
    );
    assert!(!format!("{found:?}").contains("sekret"));
}

#[test]
fn login_scan_reports_the_65th_child() {
    let fix = Fixture::new();
    for n in 0..64 {
        fix.put(&format!("profiles/{n:02}/login/first"), "ok");
    }
    let port = candidates(vec![EACH]);
    let found = scan(&fix, &port);
    assert_eq!((found.logins.len(), found.issues.len()), (64, 0));
    fix.put("profiles/64/login/first", "ok");
    let found = scan(&fix, &port);
    assert_eq!((found.logins.len(), found.issues.len()), (64, 1));
    assert!(found.issues[0].source_path.ends_with("/profiles"));
    assert!(found.issues[0].reason.ends_with("1 were not"));
}

#[test]
fn login_scan_caps_logins_issues_and_keys_with_a_row_each() {
    let fix = Fixture::new();
    let wide = CandidateFolder::EachChild {
        parent: &["profiles"],
        max_children: 200,
        then: &["login"],
    };
    let port = candidates(vec![wide]);
    let many: Vec<_> = (0..17).map(|n| format!("key={}", key(n))).collect();
    fix.put("profiles/000/login/first", many.join(" "));
    for n in 1..70 {
        fix.put(&format!("profiles/{n:03}/login/first"), "ok");
        fix.put(&format!("profiles/x{n:03}/login/first"), "bad");
    }
    let found = scan(&fix, &port);
    assert_eq!(found.logins.len(), MAX_LOGINS);
    assert_eq!(found.logins[0].keys.len(), MAX_KEYS_PER_LOGIN);
    assert_eq!(found.issues.len(), MAX_ISSUES);
    assert!(found.issues[0].reason.starts_with("6 more logins"));
    // 69 refused, one login with too many keys, one login cap: 63 are shown.
    assert_eq!(found.issues[63].reason, "8 more problems are not listed");
}

#[test]
fn login_scan_names_no_missing_keys_of_a_login_it_left_out() {
    let fix = Fixture::new();
    let wide = CandidateFolder::EachChild {
        parent: &["profiles"],
        max_children: 65,
        then: &["login"],
    };
    let many: Vec<_> = (0..17).map(|n| format!("key={}", key(n))).collect();
    for n in 0..64 {
        fix.put(&format!("profiles/{n:02}/login/first"), "ok");
    }
    fix.put("profiles/64/login/first", many.join(" "));
    let found = scan(&fix, &candidates(vec![wide]));
    assert_eq!(found.logins.len(), MAX_LOGINS);
    assert_eq!(found.issues.len(), 1);
    assert!(found.issues[0].reason.starts_with("1 more logins"));
}

#[test]
fn login_scan_of_a_linked_home_works_with_and_without_a_trailing_slash() {
    let fix = Fixture::new();
    fix.put("best/first", "ok");
    let linked = fix.user.with_file_name("linked-user");
    symlink(&fix.user, &linked).unwrap();
    symlink(fix.user.join("best"), fix.user.join("alias")).unwrap();
    let port = candidates(vec![
        CandidateFolder::Fixed(&["best"]),
        CandidateFolder::Fixed(&["alias"]),
    ]);
    for home in [linked.clone(), linked.join("")] {
        let found = scan_logins(&port, Some(&home), uid());
        assert_eq!(found.logins.len(), 1);
        let source = linked.join("best");
        assert_eq!(found.logins[0].source_path, source.to_str().unwrap());
        assert_eq!(found.issues.len(), 1);
        assert_eq!(found.issues[0].reason, "alias must not be a symlink");
    }
}

#[test]
fn login_scan_stops_at_its_byte_budgets_with_a_row() {
    let fix = Fixture::new();
    let files = &["one.json", "two.json"];
    let trace = UncopyableTrace {
        folder: CandidateFolder::EachChild {
            parent: &["held"],
            max_children: 64,
            then: &[],
        },
        files,
        reason: "it lives elsewhere",
    };
    let side = SideFile {
        place: SidePlace::InsideFolder,
        name: "side",
        max_bytes: MAX_SIDE_BYTES,
    };
    let port = TestPort::new(vec![EACH], vec![side], vec![trace]);
    for n in 0..17 {
        let mut body = vec![b' '; MAX_TRACE_FILE_BYTES - 2];
        body.extend(b"{}");
        fix.put(&format!("held/{n:02}/one.json"), body);
    }
    fix.put("held/17/one.json", "{}");
    for name in ["a", "b"] {
        fix.put(&format!("profiles/{name}/login/first"), "ok");
        let side = vec![b' '; MAX_SIDE_BYTES / 2 + 1];
        fix.put(&format!("profiles/{name}/login/side"), side);
    }
    let found = scan(&fix, &port);
    assert_eq!(found.logins.len(), 2);
    let over: Vec<_> = found
        .issues
        .iter()
        .map(|issue| {
            assert!(issue.reason.contains("reached the limit"), "{issue:?}");
            let path = Path::new(&issue.source_path).strip_prefix(&fix.user);
            (issue.provider, path.unwrap().to_str().unwrap())
        })
        .collect();
    let expected = [
        ("two", "profiles/b/login"),
        ("held", "held/15"),
        ("held", "held/16"),
    ];
    assert_eq!(over, expected);
}

#[test]
fn login_scan_mentions_a_login_it_cannot_copy_but_not_an_empty_one() {
    let fix = Fixture::new();
    let port = traces(CandidateFolder::Fixed(&["held"]));
    let file = fix.put("held/one.json", "{}");
    assert_eq!(scan(&fix, &port), LoginScan::default());
    std::fs::write(&file, r#"{"token":"sekret"}"#).unwrap();
    let found = scan(&fix, &port);
    assert_eq!(found.logins, []);
    assert_eq!(found.issues.len(), 1);
    assert!(found.issues[0].uncopyable);
    assert_eq!(found.issues[0].reason, "it lives elsewhere");
    assert_eq!(found.issues[0].provider, "held");
    for broken in ["", "[1]", "sekret", r#"{"a":1} sekret"#] {
        std::fs::write(&file, broken).unwrap();
        let found = scan(&fix, &port);
        assert_eq!(found.issues.len(), 1, "{broken}");
        assert!(!found.issues[0].uncopyable);
        assert_eq!(found.issues[0].reason, "one.json is not a JSON object");
    }
    // `two` has an import hook, so its own traces are never read.
    std::fs::write(&file, r#"{"token":"sekret"}"#).unwrap();
    let found = scan(&fix, &port);
    let providers: Vec<_> = found.issues.iter().map(|issue| issue.provider).collect();
    assert!(port.catalog().entries()[0].meta.uncopyable_traces.len() == 1);
    assert_eq!(providers, ["held"]);
}

#[test]
fn login_scan_sends_only_keys_of_a_known_form() {
    let fix = Fixture::new();
    let port = candidates(vec![CandidateFolder::Fixed(&["best"])]);
    fix.put("best/first", format!("key=raw-sekret key={}", key(1)));
    let found = scan(&fix, &port);
    assert_eq!(found.logins[0].keys.len(), 1);
    assert_eq!(found.logins[0].keys[0].key, key(1));
    assert_eq!(
        found.issues[0].reason,
        "1 account keys have an unknown form"
    );
}

#[test]
fn login_scan_without_a_home_or_providers_is_not_an_empty_success() {
    let fix = Fixture::new();
    let port = candidates(vec![EACH]);
    let missing = fix.user.join("missing");
    for home in [None, Some(missing.as_path())] {
        let found = scan_logins(&port, home, uid());
        assert_eq!((found.logins.len(), found.issues.len()), (0, 1));
    }
    let foreign = scan_logins(&port, Some(&fix.user), uid() + 1);
    assert!(foreign.issues[0].reason.contains("belongs to another user"));
    let unwired = scan_logins(&NoAccountProviders, Some(&fix.user), uid());
    assert_eq!(unwired.issues.len(), 1);
}

#[test]
fn login_scan_cuts_texts_between_characters() {
    assert_eq!(cut("aé".into(), 2), "a");
    assert_eq!(cut("aé".into(), 3), "aé");
}
