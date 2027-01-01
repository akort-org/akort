//! Faults and outside events that the daemon records: each is a write of its own, as the supervisor would make it.

use std::path::Path;

use akort_daemon_kernel::clock::{Clock, ts};
use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;
use chrono::Duration;

use crate::{DemoHost, ids};

impl DemoHost {
    /// CI reports `check` of the pull request as passed on `head_sha`.
    #[track_caller]
    pub fn check_green(&self, pr_id: &str, check: &str, head_sha: &str) {
        let daemon = self.daemon.clone();
        let (pr, check, head) = (pr_id.to_owned(), check.to_owned(), head_sha.to_owned());
        let green = v1::CheckStatus::Success;
        self.on_server(async move { daemon.observe_check(&pr, &check, &head, green).await })
            .expect("observe the check");
    }

    /// The daemon comes back after an outage and holds these lead agents until the owner resumes them.
    #[track_caller]
    pub fn recovery_pause(&self, recovery_id: &str, leads: &[&str]) -> v1::RecoveryBatch {
        let daemon = self.daemon.clone();
        let recovery = recovery_id.to_owned();
        let leads = leads.iter().map(|lead| (*lead).to_owned()).collect();
        self.on_server(async move { daemon.recovery_pause(&recovery, leads).await })
            .expect("pause for recovery")
    }

    /// The agent's active turn ends.
    #[track_caller]
    pub fn turn_boundary(&self, agent_id: &str) {
        let daemon = self.daemon.clone();
        let agent = agent_id.to_owned();
        let (turn, pin) = daemon.active_turn(&agent).expect("an active turn");
        let turn_generation = daemon.active_turn_generation(&agent);
        let turn_generation = turn_generation.expect("the generation of the active turn");
        self.on_server(async move {
            daemon
                .turn_boundary(&agent, &turn, turn_generation, pin)
                .await
        })
        .expect("end the turn");
    }

    /// The agent's provider reports an empty five-hour quota that resets in one hour.
    #[track_caller]
    pub fn macro_quota_exhausted(&self, agent_id: &str) {
        let daemon = self.daemon.clone();
        let agent = agent_id.to_owned();
        let (_, pin) = daemon.active_turn(&agent).expect("an active turn");
        let error = v1::ProviderError {
            class: Some(v1::ErrorClass::MacroQuotaExhausted as i32),
            resets_at: Some(ts(self.clock().now() + Duration::hours(1))),
            reason_code: "five_hour_cap".into(),
            ..Default::default()
        };
        self.on_server(async move {
            let reported = daemon.report_provider_error(&agent, pin, error).await;
            reported.map(drop)
        })
        .expect("report the provider error");
    }

    /// Four hours pass, so the account's quota has reset, and it answers again.
    #[track_caller]
    pub fn recover_quota(&self, account_key: &str) {
        self.clock().advance(Duration::hours(4));
        let daemon = self.daemon.clone();
        let account = account_key.to_owned();
        self.on_server(async move { daemon.report_green(&account).await })
            .expect("report the account green");
    }

    /// Binds the project to the repository at `root`, as the owner does.
    #[track_caller]
    pub fn bind_project_root(&self, project_id: &str, root: &Path) {
        let daemon = self.daemon.clone();
        let request = v1::SetProjectRepoRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                target: Some(v1::Target {
                    environment_id: ids::ENV_LOCAL.to_owned(),
                    ..Default::default()
                }),
                expected_revision: 0,
                device_id: "desktop-local".to_owned(),
            }),
            project_id: project_id.to_owned(),
            repo_root: root.to_str().expect("a UTF-8 path").to_owned(),
        };
        let bound = self
            .on_server(async move { daemon.submit(&Actor::owner(), request).await })
            .expect("bind the project");
        let completed = Some(v1::ReceiptPhase::Completed as i32);
        assert_eq!(bound.phase, completed, "{bound:?}");
    }
}
