//! The laid-out topology of one tree surface, rebuilt only when something it reads changes.

use super::*;

/// Every input of the topology and state hashes. The held `Arc` keeps its address from being reused.
#[derive(Debug)]
struct TopologyKey {
    mission_id: String,
    root_id: String,
    agents: Arc<BTreeMap<String, v1::Agent>>,
    focused_subtree: Option<String>,
    expanded_decks: Vec<String>,
    expand_all: bool,
    metrics: TreeMetrics,
    mode: LayoutMode,
    /// A selection the last build found no card for; building again would not find one either.
    unplaced_selection: Option<String>,
    topology_hash: u64,
}

#[derive(Debug)]
pub struct TreeCache {
    key: Option<TopologyKey>,
    /// Times the topology was built from the agents, whether or not it had changed.
    pub topology_builds: u64,
    pub topology_revision: u64,
    pub state_revision: u64,
    state_hash: u64,
    pub layout: Arc<TreeLayout>,
    pub folded_deck_counts: Arc<HashMap<String, usize>>,
    pub expanded_deck_ids: Arc<HashSet<String>>,
    pub total_agents: usize,
    pub minimap: Arc<MinimapCache>,
}

impl Default for TreeCache {
    fn default() -> Self {
        Self {
            key: None,
            topology_builds: 0,
            topology_revision: 0,
            state_revision: 0,
            state_hash: 0,
            layout: Arc::new(layout_tree(&[], TreeMetrics::DEFAULT)),
            folded_deck_counts: Arc::new(HashMap::new()),
            expanded_deck_ids: Arc::new(HashSet::new()),
            total_agents: 0,
            minimap: Arc::new(MinimapCache::default()),
        }
    }
}

impl TreeCache {
    /// Syncs layout and minimap only when topology or agent states change; camera and hover are O(1) no-ops.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_from_snapshot(
        &mut self,
        mission_id: &str,
        root_id: &str,
        agents: &Arc<BTreeMap<String, v1::Agent>>,
        focused_subtree: Option<&str>,
        expanded_folded: bool,
        selected_id: Option<&str>,
        mode: LayoutMode,
        metrics: TreeMetrics,
    ) {
        self.sync_from_snapshot_with_decks(
            mission_id,
            root_id,
            agents,
            focused_subtree,
            &HashSet::new(),
            expanded_folded,
            selected_id,
            mode,
            metrics,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sync_from_snapshot_with_decks(
        &mut self,
        mission_id: &str,
        root_id: &str,
        agents: &Arc<BTreeMap<String, v1::Agent>>,
        focused_subtree: Option<&str>,
        expanded_decks: &HashSet<String>,
        expand_all: bool,
        selected_id: Option<&str>,
        mode: LayoutMode,
        metrics: TreeMetrics,
    ) {
        let mut sorted_decks: Vec<String> = expanded_decks.iter().cloned().collect();
        sorted_decks.sort();
        if let Some(key) = &self.key
            && key.mission_id == mission_id
            && key.root_id == root_id
            && Arc::ptr_eq(&key.agents, agents)
            && key.focused_subtree.as_deref() == focused_subtree
            && key.expanded_decks == sorted_decks
            && key.expand_all == expand_all
            && key.metrics == metrics
            && key.mode == mode
            && selected_id.is_none_or(|id| {
                expand_all
                    || self.layout.card(id).is_some()
                    || key.unplaced_selection.as_deref() == Some(id)
            })
        {
            return;
        }

        self.topology_builds += 1;
        let topo = build_topology_with_decks(
            agents,
            root_id,
            focused_subtree,
            expanded_decks,
            expand_all,
            selected_id,
            mode,
        );
        let topo_hash = hash_topology(&topo.nodes, &topo.folded_deck_counts, metrics);
        let state_hash = hash_states(&topo.nodes);
        let topology_changed = self.key.as_ref().is_none_or(|k| {
            k.topology_hash != topo_hash
                || k.metrics != metrics
                || k.expanded_decks != sorted_decks
                || k.expand_all != expand_all
                || k.focused_subtree.as_deref() != focused_subtree
                || k.mission_id != mission_id
        });
        let state_changed = self.state_hash != state_hash;

        if topology_changed {
            self.topology_revision += 1;
            if state_changed || self.state_revision == 0 {
                self.state_revision += 1;
            }
            self.layout = Arc::new(layout_tree(&topo.nodes, metrics));
            self.folded_deck_counts = Arc::new(topo.folded_deck_counts);
            self.expanded_deck_ids = Arc::new(topo.expanded_deck_ids);
            self.total_agents = topo.total_agents;
            self.state_hash = state_hash;
            Arc::make_mut(&mut self.minimap).sync(
                &self.layout,
                self.topology_revision,
                self.state_revision,
            );
        } else if state_changed {
            self.state_revision += 1;
            let layout_mut = Arc::make_mut(&mut self.layout);
            if layout_mut.cards.len() == topo.nodes.len()
                && layout_mut
                    .cards
                    .iter()
                    .zip(&topo.nodes)
                    .all(|(c, n)| c.id == n.id)
            {
                for (card, node) in layout_mut.cards.iter_mut().zip(&topo.nodes) {
                    card.state = node.state;
                }
            } else {
                let states: HashMap<&str, AgentState> = topo
                    .nodes
                    .iter()
                    .map(|n| (n.id.as_str(), n.state))
                    .collect();
                for card in &mut layout_mut.cards {
                    if let Some(&state) = states.get(card.id.as_str()) {
                        card.state = state;
                    }
                }
            }
            self.state_hash = state_hash;
            Arc::make_mut(&mut self.minimap).sync(
                &self.layout,
                self.topology_revision,
                self.state_revision,
            );
        }

        self.key = Some(TopologyKey {
            mission_id: mission_id.to_owned(),
            root_id: root_id.to_owned(),
            agents: Arc::clone(agents),
            focused_subtree: focused_subtree.map(str::to_owned),
            expanded_decks: sorted_decks,
            expand_all,
            metrics,
            mode,
            unplaced_selection: selected_id
                .filter(|id| self.layout.card(id).is_none())
                .map(str::to_owned),
            topology_hash: topo_hash,
        });
    }
}
