//! `ContinueAccountLogin`: its shape and the bounds of a pasted code.

use akort_proto::{
    MAX_ACCOUNT_LOGIN_CODE_BYTES, new_request_id, v1, validate_continue_account_login,
};
use prost_types::field_descriptor_proto::Type;

use crate::contract_smoke::{assert_enum, assert_field, assert_rpc, message};

#[test]
fn continue_account_login_is_a_direct_call_without_command_meta() {
    assert_rpc(
        "EnvironmentService",
        "ContinueAccountLogin",
        "ContinueAccountLoginRequest",
        "ContinueAccountLoginResponse",
    );
    let request = message("ContinueAccountLoginRequest");
    assert_eq!(request.field.len(), 3);
    let target = Some(".akort.v1.Target");
    assert_field(&request, "target", 1, Type::Message, target);
    assert_field(&request, "client_request_id", 2, Type::String, None);
    assert_field(&request, "code", 3, Type::String, None);
    assert!(request.field[2].proto3_optional());

    let response = message("ContinueAccountLoginResponse");
    assert_eq!(response.field.len(), 2);
    let state = Some(".akort.v1.AccountLoginState");
    assert_field(&response, "state", 1, Type::Enum, state);
    assert_field(&response, "sign_in_url", 2, Type::String, None);
    assert_enum(
        "AccountLoginState",
        &[
            "ACCOUNT_LOGIN_STATE_STARTING",
            "ACCOUNT_LOGIN_STATE_AWAITING_CODE",
            "ACCOUNT_LOGIN_STATE_FINISHING",
            "ACCOUNT_LOGIN_STATE_ENDED",
        ],
    );
}

#[test]
fn a_pasted_code_is_one_bounded_line_of_printable_ascii() {
    let check = |id: &str, code: Option<String>| {
        validate_continue_account_login(&v1::ContinueAccountLoginRequest {
            client_request_id: id.into(),
            code,
            ..Default::default()
        })
    };
    let id = new_request_id();
    let max = MAX_ACCOUNT_LOGIN_CODE_BYTES;
    let landing = "https://host.test/landing?state=s&code=4%2F0Ab&scope=email%20openid";
    assert_eq!(check(&id, None), Ok(()));
    for code in ["4/0Ab_c-d", landing, &"c".repeat(max)] {
        assert_eq!(check(&id, Some(code.into())), Ok(()), "{code}");
    }
    let long = "c".repeat(max + 1);
    for code in ["", " ", "a\nb", "a\r", "a\0", "a\tb", "é", "a\u{7f}", &long] {
        assert!(check(&id, Some(code.into())).is_err(), "{code:?}");
    }
    for id in ["", "not-an-id"] {
        assert!(check(id, None).is_err(), "{id:?}");
    }
}
