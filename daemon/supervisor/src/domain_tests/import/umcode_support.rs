//! A real daemon with one route, and the import, send and read helpers of the Umcode tests.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_mission::harness::session_store::{MigratedThreadMeta, read_migrated_thread_meta};
use akort_daemon_mission::scheduled_tasks::test_support::create_mission_in_tx;
use akort_proto::v1::{self, AgentState};

use super::umcode_source::Source;
use super::{cmd_meta, owner, ref_of};
use crate::daemon::test_support::{TempDir, clock};
use crate::daemon::{AkortDaemon, Command, DaemonConfig};
use crate::import::{MANIFESTS, list_items_with_cut};
use crate::maintenance::{boot_pass, run_maintenance};
use crate::plan_engine::commit_dag::{CommitDagInput, CommitDagOutcome, test_support};
use crate::plan_engine::verify::VerifyConfig;
use crate::storage::Tx;

const STEP_LIMIT: Duration = Duration::from_secs(30);

pub(super) async fn within<T>(what: &str, step: impl Future<Output = T>) -> T {
    let done = tokio::time::timeout(STEP_LIMIT, step).await;
    done.unwrap_or_else(|_| panic!("{what} took over {STEP_LIMIT:?}"))
}

pub(super) struct Rig {
    pub daemon: Arc<AkortDaemon>,
    /// An agent of a mission that existed before any import.
    pub other: Agent,
    state: TempDir,
}

#[derive(Debug, Clone)]
pub(super) struct Agent {
    pub id: String,
    pub mission: String,
}

pub(super) struct Imported {
    pub id: String,
    pub previewed: Vec<v1::ImportItem>,
    pub committed: Vec<v1::ImportItem>,
    pub primary: v1::Ref,
}

pub(super) fn item<'a>(items: &'a [v1::ImportItem], thread: &str) -> &'a v1::ImportItem {
    let path = format!("thread:{thread}");
    let mut found = items.iter().filter(|item| item.source_path == path);
    found.next().unwrap_or_else(|| panic!("no item {path}"))
}

impl Imported {
    pub(super) fn mission(&self, thread: &str) -> String {
        let copy = item(&self.committed, thread).copy_ref.clone();
        copy.expect("imported").id
    }
}

fn open(state: &TempDir) -> Arc<AkortDaemon> {
    crate::domain_tests::open(DaemonConfig::new(&state.0).with_clock(clock())).expect("open daemon")
}

fn put_route(tx: &mut Tx) {
    use akort_daemon_mission::harness::{
        DiscoveredModel, install_models, new_harness, project_capabilities,
    };
    let connected = v1::HarnessConnection::Connected;
    let mut harness = new_harness(tx, "claude", "Claude", "claude", connected);
    harness.handshake_verified = true;
    harness.permission_reviewed = true;
    harness.account_count = 1;
    tx.put(harness);
    let model = DiscoveredModel {
        model_key: "claude-opus".into(),
        label: "Claude Opus".into(),
        efforts: Vec::new(),
    };
    let env = tx.env.to_owned();
    let _ = install_models(tx, "claude", &env, &[model]);
    project_capabilities(tx, "claude");
    tx.put(v1::Pool {
        r#ref: Some(tx.make_ref("pools", "claude-pool", 1)),
        pool_key: "claude-pool".into(),
        harness_key: "claude".into(),
        label: "Claude".into(),
        account_count: 1,
    });
    tx.put(v1::Account {
        r#ref: Some(tx.make_ref("accounts", "claude-acct", 1)),
        harness_key: "claude".into(),
        label: "Claude account".into(),
        health: Some(v1::AccountHealth::Healthy as i32),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        ..Default::default()
    });
    let account = crate::state::AccountMeta {
        pool_key: "claude-pool".into(),
        aimd_window: 8,
        aimd_capacity: 8,
        ..Default::default()
    };
    tx.internal().accounts.insert("claude-acct".into(), account);
    crate::routing::accounts::register_source(
        tx,
        "claude",
        "claude-acct",
        "Claude account",
        0,
        crate::routing::accounts::SourceBinding::OwnHome,
    )
    .expect("source");
}

