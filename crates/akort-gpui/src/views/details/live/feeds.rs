//! What each live tab loads. The host answers the owner with rows of every mission, so these filter themselves.

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::{AkortClient, ClientError, Rpc, StoreSnapshot, v1};
use tokio::task::JoinSet;

use super::{Feed, Feeds, Slot};
use crate::session::design_node_mission_id;

const PAGE_SIZE: u32 = 200;
/// Pages read per list; rows past them are reported through `cut`, never dropped in silence.
const MAX_PAGES: usize = 10;
/// Runs are read newest first, so one page is the recent history.
const RUN_PAGES: usize = 1;
/// Stages whose checks are read; the rest have no entry in `Stages::checks`.
const MAX_CHECKED_STAGES: usize = 200;
const CHECK_FETCHES: usize = 8;

/// What a fetch reads from, taken when it starts.
pub(in crate::views::details) struct Source {
    pub(super) client: Arc<dyn AkortClient>,
    pub(super) snapshot: Arc<StoreSnapshot>,
    pub(super) mission_id: String,
}

/// The rows kept from one list.
pub(in crate::views::details) struct Listing<T> {
    pub(in crate::views::details) rows: Vec<T>,
    /// Rows read when the page cap cut the list: matching rows may exist beyond them.
    pub(in crate::views::details) cut: Option<usize>,
}

impl<T> Listing<T> {
    fn cut_note(&self, noun: &str) -> Option<String> {
        self.cut.map(|read| {
            format!("This list is incomplete: only the first {read} {noun} on this host were read.")
        })
    }
}

/// Reads one list through its page tokens, up to `max_pages`; without a target it covers the whole host.
macro_rules! list {
    ($client:expr, $method:ident, $request:ident { $($field:ident : $value:expr),* }, $direction:expr, $max_pages:expr $(, $target:expr)?) => {{
        let mut listing = Listing { rows: Vec::new(), cut: None };
        let mut token = String::new();
        for page in 1..=$max_pages {
            let response = $client
                .$method(v1::$request {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: PAGE_SIZE,
                            page_token: token.clone(),
                        }),
                        direction: Some($direction as i32),
                        $(target: Some($target.clone()),)?
                        ..Default::default()
                    }),
                    $($field: $value,)*
                })
                .await?;
            listing.rows.extend(response.rows);
            let Some(info) = response.page.filter(|info| info.has_more) else {
                break;
            };
            let stuck = info.next_page_token.is_empty() || info.next_page_token == token;
            if stuck || page == $max_pages {
                listing.cut = Some(listing.rows.len());
                tracing::warn!(list = stringify!($method), read = listing.rows.len(), stuck, "details list cut short");
                break;
            }
            token = info.next_page_token;
        }
        listing
    }};
}

/// The mission's plan nodes by the host's own record, which also knows a lane whose owner is no agent.
struct MissionNodes {
    mission_id: String,
    /// Each node's `ownership_version`, by id.
    versions: BTreeMap<String, u64>,
    cut: Option<usize>,
}

impl MissionNodes {
    async fn load(source: &Source) -> Result<Self, ClientError> {
        let target = v1::Target {
            mission_id: Some(source.mission_id.clone()),
            ..Default::default()
        };
        let nodes = list!(
            source.client,
            list_nodes,
            ListNodesRequest {},
            v1::Direction::Forward,
            MAX_PAGES,
            target
        );
        Ok(Self {
            mission_id: source.mission_id.clone(),
            versions: nodes
                .rows
                .into_iter()
                .map(|node| (node.id, node.ownership_version))
                .collect(),
            cut: nodes.cut,
        })
    }

    /// This mission for a listed node, else another mission the snapshot leads to; `None` is unresolved.
    fn mission_of(&self, snapshot: &StoreSnapshot, node_id: &str) -> Option<String> {
        if self.versions.contains_key(node_id) {
            return Some(self.mission_id.clone());
        }
        design_node_mission_id(snapshot, node_id, "").filter(|id| *id != self.mission_id)
    }

