//! An account that has no login by design, such as the free models of OpenCode.

use std::os::fd::BorrowedFd;

use akort_accounts::upstream_identity::UpstreamIdentity;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFiles, LoginLayout, LoginStyle,
    SideFile,
};
use akort_daemon_kernel::provider_catalog::ProviderCatalog;
use akort_daemon_routing::routing::provider_port::KeylessEntry;

use super::rejected::REJECTED;
use super::*;

/// The fake port, whose `claude` offers [`ID`] without a login.
struct KeylessPort(FakeAccountPort);

impl AccountProviders for KeylessPort {
    fn catalog(&self) -> &Arc<ProviderCatalog> {
        self.0.catalog()
    }

    fn login_layout(&self, provider: &str) -> Option<&'static LoginLayout> {
        self.0.login_layout(provider)
    }

    fn login_candidates(&self, provider: &str) -> &'static [CandidateFolder] {
        self.0.login_candidates(provider)
    }

    fn check_login(&self, provider: &str, files: &LoginFiles) -> Result<(), &'static str> {
        self.0.check_login(provider, files)
    }

    fn derived_login(
        &self,
        provider: &str,
        folder: BorrowedFd<'_>,
    ) -> Result<Option<(LoginFiles, [u8; 32])>, &'static str> {
        self.0.derived_login(provider, folder)
    }

    fn side_files(&self, provider: &str) -> &'static [SideFile] {
        self.0.side_files(provider)
    }

    fn identify(
        &self,
        provider: &str,
        files: &LoginFiles,
        side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        self.0.identify(provider, files, side)
    }

    fn login_style(&self, provider: &str) -> Option<LoginStyle> {
        self.0.login_style(provider)
    }

    fn login_command(
        &self,
        provider: &str,
        home: &Path,
    ) -> Option<Result<LocalLoginCommand, String>> {
        self.0.login_command(provider, home)
    }

    fn login_blocker(&self, provider: &str) -> Option<String> {
        self.0.login_blocker(provider)
    }

    fn keyless(&self, provider: &str) -> Option<KeylessEntry> {
        (provider == "claude").then_some(KeylessEntry {
            account_id: ID,
            label: "Free models",
        })
    }
}

/// A disconnected keyless account.
async fn rig() -> Rig {
    let rig = Rig::on(KeylessPort(FakeAccountPort::new(Err("no CLI here".into()))));
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig
}

#[tokio::test]
async fn a_disconnected_keyless_account_reconnects_while_its_home_holds_no_login() {
    let rig = rig().await;
    rig.assert_reconnects().await;
    let disconnect = v1::SetAccountStatusRequest {
        status: Some(Status::AccountStatusDisconnected as i32),
        ..rig.request()
    };
    let sent = rig.daemon.submit(&Actor::owner(), disconnect).await;
    let sent = sent.expect("submit");
    assert_eq!(sent.phase(), v1::ReceiptPhase::Completed, "{sent:?}");
    assert_eq!(
        rig.row().0.status(),
        Status::AccountStatusDisconnected,
        "the owner disconnected it"
    );
    rig.assert_reconnects().await;
}

#[tokio::test]
async fn a_keyless_account_whose_home_holds_a_login_does_not_reconnect() {
    let rig = rig().await;
    rig.sign_in(ID, "key=me");
    rig.assert_refused(IssueCode::GateBlocked, Some(AGAIN))
        .await;
    let file = rig.login(ID);
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink("/etc/hostname", &file).unwrap();
    rig.assert_refused(IssueCode::Unsupported, None).await;
    std::fs::remove_file(&file).unwrap();
    rig.assert_reconnects().await;
}

#[tokio::test]
async fn a_rejected_keyless_account_follows_the_rule_for_local_accounts() {
    let rig = rig().await;
    rig.mark(Status::AccountStatusActive).await;
    rig.assert_refused(IssueCode::GateBlocked, Some(REJECTED))
        .await;
    rig.assert_marked("keyless").await;
}
