//! A remote fallback pins only an account that dispatch would take, and a refusal leaves no trace.

use akort_daemon_kernel::storage::Tx;
use akort_daemon_routing::routing::accounts::sync_routable_account_in_tx;
use akort_daemon_routing::routing::governance;

use super::*;

const SECOND: &str = "gpu-second";

pub(super) struct Rig {
    pub(super) local: Arc<AkortDaemon>,
    pub(super) studio: Arc<AkortDaemon>,
    pub(super) peer: LoopbackPeer,
    pub(super) agent: String,
    _dirs: [TestDir; 2],
}

impl Rig {
    pub(super) async fn new(label: &str) -> Self {
        let dirs = ["origin", "studio"].map(|host| TestDir::new(&format!("{label}-{host}")));
        let clock = clock();
        let local = open_origin(&dirs[0], clock.clone()).await;
        install_probe_policy(&local).await;
        let studio = linked_studio(&dirs[1], clock).await;
        Self {
            agent: spawn_researcher(&local).await,
            peer: LoopbackPeer::new(studio.clone()),
            local,
            studio,
            _dirs: dirs,
        }
    }

    pub(super) async fn write(&self, change: impl FnOnce(&mut Tx) + Send + 'static) {
        let written = self.local.host(move |tx| {
            change(tx);
            Ok(())
        });
        written.await.expect("host").expect("write");
    }

    pub(super) async fn fall_back(&self) -> Result<v1::Pin, tonic::Status> {
        let cause = Some(v1::ErrorClass::ProviderOutage);
        self.local
            .fallback_to_remote_inference(&self.agent, 3, cause, &self.peer)
            .await
    }

    async fn assert_refused(&self, why: &str) {
        let refused = self.fall_back().await.expect_err(why);
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition, "{why}");
        assert!(
            refused.message().contains("ISSUE_CODE_GATE_BLOCKED"),
            "{why}: {refused}"
        );
        let (pin, ordinal, reserved, cards) = self.local.read(|state| {
            let requests = state.rows::<v1::OwnerRequest>().values();
            let cards = requests.filter(|request| request.source_id == self.agent);
            (
                state.get::<v1::Pin>(&self.agent).cloned().expect("pin"),
                state.internal.agents[&self.agent].route_ordinal,
                state.internal.inference_reservations.len(),
                cards.count(),
            )
        });
        let kept = (pin.generation, pin.account_key.as_str(), ordinal);
        assert_eq!(kept, (1, ids::ACCOUNT_CLAUDE_MAX, 0), "{why}");
        assert_eq!((reserved, cards), (0, 0), "{why}");
        for nothing in [
            "SELECT COUNT(*) FROM outbox WHERE kind = 'inference_slot_reserve'",
            "SELECT COUNT(*) FROM model_approval_bindings",
        ] {
            assert_eq!(count(&self.local, nothing), 0, "{why}: {nothing}");
        }
        let leases = "SELECT COUNT(*) FROM inference_slot_leases";
        assert_eq!(count(&self.studio, leases), 0, "{why}");
    }

    async fn assert_lands_on(&self, account: &str) {
        let pin = self.fall_back().await.expect("remote fallback");
        assert_eq!((pin.generation, pin.account_key.as_str()), (2, account));
        assert!(pin.inference_slot_lease_id.is_some());
        let leases = "SELECT COUNT(*) FROM inference_slot_leases";
        assert_eq!(count(&self.studio, leases), 1);
    }

    /// Records how much of the studio account's window is used, until long after the test clock.
    async fn use_quota(&self, used_fraction: f64) {
        self.write(move |tx| {
            let resets_at = tx.now + chrono::Duration::hours(1);
            tx.put(v1::QuotaWindow {
                r#ref: Some(tx.make_ref("quotas", "quota-local-v1-studio-5h", 1)),
                account_key: ids::ACCOUNT_STUDIO_GPU.into(),
                window_key: "five_hour".into(),
                used_fraction,
                resets_at: Some(akort_daemon_kernel::clock::ts(resets_at)),
                measured_at: Some(akort_daemon_kernel::clock::ts(tx.now)),
            });
        })
        .await;
    }

    async fn gate_model(&self, require_approval: bool) {
        self.write(move |tx| {
            let now_ms = tx.now.timestamp_millis();
            let (role, model) = (ids::ROLE_PROBE, ids::MODEL_QWEN);
            governance::put_policy(tx.sql, role, model, require_approval, None, now_ms)
                .expect("model policy");
        })
        .await;
    }

    /// Adds a Local /v1 account to the studio pool, ranked after the seeded one until its health is known.
    async fn add_second(&self) {
        self.write(|tx| {
            let own = SourceBinding::Endpoint("https://second.example/v1");
            let row = register_source(tx, "local_v1", SECOND, "Second", 200, own);
            sync_routable_account_in_tx(tx, &row.expect("second source"));
        })
        .await;
        let now_ms = self.local.now().timestamp_millis();
        let ranked = self
            .local
            .read(|s| ranked_accounts(s, &Default::default(), ids::POOL_STUDIO_GPU, now_ms));
        assert_eq!(ranked, [ids::ACCOUNT_STUDIO_GPU, SECOND]);
    }
}

