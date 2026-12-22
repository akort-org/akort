use crate::client::{Rpc, get_update_status_request};
use crate::command::Command;
use crate::store::AkortStore;
use crate::store::validate::validate_update_status;
use crate::v1;

impl AkortStore {
    pub fn refresh_update_status(&self) -> Rpc<v1::UpdateStatus> {
        let inner = self.inner.clone();
        let request = get_update_status_request(self.target());
        Box::pin(async move {
            let generation = inner.state.lock().begin_refresh();
            let status = inner.client.get_update_status(request).await?;
            inner.reduce_fresh(
                "update_status",
                generation,
                validate_update_status(&status),
                |view| view.apply_update_status(status.clone()),
            )?;
            Ok(status)
        })
    }

    pub fn check_for_update(&self, manifest_url: Option<String>) -> Rpc<v1::Receipt> {
        self.submit_built(Command::check_for_update(
            self.meta(self.target(), 0),
            manifest_url,
        ))
    }

    pub fn stage_update(&self, version: &str) -> Rpc<v1::Receipt> {
        self.submit_built(Command::stage_update(self.meta(self.target(), 0), version))
    }

    pub fn apply_update(
        &self,
        version: &str,
        apply_target: Option<v1::UpdateApplyTarget>,
        drain_mode: Option<v1::UpdateDrainMode>,
        grace_secs: Option<u32>,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::apply_update(
            self.meta(self.target(), 0),
            version,
            apply_target,
            drain_mode,
            grace_secs,
        ))
    }

    pub fn cancel_update(&self, version: Option<String>) -> Rpc<v1::Receipt> {
        self.submit(Command::cancel_update(self.meta(self.target(), 0), version))
    }

    pub fn set_update_policy(&self, policy: v1::UpdatePolicy) -> Rpc<v1::Receipt> {
        self.submit(Command::set_update_policy(
            self.meta(self.target(), 0),
            policy,
        ))
    }
}
