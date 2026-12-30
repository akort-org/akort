// SPDX-License-Identifier: AGPL-3.0-only
//! Antigravity's login is two files in a folder of their own: copied, signed in to, told apart, and never added twice.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use akort_daemon_harness::adapters::acp::KeyringIsolation;
use akort_daemon_harness::adapters::acp::provider::AntigravityProvider;
use akort_daemon_harness::provider_wiring::AccountPort;
use akort_daemon_routing::routing::accounts::LocalLoginOutcome;
use akort_proto::v1;
use akort_providers::provider::ProviderSettings;
use akort_providers::registry::ProviderRegistry;

use crate::account_identity::assert_blocked_by;
use crate::account_identity::host::{Host, Login, Via, source_id};
use crate::common::{assert_accepted, assert_rejected, local, meta, owner, phase};

const PROVIDER: &str = "antigravity";
const FOLDER: &str = "antigravity-acp";
const OAUTH_FILE: &str = "antigravity-oauth-token";
const ACP_FILE: &str = "acp_token.json";
const ME: &str = "me@x.test";
const YOU: &str = "you@x.test";

async fn host(name: &str) -> Host {
    let bwrap = KeyringIsolation::Bwrap("/usr/bin/bwrap".into());
    let provider = AntigravityProvider::new(&ProviderSettings::default(), bwrap);
    let registry = ProviderRegistry::from_providers(vec![Arc::new(provider)]).unwrap();
    let port = Arc::new(AccountPort(Arc::new(registry)));
    Host::with_providers(name, port, vec![PROVIDER]).await
}

/// The shape the CLI accepts, `auth_method` included.
fn oauth_file(token: &str, email: &str) -> (&'static str, String) {
    let body = format!(
        r#"{{"token":{{"access_token":"a-{token}","refresh_token":"r-{token}","token_type":"Bearer","expiry":"2030-01-01T00:00:00Z"}},"auth_method":"consumer","id_token_email":"{email}"}}"#
    );
    (OAUTH_FILE, body)
}

fn acp_file(token: &str, email: &str) -> (&'static str, String) {
    let body = format!(
        r#"{{"access_token":"b-{token}","refresh_token":"s-{token}","id_token_email":"{email}"}}"#
    );
    (ACP_FILE, body)
}