#[tokio::test]
async fn a_source_that_is_off_is_neither_pinned_nor_reserved() {
    let rig = Rig::new("remote-off").await;
    turn_source(&rig.local, ids::ACCOUNT_STUDIO_GPU, false).await;
    rig.assert_refused("the source is off").await;
    turn_source(&rig.local, ids::ACCOUNT_STUDIO_GPU, true).await;
    rig.assert_lands_on(ids::ACCOUNT_STUDIO_GPU).await;
}

#[tokio::test]
async fn a_spent_quota_is_neither_pinned_nor_reserved() {
    let rig = Rig::new("remote-quota").await;
    rig.use_quota(1.0).await;
    rig.assert_refused("the quota is spent").await;
    rig.use_quota(0.5).await;
    rig.assert_lands_on(ids::ACCOUNT_STUDIO_GPU).await;
}

#[tokio::test]
async fn a_model_that_needs_approval_is_not_pinned_and_asks_the_owner_nothing() {
    let rig = Rig::new("remote-approval").await;
    rig.gate_model(true).await;
    rig.assert_refused("the model needs an approval").await;
    rig.gate_model(false).await;
    rig.assert_lands_on(ids::ACCOUNT_STUDIO_GPU).await;
}

#[tokio::test]
async fn an_account_without_an_endpoint_is_neither_pinned_nor_reserved() {
    let rig = Rig::new("remote-endpoint").await;
    let retired = reconcile_route_endpoints(&rig.local, &BTreeMap::new()).await;
    assert_eq!(retired.expect("retire the flag"), 1);
    rig.assert_refused("the account has no endpoint").await;
}

#[tokio::test]
async fn a_refused_first_account_falls_to_the_next_ranked_one() {
    let rig = Rig::new("remote-next-quota").await;
    rig.add_second().await;
    rig.use_quota(1.0).await;
    rig.assert_lands_on(SECOND).await;

    let rig = Rig::new("remote-next-endpoint").await;
    rig.add_second().await;
    let retired = reconcile_route_endpoints(&rig.local, &BTreeMap::new()).await;
    retired.expect("retire the flag");
    rig.assert_lands_on(SECOND).await;
}

#[tokio::test]
async fn the_first_ranked_account_wins_when_every_account_passes() {
    let rig = Rig::new("remote-ranked").await;
    rig.add_second().await;
    rig.assert_lands_on(ids::ACCOUNT_STUDIO_GPU).await;
}

#[tokio::test]
async fn a_route_with_an_effort_nothing_enforces_is_neither_pinned_nor_reserved() {
    let rig = Rig::new("remote-effort").await;
    let set_effort = async |effort: Option<&'static str>| {
        rig.write(move |tx| {
            let entries = tx.rows::<v1::FallbackEntry>().values();
            let mut remote = entries.filter(|entry| entry.ordinal == 3);
            let mut entry = remote.next().cloned().expect("the studio entry");
            let route = entry.route.as_mut().expect("route");
            assert_eq!(route.environment_id, ids::ENV_STUDIO);
            route.effort_key = effort.map(str::to_owned);
            tx.put(entry);
        })
        .await;
    };
    set_effort(Some("high")).await;
    rig.assert_refused("the effort cannot be enforced").await;
    set_effort(None).await;
    rig.assert_lands_on(ids::ACCOUNT_STUDIO_GPU).await;
}
