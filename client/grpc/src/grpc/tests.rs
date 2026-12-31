//! Unit and loopback integration tests for `grpc`.

use std::path::PathBuf;
use std::task::{Context, Poll};

use super::artifacts::validate_artifact_chunk;
use super::auth::SESSION_TOKEN_FILE;
use super::local_ipc::{MAX_PIPE_NAME_LEN, check_pipe_names_current_user, validate_windows_sid};
use super::transcript_guard::{
    BROWSER_TOOL_RESPONSE_ATTACHMENTS_FIELD, DELTA_FRAME_EVENT_FIELD, EVENT_TRANSCRIPT_ITEM_FIELD,
    LIST_TRANSCRIPT_ROWS_FIELD, SERVER_FRAME_DELTA_FIELD, TRANSCRIPT_ITEM_ATTACHMENTS_FIELD,
    guard_list_transcript_response, guard_server_frame,
};
use super::*;
use crate::client::AkortClient;
use crate::identity::{DEFAULT_DESKTOP_DEVICE_ID, DEFAULT_OWNER_ACTOR};

#[test]
fn unix_socket_path_parses_and_rejects_abstract_or_empty() {
    assert_eq!(
        unix_socket_path("unix:///tmp/akort/akortd.sock").unwrap(),
        Some(PathBuf::from("/tmp/akort/akortd.sock"))
    );
    assert_eq!(unix_socket_path("grpc://127.0.0.1:50051").unwrap(), None);
    assert!(unix_socket_path("unix://").is_err());
    assert!(unix_socket_path("unix://@abstract").is_err());
    assert!(unix_socket_path("unix:///tmp/bad\0sock").is_err());
}

#[test]
fn named_pipe_name_normalizes_local_pipes() {
    let expected = Some(r"\\.\pipe\akortd-S-1-5-21-1".to_owned());
    for endpoint in [
        "npipe://akortd-S-1-5-21-1",
        "pipe://akortd-S-1-5-21-1",
        "npipe:///akortd-S-1-5-21-1",
        r"npipe://\\.\pipe\akortd-S-1-5-21-1",
        "npipe:////./pipe/akortd-S-1-5-21-1",
        r"\\.\pipe\akortd-S-1-5-21-1",
        r"  \\.\PIPE\akortd-S-1-5-21-1  ",
        "NPIPE://akortd-S-1-5-21-1",
    ] {
        assert_eq!(named_pipe_name(endpoint).unwrap(), expected, "{endpoint}");
    }
    for other in ["grpc://127.0.0.1:1", "unix:///tmp/a.sock", "shadow", ""] {
        assert_eq!(named_pipe_name(other).unwrap(), None, "{other}");
    }
}

#[test]
fn named_pipe_name_rejects_remote_traversal_and_malformed_names() {
    let long = format!("npipe://{}", "a".repeat(MAX_PIPE_NAME_LEN));
    for endpoint in [
        r"\\server\pipe\akortd",
        r"\\?\pipe\akortd",
        r"npipe://\\server\pipe\akortd",
        "npipe:////server/pipe/akortd",
        "npipe://",
        "pipe:///",
        r"\\.\pipe\",
        "npipe://a/b",
        r"npipe://a\b",
        "npipe://..",
        "npipe://a..b",
        r"\\.\pipe\..\other",
        "npipe://akortd-owner",
        "npipe://AKORTD-not-a-sid",
        r"\\.\pipe\akortd-S-1-0x5-1",
        r"\\.\pipe\akortd-S-2-5-21",
        "npipe://akortd-S-1-05-21",
        "npipe://akortd-S-1-4294967296-1",
        "npipe://a b",
        "npipe://a\0b",
        "npipe://a\nb",
        long.as_str(),
    ] {
        assert!(
            matches!(
                named_pipe_name(endpoint),
                Err(ClientError::InvalidArgument(_))
            ),
            "{endpoint:?}"
        );
    }
}

#[test]
fn windows_pipe_name_for_sid_accepts_only_string_sids() {
    assert_eq!(
        windows_pipe_name_for_sid("S-1-5-21-3623811015-3361044348-30300820-1013").unwrap(),
        r"\\.\pipe\akortd-S-1-5-21-3623811015-3361044348-30300820-1013"
    );
    assert_eq!(
        windows_pipe_name_for_sid("S-1-5-18").unwrap(),
        r"\\.\pipe\akortd-S-1-5-18"
    );
    for good in [
        "S-1-5-32-544",
        "S-1-5-21-3623811015-3361044348-30300820-1013",
        "S-1-0x000100000000-1",
        "S-1-0xFFFFFFFFFFFF-0",
        "S-1-0xabcdef012345-1",
        "S-1-4294967295-4294967295",
        "S-1-0-0",
        "S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15",
    ] {
        assert_eq!(validate_windows_sid(good).unwrap(), good);
    }
    for bad in [
        "",
        "S-",
        "S-1-",
        "S--1",
        "S-1--5",
        "s-1-5",
        "X-1-5",
        "S-1-5a",
        "S-1-5 ",
        "S-1/5",
        r"S-1\5",
        "S-1-5-..",
        "S-2-5-21",
        "S-1-05-21",
        "S-1-5",
        "S-1-5-4294967296",
        "S-1-4294967296-1",
        "S-1-281474976710655-1",
        "S-1-0x5-21-1",
        "S-1-0x1234-1",
        "S-1-0x0000FFFFFFFF-1",
        "S-1-0x-1",
        "S-1-0x1000000000000-1",
        "S-1-0X000100000000-1",
        "S-1-0x00010000000g-1",
        "S-1-+5-1",
        "S-1-5-021",
        "S-1-5-+1",
        "S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15-16",
    ] {
        assert!(
            matches!(
                windows_pipe_name_for_sid(bad),
                Err(ClientError::InvalidArgument(_))
            ),
            "{bad:?}"
        );
    }
}