    fn cut_note(&self) -> Option<String> {
        self.cut.map(|read| {
            format!("Only the first {read} plan nodes of this thread were read, so rows of its other nodes may be missing or shown as unresolved.")
        })
    }
}

/// The notes as one text, `None` when there are none.
fn joined(notes: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let notes: Vec<String> = notes.into_iter().flatten().collect();
    (!notes.is_empty()).then(|| notes.join(" "))
}

/// Every lease on the host: build slots are shared, so another mission's holder matters here too.
pub(in crate::views::details) struct Leases(pub(in crate::views::details) Listing<v1::Lease>);

impl Feed for Leases {
    const NOUN: &'static str = "shared resources";

    fn slot(feeds: &mut Feeds) -> &mut Slot<Self> {
        &mut feeds.leases
    }

    fn load(source: Source) -> Rpc<Self> {
        Box::pin(async move {
            let leases = list!(
                source.client,
                list_leases,
                ListLeasesRequest { resource_key: None },
                v1::Direction::Forward,
                MAX_PAGES
            );
            Ok(Self(leases))
        })
    }

    fn is_empty(&self) -> bool {
        self.0.rows.is_empty()
    }

    fn cut_note(&self) -> Option<String> {
        self.0.cut_note("leases")
    }
}

mod ownership;
pub(in crate::views::details) use ownership::Ownership;

/// The mission's published contracts.
pub(in crate::views::details) struct Contracts(pub(in crate::views::details) Listing<v1::Contract>);

/// The contract's mission, else its publishing lane's.
fn contract_mission(snapshot: &StoreSnapshot, contract: &v1::Contract) -> Option<String> {
    if contract.mission_id.is_empty() {
        design_node_mission_id(snapshot, &contract.publisher_node_id, "")
    } else {
        Some(contract.mission_id.clone())
    }
}

impl Feed for Contracts {
    const NOUN: &'static str = "contracts";

    fn slot(feeds: &mut Feeds) -> &mut Slot<Self> {
        &mut feeds.contracts
    }

    fn load(source: Source) -> Rpc<Self> {
        Box::pin(async move {
            let mut contracts = list!(
                source.client,
                list_contracts,
                ListContractsRequest {},
                v1::Direction::Forward,
                MAX_PAGES
            );
            let mut unplaced = 0;
            contracts.rows.retain(|contract| {
                let mission = contract_mission(&source.snapshot, contract);
                unplaced += usize::from(mission.is_none());
                mission.as_deref() == Some(source.mission_id.as_str())
            });
            if unplaced > 0 {
                tracing::warn!(
                    unplaced,
                    "contracts name neither a mission nor a known publisher"
                );
            }
            Ok(Self(contracts))
        })
    }

    fn is_empty(&self) -> bool {
        self.0.rows.is_empty()
    }

    fn cut_note(&self) -> Option<String> {
        self.0.cut_note("contracts")
    }
}

/// The stages owned by the mission, its agents or its lanes, in host order, and their checks.
pub(in crate::views::details) struct Stages {
    pub(in crate::views::details) stages: Listing<v1::Stage>,
    /// By stage id. A missing entry means that stage's checks were not read, not that it has none.
    pub(in crate::views::details) checks: BTreeMap<String, Listing<v1::StageCheck>>,
    /// Stages on the host whose owner isn't in the snapshot, so their mission is unknown.
    pub(in crate::views::details) unplaced: usize,
    nodes: MissionNodes,
}

fn stage_mission(
    snapshot: &StoreSnapshot,
    nodes: &MissionNodes,
    stage: &v1::Stage,
) -> Option<String> {
    let owner = stage.owner.as_ref()?;
    match owner.kind.as_str() {
        "missions" | "mission" => Some(owner.id.clone()),
        "agents" | "agent" => snapshot.agent_mission(&owner.id),
        "plan_nodes" | "plan_node" => nodes.mission_of(snapshot, &owner.id),
        _ => None,
    }
}

