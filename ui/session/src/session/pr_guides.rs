//! Pull request guide loading: one request per pull request, with an outcome the views can tell apart.

use std::collections::HashMap;

use gpui::Context;

use super::{DesktopSession, failures::Failure};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuideLoad {
    Loading,
    Failed(String),
    Loaded,
}

pub(super) struct GuideFetch {
    load: GuideLoad,
    refetch: bool,
}

/// Keyed by environment and pull request.
pub(super) type GuideFetches = HashMap<(String, String), GuideFetch>;

impl DesktopSession {
    fn pr_guide_key(&self, pr_id: &str) -> (String, String) {
        (self.snapshot.environment_id.clone(), pr_id.to_owned())
    }

    /// `None` when the guide was never read, or changed since it was.
    pub fn pr_guide_load(&self, pr_id: &str) -> Option<&GuideLoad> {
        let load = &self.pr_guide_fetches.get(&self.pr_guide_key(pr_id))?.load;
        let outdated = *load == GuideLoad::Loaded && self.snapshot.stale_pr_guides.contains(pr_id);
        (!outdated).then_some(load)
    }

    /// Reads the guide unless a read is already running.
    pub fn refresh_pr_guide(&mut self, pr_id: &str, cx: &mut Context<Self>) {
        let key = self.pr_guide_key(pr_id);
        if self
            .pr_guide_fetches
            .get(&key)
            .is_some_and(|fetch| fetch.load == GuideLoad::Loading)
        {
            return;
        }
        let previous_error = self
            .pr_guide_fetches
            .insert(
                key.clone(),
                GuideFetch {
                    load: GuideLoad::Loading,
                    refetch: false,
                },
            )
            .and_then(|fetch| match fetch.load {
                GuideLoad::Failed(reason) => Some(format!("refresh PR guide: {reason}")),
                GuideLoad::Loading | GuideLoad::Loaded => None,
            });
        cx.notify();
        let handle = self.rt.spawn(self.store.review_guide(pr_id));
        let pr_id = pr_id.to_owned();
        cx.spawn(async move |this, cx| {
            let load = match handle.await {
                Ok(Ok(listed)) if listed.rows.is_empty() && !listed.complete => {
                    GuideLoad::Failed("the guide could not be read to the end".to_owned())
                }
                Ok(Ok(_)) => GuideLoad::Loaded,
                Ok(Err(error)) => GuideLoad::Failed(error.to_string()),
                Err(join) => GuideLoad::Failed(join.to_string()),
            };
            this.update(cx, |session, cx| {
                match &load {
                    GuideLoad::Failed(reason) => {
                        tracing::warn!(%reason, %pr_id, "PR guide request failed");
                        session.report_failure(
                            Failure::shown(format!("refresh PR guide: {reason}")),
                            cx,
                        );
                    }
                    _ if previous_error.is_some() && session.last_error == previous_error => {
                        session.clear_last_error();
                    }
                    _ => {}
                }
                session.apply_store_snapshot(session.store.snapshot(), cx);
                let refetch = session
                    .pr_guide_fetches
                    .insert(
                        key.clone(),
                        GuideFetch {
                            load,
                            refetch: false,
                        },
                    )
                    .is_some_and(|fetch| fetch.refetch);
                if refetch && session.snapshot.environment_id == key.0 {
                    session.refresh_pr_guide(&pr_id, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn generate_pr_guide(&mut self, pr_id: &str, head_sha: &str, cx: &mut Context<Self>) {
        let rpc = self.store.generate_guide(pr_id, head_sha);
        let pr_id = pr_id.to_owned();
        self.run_receipt("generate PR guide", rpc, cx, move |s, _, cx| {
            let key = s.pr_guide_key(&pr_id);
            match s.pr_guide_fetches.get_mut(&key) {
                Some(fetch) if fetch.load == GuideLoad::Loading => fetch.refetch = true,
                _ => s.refresh_pr_guide(&pr_id, cx),
            }
        });
    }
}
