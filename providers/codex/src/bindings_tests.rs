//! The binding records and their list across rewrites, deletions and crashes.

use super::*;
use akort_daemon_kernel::test_support::TempDir;

fn host(dir: &TempDir) -> PathBuf {
    let meta = dir.0.join("host");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(meta.join(BINDINGS_DIR))
        .unwrap();
    Bindings(&meta).create_list().unwrap();
    meta
}

fn binding(token: &str) -> SessionBinding {
    SessionBinding {
        resume_attempt_id: "resume".into(),
        session_gen: 1,
        session_bind_token: token.into(),
        control_channel_uri: Some("unix:///host.sock#1".into()),
    }
}

fn is_mismatch<T: std::fmt::Debug>(result: Result<T, PoolError>) {
    assert!(
        matches!(result, Err(PoolError::BindingMismatch(_))),
        "{result:?}"
    );
}

#[test]
fn reserving_a_binding_again_keeps_its_thread_and_effort_and_never_revives_an_unbound_one() {
    let dir = TempDir::new("codex-bindings");
    let meta = host(&dir);
    let (bindings, bound) = (Bindings(&meta), binding("a"));
    bindings.reserve(&bound).unwrap();
    bindings
        .update(&bound, |record| {
            record.thread_id = Some("thr".into());
            record.effort = Some("high".into());
        })
        .unwrap();
    bindings.reserve(&bound).unwrap();
    let kept = bindings.open_record(&bound).unwrap();
    assert_eq!(kept.thread_id.as_deref(), Some("thr"));
    assert_eq!(kept.effort.as_deref(), Some("high"));

    let other = SessionBinding {
        session_gen: 2,
        ..bound.clone()
    };
    is_mismatch(bindings.reserve(&other));
    is_mismatch(bindings.unbind(&other, None));
    is_mismatch(bindings.unbind(&bound, Some("another thread")));
    assert_eq!(bindings.open_record(&bound), Ok(kept.clone()));

    bindings.unbind(&bound, Some("thr")).unwrap();
    bindings.unbind(&bound, None).unwrap();
    let unbound = BindingRecord {
        unbound: true,
        ..kept
    };
    is_mismatch(bindings.reserve(&bound));
    is_mismatch(bindings.update(&bound, |record| record.unbound = false));
    assert_eq!(bindings.read("a"), Ok(Some(unbound)));
    assert_eq!(bindings.unbound(&bound), Ok(true));
    assert_eq!(bindings.unbound(&other), Ok(false));
    assert_eq!(bindings.open(), Ok(Vec::new()));
}

#[test]
fn one_deleted_record_is_an_error_and_never_no_open_binding() {
    let dir = TempDir::new("codex-bindings");
    let meta = host(&dir);
    let bindings = Bindings(&meta);
    let (a, b) = (binding("a"), binding("b"));
    bindings.reserve(&a).unwrap();
    bindings.reserve(&b).unwrap();
    bindings.unbind(&b, None).unwrap();
    assert_eq!(bindings.open(), Ok(vec![a.clone()]));

    std::fs::remove_file(meta.join(BINDINGS_DIR).join(binding_file("a"))).unwrap();
    for refused in [bindings.open().map(drop), bindings.reserve(&a)] {
        assert!(
            matches!(&refused, Err(PoolError::Unverified(reason)) if reason.contains("binding a was deleted")),
            "{refused:?}"
        );
    }

    std::fs::remove_file(meta.join(BINDING_LIST)).unwrap();
    for refused in [bindings.open().map(drop), bindings.reserve(&binding("c"))] {
        assert!(
            matches!(&refused, Err(PoolError::Unverified(reason)) if reason.contains(BINDING_LIST)),
            "{refused:?}"
        );
    }
    assert_eq!(bindings.read("c"), Ok(None), "nothing unlisted was written");
}

#[test]
fn a_crash_before_the_token_is_listed_leaves_a_usable_record() {
    let dir = TempDir::new("codex-bindings");
    let meta = host(&dir);
    let (bindings, bound) = (Bindings(&meta), binding("a"));
    let before = std::fs::read(meta.join(BINDING_LIST)).unwrap();
    bindings.reserve(&bound).unwrap();
    std::fs::write(meta.join(BINDING_LIST), before).unwrap();
    assert_eq!(bindings.open(), Ok(vec![bound.clone()]));

    bindings.reserve(&bound).unwrap();
    std::fs::remove_file(meta.join(BINDINGS_DIR).join(binding_file("a"))).unwrap();
    assert!(bindings.open().is_err(), "the repeat listed the token");
}
