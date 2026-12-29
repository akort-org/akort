use super::*;

fn request(environment_id: &str, code: Option<&str>) -> v1::ContinueAccountLoginRequest {
    v1::ContinueAccountLoginRequest {
        target: Some(v1::Target {
            environment_id: environment_id.into(),
            ..Default::default()
        }),
        client_request_id: akort_proto::new_request_id(),
        code: code.map(str::to_owned),
    }
}

#[tokio::test]
async fn continue_account_login_checks_the_owner_first_and_never_quotes_the_code() {
    let dir = TempDir::new("continue-login");
    let daemon = open_seeded(&dir);
    let owner = Actor::owner();
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
    let agent = Actor::agent("token", "agent", "implementer", "mission", 1, 1);
    let (here, elsewhere) = (ids::ENV_LOCAL, "env-elsewhere");
    for (actor, environment, code, expected) in [
        (
            &phone,
            elsewhere,
            Some("sekret\n"),
            tonic::Code::PermissionDenied,
        ),
        (&phone, here, Some("sekret"), tonic::Code::PermissionDenied),
        (&agent, here, Some("sekret"), tonic::Code::PermissionDenied),
        (&owner, elsewhere, Some("sekret"), tonic::Code::NotFound),
        (&owner, here, Some("sekret\n"), tonic::Code::InvalidArgument),
        (&owner, here, Some("sekret"), tonic::Code::NotFound),
        (&owner, "", None, tonic::Code::NotFound),
    ] {
        let status = daemon
            .continue_account_login(actor, request(environment, code))
            .await
            .expect_err("refused");
        assert_eq!(status.code(), expected, "{status:?}");
        assert!(!status.message().contains("sekret"), "{status:?}");
    }
}

#[tokio::test]
async fn the_code_of_a_caller_who_is_not_let_in_is_wiped() {
    use crate::daemon::account_login::WIPED;
    use akort_rpc::v1::environment_service_server::EnvironmentService as _;

    let dir = TempDir::new("continue-login-wiped");
    let service = crate::server::AkortService::new(open_seeded(&dir));
    let before = WIPED.get();
    let request = tonic::Request::new(request(ids::ENV_LOCAL, Some("sekret")));
    let refused = service.continue_account_login(request).await;
    let refused = refused.expect_err("no credential");
    assert!(!refused.message().contains("sekret"), "{refused:?}");
    assert_eq!(WIPED.get(), before + 1, "{refused:?}");
}
