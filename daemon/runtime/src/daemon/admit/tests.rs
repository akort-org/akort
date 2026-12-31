use super::*;

fn import(provider: &str, path: &str) -> v1::AddAccountSourceRequest {
    v1::AddAccountSourceRequest {
        meta: None,
        source: Some(v1::AccountSource {
            kind: Some(v1::AccountSourceKind::Local as i32),
            harness_key: provider.into(),
            upstream_identity: format!("local:{provider}:a1"),
            refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
            generation: 1,
            ..Default::default()
        }),
        import_source_path: Some(path.into()),
        ..Default::default()
    }
}

#[test]
fn an_import_of_any_account_provider_reaches_the_port() {
    for provider in akort_proto::ACCOUNT_PROVIDERS {
        let admitted = add_account_source(&import(provider, "/home/user/login"));
        assert!(admitted.is_ok(), "{provider}: {admitted:?}");
    }
}

#[test]
fn an_import_path_is_still_vetted_for_every_provider() {
    let long = format!("/{}", "a".repeat(akort_proto::MAX_ACCOUNT_HOME_PATH_BYTES));
    for path in ["", " /a", "a/b", "/a/../b", "/a\0b", &long] {
        for provider in ["claude", "antigravity"] {
            let refused = add_account_source(&import(provider, path));
            assert_eq!(refused.unwrap_err().code(), tonic::Code::InvalidArgument);
        }
    }
}