#[test]
fn owner_credentials_only_target_the_current_users_pipe() {
    let me = "S-1-5-21-3623811015-3361044348-30300820-1013";
    let other = "S-1-5-21-3623811015-3361044348-30300820-1014";
    let pipe = |endpoint: &str| named_pipe_name(endpoint).unwrap().unwrap();
    assert!(check_pipe_names_current_user(&windows_pipe_name_for_sid(me).unwrap(), me).is_ok());
    assert!(check_pipe_names_current_user(&pipe("npipe://custom-daemon"), me).is_ok());
    for foreign in [
        pipe(&format!("npipe://akortd-{other}")),
        pipe(&format!("npipe://AKORTD-{other}")),
        pipe("npipe://akortd-S-1-5-18"),
        r"\\.\pipe\akortd-S-1-05-21".to_owned(),
        r"\\.\pipe\akortd-not-a-sid".to_owned(),
    ] {
        assert!(
            matches!(
                check_pipe_names_current_user(&foreign, me),
                Err(ClientError::InvalidArgument(_))
            ),
            "{foreign}"
        );
    }
}

#[cfg(not(windows))]
#[tokio::test]
async fn named_pipe_endpoints_fail_closed_off_windows() {
    assert!(matches!(
        GrpcTransport::lazy(r"\\.\pipe\akortd-S-1-5-18"),
        Err(ClientError::InvalidArgument(m)) if m.contains("only supported on Windows")
    ));
    assert!(matches!(
        GrpcTransport::connect("npipe://akortd-S-1-5-18").await,
        Err(ClientError::InvalidArgument(m)) if m.contains("only supported on Windows")
    ));
    assert!(matches!(
        GrpcTransport::lazy(r"\\server\pipe\akortd"),
        Err(ClientError::InvalidArgument(m)) if m.contains("invalid named pipe")
    ));
}

#[test]
fn attach_auth_sets_all_three_headers_and_marks_credential_sensitive() {
    let auth = GrpcAuth::owner("desktop-local", "secret-token");
    let (req, _) = attach_auth(Some(&auth), ()).unwrap();
    assert_eq!(
        req.metadata()
            .get(ACTOR_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("owner")
    );
    assert_eq!(
        req.metadata()
            .get(DEVICE_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("desktop-local")
    );
    let cred = req.metadata().get(CREDENTIAL_HEADER).expect("credential");
    assert_eq!(cred.to_str().ok(), Some("secret-token"));
    assert!(cred.is_sensitive(), "credential metadata must be sensitive");
}

#[test]
fn grpc_auth_debug_redacts_credential() {
    let secret = "super-secret-bearer-token-987654";
    let auth = GrpcAuth::owner("desktop-local", secret);
    let formatted = format!("{auth:?}");
    assert!(
        !formatted.contains(secret),
        "Debug output must never leak credential: {formatted}"
    );
    assert!(
        formatted.contains("[REDACTED]"),
        "Debug output should include [REDACTED]: {formatted}"
    );
}

#[test]
fn grpc_auth_loads_trimmed_session_token_reloads_and_rejects_empty() {
    let dir = std::env::temp_dir().join(format!("akort-auth-test-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let token_path = dir.join(SESSION_TOKEN_FILE);
    std::fs::write(&token_path, "  tok-12345 \n").unwrap();

    let from_dir = GrpcAuth::from_state_dir(&dir).unwrap();
    assert_eq!(from_dir.actor, DEFAULT_OWNER_ACTOR);
    assert_eq!(from_dir.device_id, DEFAULT_DESKTOP_DEVICE_ID);
    assert_eq!(from_dir.credential().as_str(), "tok-12345");
    assert_eq!(from_dir.token_path(), Some(token_path.as_path()));

    let from_sock = GrpcAuth::for_unix_socket(&dir.join(UNIX_SOCKET_FILE)).unwrap();
    assert_eq!(from_sock, from_dir);

    assert!(!from_dir.reload_from_disk().unwrap());
    std::fs::write(&token_path, "tok-rotated-999\n").unwrap();
    assert!(from_dir.reload_from_disk().unwrap());
    assert_eq!(from_dir.credential().as_str(), "tok-rotated-999");

    std::fs::write(&token_path, "   \n").unwrap();
    assert!(matches!(
        GrpcAuth::from_state_dir(&dir),
        Err(ClientError::Unauthorized(_))
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

mod artifacts;
mod extended_rpcs;
mod remote;
mod transcript_guard;
