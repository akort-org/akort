//! Minting and bootstrapping the browser's `bridge.token`.

use super::*;

type MintReplyFn = Box<
    dyn FnMut(&str, Option<u32>) -> Result<v1::MintBridgeTokenResponse, akort_client::ClientError>
        + Send,
>;

struct FakeMinter {
    calls: Mutex<Vec<(String, Option<u32>)>>,
    reply: Mutex<MintReplyFn>,
}

impl FakeMinter {
    fn new(
        f: impl FnMut(
            &str,
            Option<u32>,
        ) -> Result<v1::MintBridgeTokenResponse, akort_client::ClientError>
        + Send
        + 'static,
    ) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            reply: Mutex::new(Box::new(f)),
        }
    }

    fn calls(&self) -> Vec<(String, Option<u32>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl BridgeTokenMinter for FakeMinter {
    fn mint_bridge_token(
        &self,
        profile_id: &str,
        ttl_secs: Option<u32>,
    ) -> Rpc<v1::MintBridgeTokenResponse> {
        self.calls
            .lock()
            .unwrap()
            .push((profile_id.to_owned(), ttl_secs));
        let res = (self.reply.lock().unwrap())(profile_id, ttl_secs);
        Box::pin(async move { res })
    }
}

fn completed_mint_response(token_id: &str, path: &Path) -> v1::MintBridgeTokenResponse {
    v1::MintBridgeTokenResponse {
        token_id: token_id.to_owned(),
        token_path: path.display().to_string(),
        expires_at: None,
        receipt: Some(v1::Receipt {
            phase: Some(v1::ReceiptPhase::Completed as i32),
            ..Default::default()
        }),
    }
}

#[test]
fn mint_bridge_token_verifies_daemon_file_and_mirrors_privately() {
    let dir = TempDir::new("mint-ok");
    let daemon_token = dir.path().join(BRIDGE_TOKEN_FILE);
    let mirror_dest = dir.path().join("browser-host").join(BRIDGE_TOKEN_FILE);
    let bearer = format!("akort-bridge:tok-99:{}", "cd".repeat(32));
    let daemon_token_for_cb = daemon_token.clone();
    let bearer_for_cb = bearer.clone();
    let minter = FakeMinter::new(move |_, _| {
        crate::storage::write_private_atomic(&daemon_token_for_cb, bearer_for_cb.as_bytes())
            .unwrap();
        Ok(completed_mint_response("tok-99", &daemon_token_for_cb))
    });

    let minted = block_on(mint_bridge_token(
        &minter,
        true,
        "work",
        Some(3600),
        Some(&mirror_dest),
    ))
    .unwrap();
    assert_eq!(minted.token_id, "tok-99");
    assert_eq!(minted.token_path, mirror_dest);
    assert_eq!(minted.expires_at_secs, None);
    assert_eq!(minter.calls(), vec![("work".to_owned(), Some(3600))]);
    assert_eq!(std::fs::read_to_string(&mirror_dest).unwrap(), bearer);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&mirror_dest)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn mint_bridge_token_rejects_failed_receipt_and_mismatched_file() {
    let dir = TempDir::new("mint-reject");
    let rejected = FakeMinter::new(|_, _| {
        Ok(v1::MintBridgeTokenResponse {
            token_id: String::new(),
            token_path: String::new(),
            expires_at: None,
            receipt: Some(v1::Receipt {
                phase: Some(v1::ReceiptPhase::Rejected as i32),
                issue: Some(v1::Issue {
                    code: Some(v1::IssueCode::PermissionDenied as i32),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        })
    });
    let err = block_on(mint_bridge_token(&rejected, true, "default", None, None)).unwrap_err();
    assert!(err.contains("ISSUE_CODE_PERMISSION_DENIED"), "{err}");

    let path = dir.path().join(BRIDGE_TOKEN_FILE);
    crate::storage::write_private_atomic(
        &path,
        format!("akort-bridge:other:{}", "aa".repeat(32)).as_bytes(),
    )
    .unwrap();
    let path_cb = path.clone();
    let mismatch = FakeMinter::new(move |_, _| Ok(completed_mint_response("tok-1", &path_cb)));
    let err = block_on(mint_bridge_token(&mismatch, true, "default", None, None)).unwrap_err();
    assert!(err.contains("expected `tok-1`"), "{err}");
}

#[test]
fn bootstrap_bridge_token_mints_only_when_missing_on_local_ipc() {
    let dir = TempDir::new("bootstrap-bridge");
    let token_path = dir.path().join(BRIDGE_TOKEN_FILE);
    let token_path_cb = token_path.clone();
    let minter = FakeMinter::new(move |_, _| {
        let bearer = format!("akort-bridge:tok-init:{}", "ef".repeat(32));
        crate::storage::write_private_atomic(&token_path_cb, bearer.as_bytes()).unwrap();
        Ok(completed_mint_response("tok-init", &token_path_cb))
    });

    assert!(
        block_on(bootstrap_bridge_token_if_missing(
            &BackendMode::Shadow,
            dir.path(),
            &minter
        ))
        .unwrap()
        .is_none()
    );
    assert!(minter.calls().is_empty());

    let local = BackendMode::local_ipc(dir.path()).unwrap();
    let first = block_on(bootstrap_bridge_token_if_missing(
        &local,
        dir.path(),
        &minter,
    ))
    .unwrap()
    .expect("first local connect mints bridge.token");
    assert_eq!(first.token_id, "tok-init");
    assert_eq!(minter.calls().len(), 1);

    let second = block_on(bootstrap_bridge_token_if_missing(
        &local,
        dir.path(),
        &minter,
    ))
    .unwrap();
    assert!(
        second.is_none(),
        "existing valid bridge.token is never rotated on reconnect"
    );
    assert_eq!(minter.calls().len(), 1);
}