impl Feed for Stages {
    const NOUN: &'static str = "stages";

    fn slot(feeds: &mut Feeds) -> &mut Slot<Self> {
        &mut feeds.stages
    }

    fn load(source: Source) -> Rpc<Self> {
        Box::pin(async move {
            let mut stages = list!(
                source.client,
                list_stages,
                ListStagesRequest {},
                v1::Direction::Forward,
                MAX_PAGES
            );
            let nodes = MissionNodes::load(&source).await?;
            let mut unplaced = 0;
            stages.rows.retain(|stage| {
                let mission = stage_mission(&source.snapshot, &nodes, stage);
                unplaced += usize::from(mission.is_none());
                mission.as_deref() == Some(source.mission_id.as_str())
            });
            let mut ids = stages
                .rows
                .iter()
                .filter_map(|stage| stage.r#ref.as_ref().map(|r| r.id.clone()))
                .take(MAX_CHECKED_STAGES);
            let mut checks = BTreeMap::new();
            let mut reads = JoinSet::new();
            loop {
                while reads.len() < CHECK_FETCHES
                    && let Some(stage_id) = ids.next()
                {
                    reads.spawn(stage_checks(source.client.clone(), stage_id));
                }
                let Some(read) = reads.join_next().await else {
                    break;
                };
                let (stage_id, listing) =
                    read.map_err(|error| ClientError::Transport(error.to_string()))??;
                checks.insert(stage_id, listing);
            }
            drop(ids);
            Ok(Self {
                stages,
                checks,
                unplaced,
                nodes,
            })
        })
    }

    fn is_empty(&self) -> bool {
        self.stages.rows.is_empty()
    }

    fn cut_note(&self) -> Option<String> {
        let unread = self.stages.rows.len() - self.checks.len();
        let cut = self.stages.cut_note("stages").or_else(|| {
            let cut = unread > 0 || self.checks.values().any(|c| c.cut.is_some());
            cut.then(|| "This list is incomplete: some checks were not read.".to_owned())
        });
        joined([cut, self.nodes.cut_note()])
    }
}

async fn stage_checks(
    client: Arc<dyn AkortClient>,
    stage_id: String,
) -> Result<(String, Listing<v1::StageCheck>), ClientError> {
    let checks = list!(
        client,
        list_checks,
        ListChecksRequest {
            stage_id: stage_id.clone()
        },
        v1::Direction::Forward,
        MAX_PAGES
    );
    Ok((stage_id, checks))
}

/// The mission's watchers and each one's recent runs.
pub(in crate::views::details) struct Watchers {
    pub(in crate::views::details) watchers: Listing<v1::Watcher>,
    /// By watcher id, newest run first; a cut listing holds the latest runs only.
    pub(in crate::views::details) runs: BTreeMap<String, Listing<v1::WatcherRun>>,
    /// Watchers on the host whose agent isn't in the snapshot, so their mission is unknown.
    unplaced: usize,
}

impl Feed for Watchers {
    const NOUN: &'static str = "watcher runs";

    fn slot(feeds: &mut Feeds) -> &mut Slot<Self> {
        &mut feeds.watchers
    }

    fn load(source: Source) -> Rpc<Self> {
        Box::pin(async move {
            let mut watchers = list!(
                source.client,
                list_watchers,
                ListWatchersRequest {},
                v1::Direction::Forward,
                MAX_PAGES
            );
            let mut unplaced = 0;
            watchers.rows.retain(|w| {
                let mission = source.snapshot.agent_mission(&w.root_id);
                unplaced += usize::from(mission.is_none());
                mission.as_deref() == Some(source.mission_id.as_str())
            });
            let mut runs = BTreeMap::new();
            for watcher in &watchers.rows {
                let Some(id) = watcher.r#ref.as_ref().map(|r| r.id.clone()) else {
                    continue;
                };
                let mut listing = list!(
                    source.client,
                    list_watcher_runs,
                    ListWatcherRunsRequest {
                        watcher_id: id.clone()
                    },
                    v1::Direction::Backward,
                    RUN_PAGES
                );
                let started =
                    |run: &v1::WatcherRun| run.started_at.as_ref().map(|t| (t.seconds, t.nanos));
                listing
                    .rows
                    .sort_by_key(|run| std::cmp::Reverse(started(run)));
                runs.insert(id, listing);
            }
            Ok(Self {
                watchers,
                runs,
                unplaced,
            })
        })
    }