impl Rig {
    pub(super) async fn new(name: &str) -> Self {
        let state = TempDir::new(&format!("umcode-{name}-state"));
        let daemon = open(&state);
        let seeded = daemon.host(|tx| {
            put_route(tx);
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", "project-other", 1)),
                name: "Other".into(),
                ..Default::default()
            });
            Ok(create_mission_in_tx(tx, "project-other", "Other", false))
        });
        let (mission, id) = within("seed", seeded).await.expect("host").expect("seeded");
        let other = daemon.read(|s| s.get::<v1::Mission>(&mission).is_some());
        assert!(other, "the seeded mission exists");
        Self {
            other: Agent { id, mission },
            daemon,
            state,
        }
    }

    pub(super) async fn submit<R: Command + 'static>(&self, request: R) -> v1::Receipt {
        let owner = owner();
        let submitted = self.daemon.submit(&owner, request);
        within("submit", submitted).await.expect("submit")
    }

    pub(super) async fn ok<R: Command + 'static>(&self, request: R) -> v1::Receipt {
        let receipt = self.submit(request).await;
        let accepted = [v1::ReceiptPhase::Accepted, v1::ReceiptPhase::Completed];
        assert!(accepted.contains(&receipt.phase()), "{receipt:?}");
        receipt
    }

    pub(super) fn meta(&self, target: v1::Target, revision: u64) -> Option<v1::CommandMeta> {
        let mut meta = cmd_meta(&self.daemon, revision)?;
        let environment_id = self.daemon.environment_id().to_owned();
        meta.target = Some(v1::Target {
            environment_id,
            ..target
        });
        Some(meta)
    }

    /// Closes the daemon, opens the same state again and runs its boot pass and two maintenance ticks.
    pub(super) async fn reopen(self) -> Self {
        let Self {
            daemon,
            other,
            state,
        } = self;
        daemon.shutdown();
        let weak = Arc::downgrade(&daemon);
        drop(daemon);
        within("close", async {
            while weak.strong_count() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let rig = Self {
            daemon: open(&state),
            other,
            state,
        };
        rig.tick().await;
        rig
    }

    pub(super) async fn tick(&self) {
        let verify = VerifyConfig::default();
        let now = self.daemon.now();
        within("boot pass", boot_pass(&self.daemon, &verify))
            .await
            .expect("boot pass");
        for minutes in [1, 60] {
            let at = now + chrono::Duration::minutes(minutes);
            within("maintenance", run_maintenance(&self.daemon, &verify, at))
                .await
                .expect("maintenance");
        }
    }

    pub(super) async fn items(&self, import: &str) -> Vec<v1::ImportItem> {
        let id = import.to_owned();
        let read = crate::internal::store(&self.daemon)
            .read_sql(move |sql| list_items_with_cut(sql, &id, Some("owner")));
        let (rows, _) = within("items", read).await.expect("items");
        rows.into_iter().map(|(_, item)| item).collect()
    }

    pub(super) async fn preview(&self, source: &Source) -> (String, Vec<v1::ImportItem>) {
        let receipt = self
            .ok(v1::PreviewImportRequest {
                meta: cmd_meta(&self.daemon, 0),
                source_ref: ref_of("t3_code", &source.root),
            })
            .await;
        let id = receipt.result.expect("manifest").id;
        let items = self.items(&id).await;
        (id, items)
    }

    /// Preview, stage and commit of the threads in `selected`, or of everything when it is empty.
    pub(super) async fn import(
        &self,
        source: &Source,
        policy: v1::DuplicatePolicy,
        selected: &[&str],
    ) -> Imported {
        let (id, previewed) = self.preview(source).await;
        let committed = self.stage_and_commit(&id, policy, selected).await;
        let accepted = [v1::ReceiptPhase::Accepted, v1::ReceiptPhase::Completed];
        assert!(accepted.contains(&committed.phase()), "{committed:?}");
        Imported {
            committed: self.items(&id).await,
            primary: committed.result.expect("primary"),
            id,
            previewed,
        }
    }

    /// The receipt of the commit, or of the stage when that was refused.
    pub(super) async fn stage_and_commit(
        &self,
        id: &str,
        policy: v1::DuplicatePolicy,
        selected: &[&str],
    ) -> v1::Receipt {
        let selected = selected.iter().map(|id| format!("thread:{id}")).collect();
        let staged = self
            .submit(v1::StageImportRequest {
                meta: cmd_meta(&self.daemon, 1),
                manifest_ref: ref_of(MANIFESTS, id),
                duplicate_policy: Some(policy as i32),
                selected_item_ids: selected,
            })
            .await;
        if staged.issue.is_some() {
            return staged;
        }
        self.submit(v1::CommitImportRequest {
            meta: cmd_meta(&self.daemon, 2),
            manifest_ref: ref_of(MANIFESTS, id),
        })
        .await
    }

    pub(super) async fn stage_text(&self, target: v1::Target, text: &str) -> v1::Ref {
        let staged = self
            .ok(v1::StageBatchRequest {
                meta: self.meta(target, 0),
                batch_id: format!("batch-{}", uuid::Uuid::now_v7()),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
                chunk: text.as_bytes().to_vec(),
                final_chunk: true,
            })
            .await;
        staged.result.expect("staged")
    }

    pub(super) async fn send(
        &self,
        agent: &Agent,
        text: &str,
        mode: v1::SendDeliveryMode,
        citations: Vec<v1::MessageCitation>,
    ) -> v1::Receipt {
        let message_ref = Some(self.stage_text(agent.target(), text).await);
        self.ok(v1::SendRequest {
            meta: self.meta(agent.target(), 0),
            message_ref,
            citations,
            delivery_mode: Some(mode as i32),
            ..Default::default()
        })
        .await
    }

    /// Commits one new lane, which depends on nothing, to the plan of `mission`.
    pub(super) async fn add_node(&self, mission: &str) -> CommitDagOutcome {
        let lane = v1::PlanNodeKind::Lane;
        let input = CommitDagInput {
            mission_id: mission.to_owned(),
            repo_id: None,
            expected_revision: 0,
            client_request_id: uuid::Uuid::now_v7().to_string(),
            nodes: vec![test_support::node("late", lane, &["src/late.rs"])],
            edges: Vec::new(),
            contracts: Vec::new(),
            dry_run: false,
            quote: None,
        };
        let owner = owner();
        let added = within("dag", self.daemon.commit_dag(&owner, input)).await;
        added.expect("commit dag")
    }

    /// The agent of `mission` whose source thread or subagent row is `source`.
    pub(super) async fn agent(&self, mission: &str, source: &str) -> Agent {
        let origins = self.origins(mission).await;
        let mut found = origins
            .into_iter()
            .filter(|(_, origin)| origin.source_thread_id == source);
        let (id, _) = found.next().unwrap_or_else(|| panic!("no agent {source}"));
        let mission = mission.to_owned();
        Agent { id, mission }
    }

    /// The stored origin of every agent of `mission`.
    pub(super) async fn origins(&self, mission: &str) -> BTreeMap<String, MigratedThreadMeta> {
        let ids: Vec<String> = self.daemon.read(|s| {
            let agents = s.internal.agents.iter();
            let agents = agents.filter(|(_, meta)| meta.mission_id == mission);
            agents.map(|(id, _)| id.clone()).collect()
        });
        let read = crate::internal::store(&self.daemon).read_sql(move |sql| {
            let origin = |id: &String| read_migrated_thread_meta(sql, id).expect("origin");
            Ok(ids.iter().map(|id| (id.clone(), origin(id))).collect())
        });
        within("origins", read).await.expect("origins")
    }

    pub(super) fn state_of(&self, agent: &Agent) -> AgentState {
        let row = self.daemon.read(|s| s.get::<v1::Agent>(&agent.id).cloned());
        row.expect("agent").state()
    }

    pub(super) fn texts(&self, agent: &Agent) -> Vec<String> {
        let rows = self.daemon.transcript_rows(&agent.thread()).expect("rows");
        let text = |item: v1::TranscriptItem| match item.body {
            Some(v1::transcript_item::Body::Text(text)) => Some(text.text),
            _ => None,
        };
        rows.into_iter().filter_map(text).collect()
    }

    /// The first plan node of `mission` with this title.
    pub(super) fn node(&self, mission: &str, title: &str) -> v1::PlanNode {
        let found = self.daemon.read(|s| {
            let mut nodes = s.rows::<v1::PlanNode>().values();
            let meta = |id: &String| s.internal.nodes.get(id).map(|meta| meta.mission_id.clone());
            nodes
                .find(|node| node.title() == title && meta(&node.id).as_deref() == Some(mission))
                .cloned()
        });
        found.unwrap_or_else(|| panic!("no node {title}"))
    }

    pub(super) async fn count(&self, sql: &'static str) -> i64 {
        let read = self
            .daemon
            .query_ledger(move |db| Ok(db.query_row(sql, [], |row| row.get(0))?));
        within("count", read).await.expect("count")
    }
}

impl Agent {
    pub(super) fn thread(&self) -> String {
        format!("thread-{}", self.id)
    }

    pub(super) fn target(&self) -> v1::Target {
        v1::Target {
            mission_id: Some(self.mission.clone()),
            thread_id: Some(self.thread()),
            entity_id: Some(self.id.clone()),
            ..Default::default()
        }
    }
}