fn login(token: &str, email: &str) -> Login {
    let files = vec![oauth_file(token, email), acp_file(token, email)];
    Login::in_folder(PROVIDER, FOLDER, files)
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

/// The folder and its files: mode, mtime and, for a file, a digest of its bytes.
fn snapshot(folder: &Path) -> Vec<(PathBuf, u32, SystemTime, Option<String>)> {
    use sha2::{Digest, Sha256};

    let mut paths: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.push(folder.to_path_buf());
    paths.sort();
    let row = |path: PathBuf| {
        let modified = std::fs::symlink_metadata(&path)
            .unwrap()
            .modified()
            .unwrap();
        let digest = path
            .is_file()
            .then(|| hex::encode(Sha256::digest(std::fs::read(&path).unwrap())));
        (path.clone(), mode(&path), modified, digest)
    };
    paths.into_iter().map(row).collect()
}

#[tokio::test]
async fn two_file_import_is_private_and_leaves_the_originals_untouched() {
    let host = host("two-file-private").await;
    let original = host.elsewhere().join("original");
    let login = login("t1", ME);
    login.write_into(&original);
    let folder = login.folder_in(&original);
    std::fs::write(folder.join("settings.json"), "{}").unwrap();
    let before = snapshot(&folder);
    assert_eq!(before.len(), 4);

    let added = host.import_from("Work", PROVIDER, &folder, "sent").await;
    assert_accepted(&added);
    assert_eq!(snapshot(&folder), before);

    let home = host.home(PROVIDER, "Work");
    let copied = home.join(FOLDER);
    assert_eq!(mode(&home), 0o700);
    assert_eq!(mode(&copied), 0o700);
    for name in [OAUTH_FILE, ACP_FILE] {
        assert_eq!(mode(&copied.join(name)), 0o600, "{name}");
        assert_eq!(
            std::fs::read(copied.join(name)).unwrap(),
            std::fs::read(folder.join(name)).unwrap(),
            "{name}"
        );
    }
    assert_eq!(host.account_files().len(), 2, "nothing else is copied");
    let key = host.identity_of(PROVIDER, "Work").await;
    assert!(key.starts_with("antigravity-email:"), "{key}");
}

#[tokio::test]
async fn two_file_login_added_again_is_refused_and_its_new_home_is_gone() {
    for via in Via::BOTH {
        for again in [login("t1", ME), login("t2", "Me@x.test")] {
            let mut host = host("two-file-again").await;
            assert_accepted(&host.connect(Via::Import, "Work", &login("t1", ME)).await);
            let (rows, disk) = (host.rows().await, host.account_files());

            let refused = host.connect(via, "Private", &again).await;
            assert_blocked_by(&refused, &source_id(PROVIDER, "Work"));
            assert!(!host.home(PROVIDER, "Private").exists(), "{via:?}");
            assert_eq!(host.rows().await, rows, "{via:?}");
            assert_eq!(host.account_files(), disk, "{via:?}");
        }
    }
}

#[tokio::test]
async fn two_file_login_whose_files_name_two_people_is_refused() {
    let mixed = Login::in_folder(
        PROVIDER,
        FOLDER,
        vec![oauth_file("t1", ME), acp_file("t1", YOU)],
    );
    let mut host = host("two-file-conflict").await;
    let imported = host.connect(Via::Import, "Copied", &mixed).await;
    assert_rejected(&imported, v1::IssueCode::InvalidArgument);
    assert!(!host.home(PROVIDER, "Copied").exists());

    let (session, signed_in) = host.sign_in("Signed", &mixed).await;
    assert_rejected(&signed_in, v1::IssueCode::InvalidArgument);
    assert!(!host.home(PROVIDER, "Signed").exists());
    let LocalLoginOutcome::Refused { reason } = host.outcome(&session) else {
        panic!("{:?}", host.outcome(&session));
    };
    assert!(reason.contains("two email addresses"), "{reason}");
    assert!(!reason.contains("x.test"), "{reason}");

    assert!(host.rows().await.is_empty());
    assert!(host.account_files().is_empty());
}

#[tokio::test]
async fn two_file_logins_of_two_people_are_two_accounts() {
    for via in Via::BOTH {
        let mut host = host("two-file-two").await;
        for (name, email) in [("Work", ME), ("Private", YOU)] {
            let added = host.connect(via, name, &login(name, email)).await;
            assert_eq!(
                phase(&added),
                v1::ReceiptPhase::Completed,
                "{via:?} {added:?}"
            );
            let folder = host.home(PROVIDER, name).join(FOLDER);
            assert!(folder.join(OAUTH_FILE).is_file(), "{via:?} {name}");
        }
        assert_eq!(host.rows().await.len(), 2);
        assert_ne!(
            host.identity_of(PROVIDER, "Work").await,
            host.identity_of(PROVIDER, "Private").await
        );
    }
}

#[tokio::test]
async fn two_file_account_keeps_its_login_and_home_when_renamed() {
    let mut host = host("two-file-rename").await;
    assert_accepted(&host.connect(Via::Import, "Work", &login("t1", ME)).await);
    let (before, disk) = (host.listed(PROVIDER, "Work").await, host.account_files());

    let request = v1::UpdateAccountSourceRequest {
        meta: meta(local(), 0),
        source: Some(v1::AccountSource {
            label: "Client".into(),
            ..before.clone()
        }),
    };
    assert_accepted(&host.daemon.submit(&owner(), request).await.unwrap());
    let after = host.listed(PROVIDER, "Work").await;
    let expected = v1::AccountSource {
        label: "Client".into(),
        generation: before.generation + 1,
        r#ref: after.r#ref.clone(),
        ..before
    };
    assert_eq!(after, expected);
    assert_eq!(host.account_files(), disk);

    let (session, refused) = host.sign_in("Private", &login("t2", ME)).await;
    assert_blocked_by(&refused, &source_id(PROVIDER, "Work"));
    assert_eq!(
        host.outcome(&session),
        LocalLoginOutcome::Refused {
            reason: "Already connected as Client".into()
        }
    );
}