    fn is_empty(&self) -> bool {
        self.watchers.rows.is_empty()
    }

    fn cut_note(&self) -> Option<String> {
        let cut = self.watchers.cut_note("watchers").or_else(|| {
            let read = self.runs.values().filter_map(|runs| runs.cut).max()?;
            Some(format!(
                "Only the latest {read} runs of a watcher are shown."
            ))
        });
        let unplaced = (self.unplaced > 0).then(|| {
            format!(
                "{} not shown: the agent isn't loaded, so the thread is unknown.",
                match self.unplaced {
                    1 => "1 watcher is".to_owned(),
                    n => format!("{n} watchers are"),
                }
            )
        });
        joined([cut, unplaced])
    }
}

#[cfg(test)]
mod tests {
    use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_SEARCH};
    use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect, v1};

    use super::*;
    use crate::session::bootstrap_store;

    /// Loads one feed twice from the shadow host: for its first mission and for another one.
    async fn load<F: Feed>() -> [F; 2] {
        let connected = connect(BackendMode::Shadow).await.expect("connects");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let storage = Arc::new(MemoryDeviceStorage::new());
        let store = AkortStore::with_storage(connected.client, scope, storage);
        let mission_id = bootstrap_store(&store).await.expect("bootstraps");
        assert_ne!(mission_id, MISSION_SEARCH);
        let source = |mission_id: &str| Source {
            client: store.client(),
            snapshot: store.snapshot(),
            mission_id: mission_id.to_owned(),
        };
        let own = F::load(source(&mission_id)).await.expect("loads");
        let other = F::load(source(MISSION_SEARCH)).await.expect("loads");
        store.close();
        [own, other]
    }

    fn id(r: &Option<v1::Ref>) -> &str {
        r.as_ref().map_or("", |r| r.id.as_str())
    }

    #[tokio::test]
    async fn contracts_belong_to_the_mission() {
        let [own, other] = load::<Contracts>().await;
        assert!(!own.is_empty());
        assert!(other.is_empty());
    }

    #[tokio::test]
    async fn stages_carry_their_own_checks_and_belong_to_the_mission() {
        let [own, other] = load::<Stages>().await;
        assert!(!own.is_empty());
        assert!(own.cut_note().is_none());
        for stage in &own.stages.rows {
            let checks = &own.checks[id(&stage.r#ref)];
            assert!(checks.rows.iter().all(|c| c.stage_id == id(&stage.r#ref)));
        }
        assert!(own.checks.values().any(|c| !c.rows.is_empty()));
        let theirs: Vec<_> = other.stages.rows.iter().map(|s| id(&s.r#ref)).collect();
        assert!(
            own.stages
                .rows
                .iter()
                .all(|s| !theirs.contains(&id(&s.r#ref)))
        );
    }

    #[tokio::test]
    async fn watchers_carry_their_runs_newest_first_and_belong_to_the_mission() {
        let [own, other] = load::<Watchers>().await;
        assert!(!own.is_empty());
        assert!(other.is_empty());
        let runs = &own.runs[id(&own.watchers.rows[0].r#ref)].rows;
        assert!(runs.len() > 1);
        let at = |run: &v1::WatcherRun| run.started_at.as_ref().map(|t| t.seconds);
        assert!(runs.windows(2).all(|pair| at(&pair[0]) >= at(&pair[1])));
    }
}
