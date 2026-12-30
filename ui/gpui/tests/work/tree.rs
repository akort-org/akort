use std::collections::{BTreeMap, HashSet};
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_LIVE, MISSION_SEARCH};
use akort_client::{AkortStore, BackendMode, DeviceScope, InterestPhase, connect};
use akort_gpui::layout::{LayoutMode, Rect, compute_layout};
use akort_gpui::perf::{
    Bucket, Camera, Lod, MINIMAP_BUCKETS_MAX, MinimapCache, TreeMetrics, TreeNodeInput, cull,
    cull_rect, edge_curve, layout_tree, lod_for_zoom, rect_outline,
};
use akort_gpui::session::{
    AgentAction, bootstrap_store, is_watcher_paused, operational_stop_kind, sync_mission_interests,
};
use akort_gpui::theme::{self, AgentState};
use akort_gpui::v1;
use akort_gpui::views::tree::{
    CLOSE_GRACE_MS, HoverTracker, HoverTrayState, MORE_BUTTON_W, OPEN_ANIM_MS, TRAY_H, TrayAction,
    TrayActionKind, TreeCache, TreeNavDir, TreeTopology, TreeViewState, auto_fit_camera,
    build_topology, build_topology_with_decks, deck_backing_rects, ease_out_cubic, edge_style,
    effective_camera, graph_exceeds_viewport, metrics_for_layout, minimap_size,
    more_button_menu_anchor, navigate_tree, project_visible_cards,
    tray_actions_for_stop_kind_and_watcher, tray_geometry, use_outline_mode, write_camera,
};

fn tray_of(role_key: &str, state: v1::AgentState) -> Vec<TrayAction> {
    let agent = v1::Agent {
        role_key: role_key.to_owned(),
        state: Some(state as i32),
        ..Default::default()
    };
    tray_actions_for_stop_kind_and_watcher(
        operational_stop_kind(Some(&agent)),
        is_watcher_paused(&agent),
    )
}

fn make_broad_tree(leaves_and_leads: usize) -> Vec<TreeNodeInput> {
    let mut nodes = Vec::with_capacity(leaves_and_leads + 1);
    nodes.push(TreeNodeInput {
        id: "root".to_owned(),
        parent_id: None,
        order: 0,
        state: AgentState::Waiting,
    });
    for i in 0..leaves_and_leads {
        let parent = if i < 20 {
            "root".to_owned()
        } else {
            format!("n{}", i % 20)
        };
        nodes.push(TreeNodeInput {
            id: format!("n{i}"),
            parent_id: Some(parent),
            order: (i + 1) as u64,
            state: AgentState::ALL[i % AgentState::ALL.len()],
        });
    }
    nodes
}

fn make_deep_tree(total: usize) -> Vec<TreeNodeInput> {
    let mut nodes = Vec::with_capacity(total);
    for i in 0..total {
        let parent = if i == 0 {
            None
        } else {
            Some(format!("d{}", (i - 1) / 2))
        };
        nodes.push(TreeNodeInput {
            id: format!("d{i}"),
            parent_id: parent,
            order: i as u64,
            state: AgentState::ALL[i % AgentState::ALL.len()],
        });
    }
    nodes
}

/// Builds a tree of `branches * branch_size + 1` nodes where each branch occupies its own disjoint y-band.
fn make_branch_tree(branches: usize, children_per_branch: usize) -> Vec<TreeNodeInput> {
    let mut nodes = Vec::with_capacity(1 + branches * (1 + children_per_branch));
    nodes.push(TreeNodeInput {
        id: "root".to_owned(),
        parent_id: None,
        order: 0,
        state: AgentState::Waiting,
    });
    for b in 0..branches {
        let lead_id = format!("b{b:04}");
        nodes.push(TreeNodeInput {
            id: lead_id.clone(),
            parent_id: Some("root".to_owned()),
            order: b as u64,
            state: AgentState::ALL[b % AgentState::ALL.len()],
        });
        for c in 0..children_per_branch {
            nodes.push(TreeNodeInput {
                id: format!("b{b:04}-c{c:04}"),
                parent_id: Some(lead_id.clone()),
                order: c as u64,
                state: AgentState::ALL[(b + c) % AgentState::ALL.len()],
            });
        }
    }
    nodes
}

fn make_atlas_126_agents() -> BTreeMap<String, v1::Agent> {
    let mut agents = BTreeMap::new();
    let mut add =
        |id: &str, parent: Option<&str>, title: &str, role: &str, state: v1::AgentState| {
            agents.insert(
                id.to_owned(),
                v1::Agent {
                    r#ref: Some(v1::Ref {
                        kind: "agent".to_owned(),
                        id: id.to_owned(),
                        revision: 1,
                        environment_id: "env-local".to_owned(),
                    }),
                    parent_id: parent.map(str::to_owned),
                    thread_id: format!("thread-{id}"),
                    title: title.to_owned(),
                    role_key: role.to_owned(),
                    state: Some(state as i32),
                    overlay: None,
                    pin_ref: None,
                    stage_ref: None,
                    child_count: 0,
                    wave_id: None,
                    execution_environment_id: "env-local".to_owned(),
                },
            );
        };

    use v1::AgentState::{Done, NeedsYou, Queued, Running, Waiting};
    add(
        "agent-coordinator",
        None,
        "Coordinator",
        "coordinator",
        Waiting,
    );
    add(
        "agent-location-stream",
        Some("agent-coordinator"),
        "Location stream",
        "lead",
        NeedsYou,
    );
    add(
        "agent-client",
        Some("agent-coordinator"),
        "Client",
        "lead",
        Waiting,
    );
    add(
        "agent-pr-watch",
        Some("agent-coordinator"),
        "PR watch",
        "watcher",
        Waiting,
    );
    add(
        "agent-events",
        Some("agent-location-stream"),
        "Events",
        "lead",
        Running,
    );
    add(
        "agent-map-view",
        Some("agent-client"),
        "Map view",
        "lead",
        Running,
    );
    add(
        "agent-replay-tests",
        Some("agent-events"),
        "Replay tests",
        "lead",
        Queued,
    );
    add(
        "agent-route-replay",
        Some("agent-map-view"),
        "Route replay",
        "reviewer",
        Done,
    );
    add(
        "agent-quality",
        Some("agent-coordinator"),
        "Quality",
        "lead",
        Running,
    );
    add(
        "agent-geo-fence",
        Some("agent-coordinator"),
        "Geo fence",
        "lead",
        Done,
    );
    add(
        "agent-tile-cache",
        Some("agent-coordinator"),
        "Tile cache",
        "lead",
        Done,
    );
    add(
        "agent-ping-schema",
        Some("agent-coordinator"),
        "Ping schema",
        "lead",
        Done,
    );
    add(
        "agent-offline-suite",
        Some("agent-quality"),
        "Offline suite",
        "worker",
        Running,
    );
    add(
        "agent-android-tests",
        Some("agent-offline-suite"),
        "Android tests",
        "worker",
        Done,
    );
    add(
        "agent-ios-tests",
        Some("agent-offline-suite"),
        "iOS tests",
        "worker",
        Running,
    );

    let parents = [
        "agent-events",
        "agent-map-view",
        "agent-client",
        "agent-location-stream",
        "agent-quality",
        "agent-route-replay",
        "agent-geo-fence",
        "agent-tile-cache",
        "agent-ping-schema",
    ];
    for idx in 1..=111usize {
        let id = format!("agent-w{idx:03}");
        let state = match idx {
            1..=13 => Running,
            14..=15 => Waiting,
            _ => Done,
        };
        add(
            &id,
            Some(parents[(idx - 1) % parents.len()]),
            &format!("Worker {idx:03}"),
            "worker",
            state,
        );
    }
    assert_eq!(agents.len(), 126);
    agents
}

fn true_state(agent: &v1::Agent) -> AgentState {
    AgentState::from_wire(agent.state).unwrap_or(AgentState::Waiting)
}

fn assert_states_are_true(agents: &BTreeMap<String, v1::Agent>, topo: &TreeTopology) {
    for node in &topo.nodes {
        assert_eq!(
            node.state,
            true_state(&agents[&node.id]),
            "{} must render its true state",
            node.id
        );
    }
}

fn assert_edges_are_real(agents: &BTreeMap<String, v1::Agent>, topo: &TreeTopology) {
    for node in &topo.nodes {
        assert_eq!(
            node.parent_id, agents[&node.id].parent_id,
            "{} must hang from its real parent",
            node.id
        );
    }
}

/// Every hidden agent is counted once, on its nearest visible ancestor.
fn assert_folded_decks_are_honest(agents: &BTreeMap<String, v1::Agent>, topo: &TreeTopology) {
    let visible: std::collections::HashSet<&str> =
        topo.nodes.iter().map(|n| n.id.as_str()).collect();
    let mut expected: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (id, _) in agents
        .iter()
        .filter(|(id, _)| !visible.contains(id.as_str()))
    {
        let mut cur = agents[id].parent_id.as_deref();
        while let Some(p) = cur {
            if visible.contains(p) {
                *expected.entry(p.to_owned()).or_default() += 1;
                break;
            }
            cur = agents[p].parent_id.as_deref();
        }
    }
    assert_eq!(topo.folded_deck_counts, expected);
}

fn percentile(sorted: &[Duration], pct: f64) -> Duration {
    assert!(!sorted.is_empty());
    let idx = (((sorted.len() - 1) as f64) * pct).ceil() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[test]
fn lod_transitions_and_tray_zoom_tiers() {
    assert_eq!(lod_for_zoom(0.44), Lod::Micro);
    assert_eq!(lod_for_zoom(0.45), Lod::Compact);
    assert_eq!(lod_for_zoom(0.74), Lod::Compact);
    assert_eq!(lod_for_zoom(0.75), Lod::Full);
    assert_eq!(lod_for_zoom(1.0), Lod::Full);

    let card = Rect::new(100.0, 200.0, 256.0, 120.0);
    assert!(tray_geometry(card, 800.0, 0.44).is_none());
    assert!(tray_geometry(card, 800.0, 0.59).is_none());

    let compact = tray_geometry(card, 800.0, 0.75).expect("tray at 0.75");
    assert!(compact.compact);
    assert!(!compact.flipped_above);
    assert_eq!(compact.rect, Rect::new(100.0, 320.0, 256.0, TRAY_H));

    let full = tray_geometry(card, 800.0, 1.0).expect("tray at 1.0");
    assert!(!full.compact);
    assert!(!full.flipped_above);
    assert_eq!(full.rect, Rect::new(100.0, 320.0, 256.0, TRAY_H));

    let bottom_card = Rect::new(100.0, 680.0, 256.0, 120.0);
    let flipped = tray_geometry(bottom_card, 810.0, 1.0).expect("flipped tray");
    assert!(flipped.flipped_above);
    assert_eq!(
        flipped.rect,
        Rect::new(100.0, 680.0 - TRAY_H, 256.0, TRAY_H)
    );

    let worker = tray_of("worker", v1::AgentState::Running);
    assert_eq!(
        worker.iter().map(|a| a.kind).collect::<Vec<_>>(),
        vec![
            TrayActionKind::Open,
            TrayActionKind::Stop,
            TrayActionKind::More
        ]
    );
    assert!(worker[1].danger);
    assert_eq!(TRAY_H, 30.0);

    let watcher = tray_of("watcher", v1::AgentState::Waiting);
    assert_eq!(
        watcher.iter().map(|a| a.kind).collect::<Vec<_>>(),
        vec![
            TrayActionKind::Open,
            TrayActionKind::Pause,
            TrayActionKind::More
        ]
    );

    let lead = tray_of("lead", v1::AgentState::Waiting);
    assert_eq!(
        lead.iter().map(|a| a.kind).collect::<Vec<_>>(),
        vec![
            TrayActionKind::Open,
            TrayActionKind::StopSubtree,
            TrayActionKind::More
        ]
    );
    assert_eq!(lead[1].label, "Stop subtree");
}

#[test]
fn viewport_culling_margin_and_crossing_edges() {
    let visible = Rect::new(200.0, 100.0, 600.0, 400.0);
    let expanded = cull_rect(visible);
    assert_eq!(expanded, Rect::new(-100.0, -100.0, 1200.0, 800.0));

    let nodes = vec![
        TreeNodeInput {
            id: "parent".to_owned(),
            parent_id: None,
            order: 0,
            state: AgentState::Running,
        },
        TreeNodeInput {
            id: "top".to_owned(),
            parent_id: Some("parent".to_owned()),
            order: 0,
            state: AgentState::Done,
        },
        TreeNodeInput {
            id: "bottom".to_owned(),
            parent_id: Some("parent".to_owned()),
            order: 1,
            state: AgentState::NeedsYou,
        },
    ];
    let metrics = TreeMetrics {
        sibling_pitch: 12_000.0,
        ..TreeMetrics::DEFAULT
    };
    let layout = layout_tree(&nodes, metrics);
    let (px, py) = layout.card("parent").unwrap().right_mid();
    let camera = Camera {
        pan: (px + 28.0, py - 15.0),
        zoom: 1.0,
    };
    let culled = cull(&layout, &camera, 20.0, 30.0);
    assert!(culled.cards.is_empty(), "both endpoints must be offscreen");
    assert_eq!(
        culled.edges.len(),
        2,
        "crossing edges must be retained even with both endpoints offscreen"
    );

    for state in AgentState::ALL {
        let resting = edge_style(state, false);
        let active = edge_style(state, true);
        assert_eq!(
            resting.color == theme::PATH,
            state != AgentState::Running,
            "only a running child colours its edge"
        );
        assert_eq!((resting.width, active.width), (1.5, 2.0));
    }
    assert_eq!(
        edge_style(AgentState::Running, false).color,
        AgentState::Running.color()
    );
}

#[test]
fn zero_hover_and_selection_layout_shift() {
    let agents = Arc::new(make_atlas_126_agents());
    let layout_rect = compute_layout(1440.0, 900.0, false, false);
    let metrics = metrics_for_layout(&layout_rect);

    let mut cache = TreeCache::default();
    cache.sync_from_snapshot(
        "mission-live-courier",
        "agent-coordinator",
        &agents,
        None,
        false,
        None,
        layout_rect.mode,
        metrics,
    );
    let camera = auto_fit_camera(cache.layout.world, &layout_rect);
    let baseline_cards = cache.layout.cards.clone();
    let baseline_visible = cull(
        &cache.layout,
        &camera,
        layout_rect.panel_body.w,
        layout_rect.panel_body.h,
    );
    let baseline_projected = project_visible_cards(&cache.layout, &baseline_visible, &camera);
    let baseline_buckets = cache.minimap.buckets.clone();
    let baseline_counts = (cache.minimap.rebuilds, cache.minimap.recounts);

    for &(idx, card_screen) in &baseline_projected {
        let hovered_id = cache.layout.cards[idx].id.clone();
        cache.sync_from_snapshot(
            "mission-live-courier",
            "agent-coordinator",
            &agents,
            None,
            false,
            Some(&hovered_id),
            layout_rect.mode,
            metrics,
        );
        let after_visible = cull(
            &cache.layout,
            &camera,
            layout_rect.panel_body.w,
            layout_rect.panel_body.h,
        );
        let after_projected = project_visible_cards(&cache.layout, &after_visible, &camera);
        assert_eq!(
            cache.layout.cards, baseline_cards,
            "card layout shifted on hover"
        );
        assert_eq!(
            after_projected, baseline_projected,
            "screen rects shifted on hover"
        );
        assert_eq!(cache.minimap.buckets, baseline_buckets);
        assert_eq!(
            (cache.minimap.rebuilds, cache.minimap.recounts),
            baseline_counts
        );

        if let Some(tray) = tray_geometry(card_screen, layout_rect.panel_body.h, 1.0) {
            assert_eq!(tray.rect.w, card_screen.w);
            assert_eq!(tray.rect.h, TRAY_H);
            if tray.flipped_above {
                assert!((tray.rect.bottom() - card_screen.y).abs() < 1e-3);
            } else {
                assert!((tray.rect.y - card_screen.bottom()).abs() < 1e-3);
            }
        }
    }
}

#[test]
fn folded_deck_and_board_metrics_parity() {
    let laptop = compute_layout(1440.0, 900.0, false, false);
    let wide = compute_layout(2560.0, 1440.0, false, false);
    let portrait = compute_layout(1080.0, 1920.0, false, false);
    let narrow = compute_layout(480.0, 800.0, false, false);

    assert_eq!(metrics_for_layout(&laptop), TreeMetrics::DEFAULT);
    assert_eq!(metrics_for_layout(&wide), TreeMetrics::WIDE);
    assert_eq!(metrics_for_layout(&portrait), TreeMetrics::PORTRAIT);

    assert_eq!(minimap_size(&laptop), (156.0, 116.0));
    assert_eq!(minimap_size(&wide), (206.0, 150.0));
    assert_eq!(minimap_size(&portrait), (160.0, 100.0));

    assert!(!use_outline_mode(false, false, &laptop));
    assert!(!use_outline_mode(false, false, &portrait));
    assert!(use_outline_mode(true, false, &laptop));
    assert!(use_outline_mode(false, false, &narrow));
    assert!(
        !use_outline_mode(false, true, &narrow),
        "an explicit Canvas choice outranks the width default"
    );

    let agents = Arc::new(make_atlas_126_agents());
    let laptop_folded = build_topology(
        &agents,
        "agent-coordinator",
        None,
        false,
        None,
        LayoutMode::Laptop,
    );
    assert_eq!(laptop_folded.total_agents, 126);
    assert_eq!(laptop_folded.nodes.len(), 8);
    assert_folded_decks_are_honest(&agents, &laptop_folded);
    assert_eq!(
        laptop_folded.folded_deck_counts.values().sum::<usize>(),
        118
    );
    assert!(
        laptop_folded
            .nodes
            .iter()
            .any(|n| n.id == "agent-location-stream")
    );

    let wide_folded = build_topology(
        &agents,
        "agent-coordinator",
        None,
        false,
        None,
        LayoutMode::Wide,
    );
    assert_eq!(wide_folded.nodes.len(), 12);
    assert!(
        wide_folded
            .nodes
            .iter()
            .all(|n| !n.id.starts_with("agent-w")),
        "4K board must contain zero generic worker filler cards"
    );
    assert_folded_decks_are_honest(&agents, &wide_folded);
    assert_eq!(wide_folded.folded_deck_counts.values().sum::<usize>(), 114);

    let expanded = build_topology(
        &agents,
        "agent-coordinator",
        None,
        true,
        None,
        LayoutMode::Laptop,
    );
    assert_eq!(expanded.nodes.len(), 126);
    assert!(expanded.folded_deck_counts.is_empty());

    let card_screen = Rect::new(200.0, 120.0, 256.0, 120.0);
    let [back_far, back_near] = deck_backing_rects(card_screen, 1.0);
    assert_eq!(
        (back_near.x - card_screen.x, back_near.y - card_screen.y),
        (4.0, 4.0)
    );
    assert_eq!(
        (back_far.x - card_screen.x, back_far.y - card_screen.y),
        (8.0, 8.0)
    );

    let mut cache = TreeCache::default();
    let empty_decks = HashSet::new();
    cache.sync_from_snapshot_with_decks(
        "mission-live-courier",
        "agent-coordinator",
        &agents,
        None,
        &empty_decks,
        false,
        None,
        LayoutMode::Laptop,
        TreeMetrics::DEFAULT,
    );
    assert_eq!(cache.layout.cards.len(), 8);
    assert_eq!((cache.minimap.rebuilds, cache.minimap.recounts), (1, 0));

    let events_folded = *cache
        .folded_deck_counts
        .get("agent-events")
        .expect("agent-events has folded deck");
    let map_folded = *cache
        .folded_deck_counts
        .get("agent-map-view")
        .expect("agent-map-view has folded deck");
    let mut one_deck = HashSet::new();
    one_deck.insert("agent-events".to_owned());
    cache.sync_from_snapshot_with_decks(
        "mission-live-courier",
        "agent-coordinator",
        &agents,
        None,
        &one_deck,
        false,
        None,
        LayoutMode::Laptop,
        TreeMetrics::DEFAULT,
    );
    assert_eq!(cache.layout.cards.len(), 8 + events_folded);
    assert!(cache.expanded_deck_ids.contains("agent-events"));
    assert_eq!(cache.folded_deck_counts.get("agent-events"), None);
    assert_eq!(
        cache.folded_deck_counts.get("agent-map-view"),
        Some(&map_folded)
    );
    assert_eq!(cache.minimap.rebuilds, 2);

    cache.sync_from_snapshot_with_decks(
        "mission-live-courier",
        "agent-coordinator",
        &agents,
        None,
        &empty_decks,
        false,
        None,
        LayoutMode::Laptop,
        TreeMetrics::DEFAULT,
    );
    assert_eq!(cache.layout.cards.len(), 8);
    assert!(cache.expanded_deck_ids.is_empty());
    assert_eq!(
        cache.folded_deck_counts.get("agent-events"),
        Some(&events_folded)
    );
    assert_eq!(cache.minimap.rebuilds, 3);

    let mut updated = BTreeMap::clone(&agents);
    updated.get_mut("agent-events").unwrap().state = Some(v1::AgentState::Done as i32);
    cache.sync_from_snapshot_with_decks(
        "mission-live-courier",
        "agent-coordinator",
        &Arc::new(updated),
        None,
        &empty_decks,
        false,
        None,
        LayoutMode::Laptop,
        TreeMetrics::DEFAULT,
    );
    assert_eq!((cache.minimap.rebuilds, cache.minimap.recounts), (3, 1));
}

#[test]
fn curated_board_topologies_camera_framing_and_tray_clearance() {
    let agents = make_atlas_126_agents();

    for metrics in [
        TreeMetrics::DEFAULT,
        TreeMetrics::WIDE,
        TreeMetrics::PORTRAIT,
    ] {
        let gap = metrics.sibling_pitch - metrics.card_h;
        assert!(
            gap >= 36.0 && gap - TRAY_H >= 8.0,
            "metrics {metrics:?} vertical gap {gap} must leave >= 8px below {TRAY_H}px tray"
        );
    }

    let laptop_rect = compute_layout(1440.0, 900.0, false, false);
    let laptop_topo = build_topology(
        &agents,
        "agent-coordinator",
        None,
        false,
        None,
        laptop_rect.mode,
    );
    assert_eq!(laptop_topo.nodes.len(), 8);
    assert_states_are_true(&agents, &laptop_topo);
    assert_edges_are_real(&agents, &laptop_topo);
    let laptop_layout = layout_tree(&laptop_topo.nodes, TreeMetrics::DEFAULT);
    assert_eq!(laptop_layout.card("agent-coordinator").unwrap().depth, 0);
    assert_eq!(
        laptop_layout.card("agent-location-stream").unwrap().depth,
        1
    );
    assert_eq!(laptop_layout.card("agent-client").unwrap().depth, 1);
    assert_eq!(laptop_layout.card("agent-pr-watch").unwrap().depth, 1);
    assert_eq!(laptop_layout.card("agent-events").unwrap().depth, 2);
    assert_eq!(laptop_layout.card("agent-map-view").unwrap().depth, 2);
    assert_eq!(laptop_layout.card("agent-replay-tests").unwrap().depth, 3);
    assert_eq!(laptop_layout.card("agent-route-replay").unwrap().depth, 3);
    let laptop_cam = auto_fit_camera(laptop_layout.world, &laptop_rect);
    for card in &laptop_layout.cards {
        let (sx, sy) = laptop_cam.world_to_screen((card.rect.x, card.rect.y));
        let sw = card.rect.w * laptop_cam.zoom;
        let sh = card.rect.h * laptop_cam.zoom;
        assert!(
            sx >= 0.0 && sx + sw <= laptop_rect.panel_body.w + 0.5,
            "Laptop card {} x=[{sx}, {}] clipped in {}px panel",
            card.id,
            sx + sw,
            laptop_rect.panel_body.w
        );
        assert!(
            sy >= 0.0 && sy + sh <= laptop_rect.panel_body.h + 0.5,
            "Laptop card {} y=[{sy}, {}] clipped in {}px panel",
            card.id,
            sy + sh,
            laptop_rect.panel_body.h
        );
    }
    let events_r = laptop_layout.card("agent-events").unwrap().rect;
    let map_r = laptop_layout.card("agent-map-view").unwrap().rect;
    let (ex, ey) = laptop_cam.world_to_screen((events_r.x, events_r.y));
    let events_screen = Rect::new(
        ex,
        ey,
        events_r.w * laptop_cam.zoom,
        events_r.h * laptop_cam.zoom,
    );
    let (_, my) = laptop_cam.world_to_screen((map_r.x, map_r.y));
    let tray = tray_geometry(events_screen, laptop_rect.panel_body.h, laptop_cam.zoom)
        .expect("Events tray visible at default zoom");
    assert!(!tray.flipped_above);
    assert!(
        my - tray.rect.bottom() >= 8.0,
        "Events tray bottom ({}) must clear Map view top ({my}) by >= 8px",
        tray.rect.bottom()
    );

    let wide_rect = compute_layout(2560.0, 1440.0, false, false);
    let wide_topo = build_topology(
        &agents,
        "agent-coordinator",
        None,
        false,
        None,
        wide_rect.mode,
    );
    assert_states_are_true(&agents, &wide_topo);
    assert_edges_are_real(&agents, &wide_topo);
    let wide_layout = layout_tree(&wide_topo.nodes, TreeMetrics::WIDE);
    assert_eq!(wide_layout.cards.len(), 12);
    assert_eq!(wide_layout.card("agent-coordinator").unwrap().depth, 0);
    assert_eq!(wide_layout.card("agent-quality").unwrap().depth, 1);
    assert_eq!(wide_layout.card("agent-offline-suite").unwrap().depth, 2);
    assert_eq!(wide_layout.card("agent-android-tests").unwrap().depth, 3);
    assert_eq!(
        wide_layout.card("agent-android-tests").unwrap().state,
        AgentState::Done
    );
    assert_eq!(wide_layout.card("agent-ios-tests").unwrap().depth, 3);
    assert_eq!(
        wide_layout.card("agent-ios-tests").unwrap().state,
        AgentState::Running
    );
    let wide_cam = auto_fit_camera(wide_layout.world, &wide_rect);
    let coord_r = wide_layout.card("agent-coordinator").unwrap().rect;
    let (cx, cy) = wide_cam.world_to_screen((coord_r.x, coord_r.y));
    assert!(cx >= 0.0 && cy >= 0.0, "Coordinator must be onscreen in 4K");
    for card in &wide_layout.cards {
        let (sx, sy) = wide_cam.world_to_screen((card.rect.x, card.rect.y));
        assert!(
            sx >= 0.0 && sx + card.rect.w * wide_cam.zoom <= wide_rect.panel_body.w + 0.5,
            "4K card {} clipped horizontally",
            card.id
        );
        assert!(
            sy >= 0.0 && sy + card.rect.h * wide_cam.zoom <= wide_rect.panel_body.h + 0.5,
            "4K card {} clipped vertically",
            card.id
        );
    }

    let portrait_rect = compute_layout(1080.0, 1920.0, false, false);
    let portrait_topo = build_topology(
        &agents,
        "agent-coordinator",
        None,
        false,
        None,
        portrait_rect.mode,
    );
    let portrait_layout = layout_tree(&portrait_topo.nodes, TreeMetrics::PORTRAIT);
    let portrait_cam = auto_fit_camera(portrait_layout.world, &portrait_rect);
    assert_eq!(lod_for_zoom(portrait_cam.zoom), Lod::Full);
    for card in &portrait_layout.cards {
        let (sx, sy) = portrait_cam.world_to_screen((card.rect.x, card.rect.y));
        assert!(
            sx >= 0.0 && sx + card.rect.w * portrait_cam.zoom <= portrait_rect.panel_body.w + 0.5,
            "Portrait card {} clipped horizontally",
            card.id
        );
        assert!(
            sy >= 0.0 && sy + card.rect.h * portrait_cam.zoom <= portrait_rect.panel_body.h + 0.5,
            "Portrait card {} clipped vertically",
            card.id
        );
    }
}

#[test]
fn arc_cache_zero_clones_and_minimap_silhouette_links() {
    let agents = Arc::new(make_atlas_126_agents());
    let mut cache = TreeCache::default();
    cache.sync_from_snapshot(
        "mission-live-courier",
        "agent-coordinator",
        &agents,
        None,
        false,
        None,
        LayoutMode::Laptop,
        TreeMetrics::DEFAULT,
    );
    let layout_ptr = Arc::clone(&cache.layout);
    let folded_ptr = Arc::clone(&cache.folded_deck_counts);
    let minimap_ptr = Arc::clone(&cache.minimap);
    assert!(
        !cache.minimap.links.is_empty() && cache.minimap.links.len() <= MINIMAP_BUCKETS_MAX,
        "minimap silhouette links must be populated and bounded"
    );

    for id in ["agent-coordinator", "agent-map-view", "agent-route-replay"] {
        cache.sync_from_snapshot(
            "mission-live-courier",
            "agent-coordinator",
            &agents,
            None,
            false,
            Some(id),
            LayoutMode::Laptop,
            TreeMetrics::DEFAULT,
        );
        assert!(Arc::ptr_eq(&cache.layout, &layout_ptr));
        assert!(Arc::ptr_eq(&cache.folded_deck_counts, &folded_ptr));
        assert!(Arc::ptr_eq(&cache.minimap, &minimap_ptr));
    }
}

#[test]
fn hover_tracker_seam_preservation_and_exit_hygiene() {
    let mut tracker = HoverTracker::default();
    assert_eq!(
        tracker
            .on_card_hover("agent-map-view", true, false)
            .as_deref(),
        Some("agent-map-view")
    );
    // Card leave fires BEFORE tray enter while pointer crosses 0px seam into attached tray.
    assert_eq!(
        tracker
            .on_card_hover("agent-map-view", false, true)
            .as_deref(),
        Some("agent-map-view")
    );
    assert_eq!(
        tracker
            .on_tray_hover("agent-map-view", true, false)
            .as_deref(),
        Some("agent-map-view")
    );
    // Moving back across seam from tray into card preserves hover.
    assert_eq!(
        tracker
            .on_tray_hover("agent-map-view", false, true)
            .as_deref(),
        Some("agent-map-view")
    );
    // Re-entering tray then exiting into empty canvas clears hover cleanly.
    assert_eq!(
        tracker
            .on_tray_hover("agent-map-view", true, false)
            .as_deref(),
        Some("agent-map-view")
    );
    assert_eq!(
        tracker
            .on_card_hover("agent-map-view", false, false)
            .as_deref(),
        Some("agent-map-view")
    );
    assert_eq!(tracker.on_tray_hover("agent-map-view", false, false), None);

    // Drag-pan or wheel-zoom clears hover immediately.
    tracker.on_card_hover("agent-events", true, false);
    tracker.clear();
    assert_eq!(tracker.active(), None);
}

#[test]
fn hover_tray_traversal_survives_zero_gap_and_grace_timer() {
    let t0 = Instant::now();
    // Seam crossing: tray enter keeps hover alive, so card leave arms no grace timer.
    let mut hover = HoverTrayState::default();
    hover.enter_card("a", t0);
    hover.enter_tray("a", t0);
    assert!(hover.leave_card("a", false, t0).is_none());
    assert_eq!(CLOSE_GRACE_MS, 180);
    assert!(!hover.fire_grace_timer(
        "a",
        hover.generation,
        false,
        t0 + Duration::from_millis(180)
    ));
    assert_eq!(hover.active_agent(), Some("a"));
    assert!(hover.pointer_in_tray);

    // Card leave first, tray enter within grace: the pending timer is rejected.
    let mut seam = HoverTrayState::default();
    seam.enter_card("a", t0);
    let token = seam.leave_card("a", false, t0).expect("grace token");
    seam.enter_tray("a", t0 + Duration::from_millis(1));
    assert!(!seam.fire_grace_timer(
        "a",
        token.generation,
        false,
        t0 + Duration::from_millis(180)
    ));
    assert_eq!(seam.active_agent(), Some("a"));

    let mut h = HoverTrayState::default();
    h.enter_card("a", t0);
    h.enter_tray("a", t0);
    assert!(h.leave_card("a", false, t0).is_none());
    let token = h
        .leave_tray("a", false, t0)
        .expect("grace token on full exit");
    assert!(h.fire_grace_timer(
        "a",
        token.generation,
        false,
        t0 + Duration::from_millis(180)
    ));
}

#[test]
fn hover_stale_grace_timer_cannot_close_next_card() {
    let t0 = Instant::now();
    let mut hover = HoverTrayState::default();
    hover.enter_card("a", t0);
    let stale = hover.leave_card("a", false, t0).expect("token for A");
    hover.enter_card("b", t0 + Duration::from_millis(10));
    let fire = t0 + Duration::from_millis(180);
    assert!(!hover.fire_grace_timer(&stale.agent_id, stale.generation, false, fire));
    assert_eq!(hover.active_agent(), Some("b"));
    assert!(hover.pointer_in_card);

    let mut again = HoverTrayState::default();
    again.enter_card("a", t0);
    let stale = again.leave_card("a", false, t0).expect("token");
    again.enter_card("a", t0 + Duration::from_millis(50));
    assert!(!again.fire_grace_timer("a", stale.generation, false, fire));
}

#[test]
fn hover_border_glide_is_ease_out_cubic_and_stops_repainting() {
    let t0 = Instant::now();
    let mut hover = HoverTrayState::default();
    hover.enter_card("a", t0);
    assert!(hover.is_animating());
    assert_eq!(OPEN_ANIM_MS, 140);
    let mut prev = 0.0;
    for ms in [20, 50, 90, 120] {
        assert!(hover.advance_animation(t0 + Duration::from_millis(ms)));
        let want = ease_out_cubic(ms as f32 / 140.0);
        assert!((hover.progress_for("a") - want).abs() < 1e-3);
        assert!(hover.progress_for("a") > prev);
        assert!(hover.is_animating());
        prev = hover.progress_for("a");
    }
    assert!(hover.advance_animation(t0 + Duration::from_millis(140)));
    assert_eq!(hover.progress_for("a"), 1.0);
    assert!(!hover.is_animating());
    assert!(!hover.advance_animation(t0 + Duration::from_millis(500)));
}

#[test]
fn more_button_anchor_matches_tray_geometry_and_opens_unified_menu() {
    let layout = compute_layout(1440.0, 900.0, false, false);
    let card = Rect::new(100.0, 200.0, 256.0, 120.0);
    let geom = tray_geometry(card, layout.panel_body.h, 1.0).expect("tray");
    assert_eq!(geom.rect.h, TRAY_H);
    let anchor = more_button_menu_anchor(&layout, geom);
    let button_left = layout.panel_body.x + geom.rect.right() - 1.0 - 6.0 - MORE_BUTTON_W;
    assert_eq!(anchor.x, button_left.round());
    assert_eq!(
        anchor.y,
        (layout.panel_body.y + geom.rect.bottom() + 4.0).round()
    );
    assert!(anchor.x >= layout.panel_body.x + geom.rect.x);

    let more = tray_of("worker", v1::AgentState::Running)
        .into_iter()
        .last()
        .unwrap();
    assert_eq!(more.kind, TrayActionKind::More);
    assert_eq!(AgentAction::ALL.len(), 10);
}

#[tokio::test]
async fn mission_switch_syncs_tree_queue_and_transcript_interests() {
    let connected = connect(BackendMode::Shadow)
        .await
        .expect("shadow backend connects");
    let store = AkortStore::new(
        connected.client.clone(),
        DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        },
    );
    let initial = bootstrap_store(&store).await.expect("store bootstraps");
    assert_eq!(initial, MISSION_LIVE);
    let before = store.snapshot();
    let tree_gen_before = before.interest("tree").unwrap().generation;
    let queue_gen_before = before.interest("coordinator-queue").unwrap().generation;
    let transcript_gen_before = before
        .interest("coordinator-transcript")
        .unwrap()
        .generation;

    sync_mission_interests(&store, MISSION_SEARCH)
        .await
        .expect("switching mission reopens interests");

    let after = store.snapshot();
    assert!(after.agents.contains_key("agent-sr-root"));
    for (id, prev) in [
        ("tree", tree_gen_before),
        ("coordinator-queue", queue_gen_before),
        ("coordinator-transcript", transcript_gen_before),
    ] {
        let status = after.interest(id).expect("interest exists");
        assert!(
            status.generation > prev,
            "interest `{id}` generation did not advance: {} vs {prev}",
            status.generation
        );
        assert_eq!(status.phase, InterestPhase::Live);
    }
    store.close();
}

#[test]
fn keyboard_navigation_canvas_and_outline_parity() {
    let nodes = vec![
        TreeNodeInput {
            id: "root".to_owned(),
            parent_id: None,
            order: 0,
            state: AgentState::Waiting,
        },
        TreeNodeInput {
            id: "lead-a".to_owned(),
            parent_id: Some("root".to_owned()),
            order: 1,
            state: AgentState::Running,
        },
        TreeNodeInput {
            id: "lead-b".to_owned(),
            parent_id: Some("root".to_owned()),
            order: 2,
            state: AgentState::Waiting,
        },
        TreeNodeInput {
            id: "child-a1".to_owned(),
            parent_id: Some("lead-a".to_owned()),
            order: 3,
            state: AgentState::Done,
        },
    ];
    let layout = layout_tree(&nodes, TreeMetrics::DEFAULT);

    assert_eq!(
        navigate_tree(&layout, Some("root"), TreeNavDir::Right, false).as_deref(),
        Some("lead-a")
    );
    assert_eq!(
        navigate_tree(&layout, Some("lead-a"), TreeNavDir::Down, false).as_deref(),
        Some("lead-b")
    );
    assert_eq!(
        navigate_tree(&layout, Some("lead-b"), TreeNavDir::Up, false).as_deref(),
        Some("lead-a")
    );
    assert_eq!(
        navigate_tree(&layout, Some("lead-a"), TreeNavDir::Right, false).as_deref(),
        Some("child-a1")
    );
    assert_eq!(
        navigate_tree(&layout, Some("child-a1"), TreeNavDir::Left, false).as_deref(),
        Some("lead-a")
    );

    // Outline traverses in strict pre-order: root -> lead-a -> child-a1 -> lead-b.
    let s1 = navigate_tree(&layout, Some("root"), TreeNavDir::Down, true).unwrap();
    let s2 = navigate_tree(&layout, Some(&s1), TreeNavDir::Down, true).unwrap();
    let s3 = navigate_tree(&layout, Some(&s2), TreeNavDir::Down, true).unwrap();
    assert_eq!(
        (s1.as_str(), s2.as_str(), s3.as_str()),
        ("lead-a", "child-a1", "lead-b")
    );
}

#[test]
fn minimap_cache_bounded_and_camera_invariant() {
    for count in [199usize, 2_499usize] {
        let nodes = make_broad_tree(count);
        let layout = layout_tree(&nodes, TreeMetrics::DEFAULT);
        let mut cache = MinimapCache::default();
        assert!(cache.sync(&layout, 1, 1));
        assert!(
            cache.buckets.len() <= MINIMAP_BUCKETS_MAX,
            "buckets {} exceeded {MINIMAP_BUCKETS_MAX}",
            cache.buckets.len()
        );
        assert_eq!(
            cache.buckets.iter().map(Bucket::total).sum::<u32>() as usize,
            nodes.len()
        );

        let mut camera = Camera::default();
        let mm = Rect::new(0.0, 0.0, 206.0, 150.0);
        for step in 0..150 {
            camera.pan = (step as f32 * 13.0, step as f32 * 29.0);
            camera.zoom_at((350.0, 220.0), 0.35 + (step % 12) as f32 * 0.12);
            assert!(
                !cache.sync(&layout, 1, 1),
                "camera move must never rebuild cache"
            );
            let vp = cache.viewport_rect(&camera, 1490.0, 1330.0, mm);
            assert_eq!(rect_outline(vp).len(), 4);
        }
        assert_eq!((cache.rebuilds, cache.recounts), (1, 0));

        assert!(cache.sync(&layout, 1, 2));
        assert_eq!((cache.rebuilds, cache.recounts), (1, 1));
        assert!(cache.sync(&layout, 2, 2));
        assert_eq!((cache.rebuilds, cache.recounts), (2, 1));
    }
}

#[test]
fn bench_120fps_tree_and_minimap() {
    const WARMUP: usize = 30;
    const ITERS: usize = 250;

    // Tier 1: 200 expanded nodes, 199 edges — full topology layout + cull + minimap rebuild + viewport rect.
    let tier1_cases = [
        (
            "200-broad-712px-full",
            make_broad_tree(199),
            TreeMetrics::DEFAULT,
            712.0,
            790.0,
            1.0_f32,
        ),
        (
            "200-broad-1490px-compact",
            make_broad_tree(199),
            TreeMetrics::WIDE,
            1490.0,
            1330.0,
            0.6,
        ),
        (
            "200-deep-1490px-micro",
            make_deep_tree(200),
            TreeMetrics::WIDE,
            1490.0,
            1330.0,
            0.35,
        ),
    ];

    for (name, nodes, metrics, vw, vh, zoom) in &tier1_cases {
        assert_eq!(nodes.len(), 200);
        let mut cache = MinimapCache::default();
        let mm = Rect::new(0.0, 0.0, 206.0, 150.0);
        let mut samples = Vec::with_capacity(ITERS);

        for iter in 0..(WARMUP + ITERS) {
            let rev = (iter + 1) as u64;
            let camera = Camera {
                pan: (0.0, (iter % 10) as f32 * 40.0),
                zoom: *zoom,
            };
            let t0 = Instant::now();
            let layout = layout_tree(black_box(nodes), *metrics);
            let visible = cull(&layout, &camera, *vw, *vh);
            let changed = cache.sync(&layout, rev, rev);
            let vp = cache.viewport_rect(&camera, *vw, *vh, mm);
            let lines = rect_outline(vp);
            black_box((&visible.cards, &visible.edges, changed, lines));
            let dt = t0.elapsed();
            if iter >= WARMUP {
                samples.push(dt);
            }
        }
        samples.sort_unstable();
        let p50 = percentile(&samples, 0.50);
        let p95 = percentile(&samples, 0.95);
        let p99 = percentile(&samples, 0.99);
        assert_eq!(cache.rebuilds as usize, WARMUP + ITERS);
        assert!(cache.buckets.len() <= MINIMAP_BUCKETS_MAX);
        println!(
            "[tier1] {name}: nodes=200 edges=199 buckets={} p50={:.1}us p95={:.1}us ({:.3}ms) p99={:.1}us",
            cache.buckets.len(),
            p50.as_secs_f64() * 1e6,
            p95.as_secs_f64() * 1e6,
            p95.as_secs_f64() * 1e3,
            p99.as_secs_f64() * 1e6,
        );
        let budget = if cfg!(debug_assertions) {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(2)
        };
        assert!(
            p95 < budget,
            "{name} p95 {:?} exceeded budget {:?}",
            p95,
            budget
        );
    }

    // Tier 2: 2,001 expanded nodes vs 4,001 expanded nodes at identical visible density — camera pan/zoom + cached minimap.
    let nodes_2k = make_branch_tree(100, 19); // 1 + 100 * 20 = 2,001 nodes
    let nodes_4k = make_branch_tree(200, 19); // 1 + 200 * 20 = 4,001 nodes
    assert_eq!(nodes_2k.len(), 2_001);
    assert_eq!(nodes_4k.len(), 4_001);

    let measure_camera_frames = |label: &str,
                                 nodes: &[TreeNodeInput]|
     -> (Duration, usize, usize) {
        let layout = layout_tree(nodes, TreeMetrics::DEFAULT);
        let mut minimap = MinimapCache::default();
        assert!(minimap.sync(&layout, 1, 1));
        assert!(minimap.buckets.len() <= MINIMAP_BUCKETS_MAX);
        let mm = Rect::new(0.0, 0.0, 206.0, 150.0);
        let (vw, vh) = (1490.0_f32, 1330.0_f32);
        let mut samples = Vec::with_capacity(ITERS);
        let mut total_visited = 0usize;
        let mut total_visible_cards = 0usize;
        let mut total_visible_edges = 0usize;

        for iter in 0..(WARMUP + ITERS) {
            let mut camera = Camera {
                pan: (0.0, 4_000.0 + (iter % 25) as f32 * 45.0),
                zoom: 1.0,
            };
            let target_zoom = match iter % 3 {
                0 => 1.0,
                1 => 0.65,
                _ => 0.4,
            };
            camera.zoom_at((vw * 0.5, vh * 0.5), target_zoom);

            let t0 = Instant::now();
            let visible = cull(&layout, &camera, vw, vh);
            let projected = project_visible_cards(&layout, &visible, &camera);
            let curves: Vec<[(f32, f32); 4]> = visible
                .edges
                .iter()
                .map(|&(p, c)| {
                    edge_curve(
                        camera.world_to_screen(layout.cards[p].right_mid()),
                        camera.world_to_screen(layout.cards[c].left_mid()),
                    )
                })
                .collect();
            let rebuilt = minimap.sync(&layout, 1, 1);
            let vp = minimap.viewport_rect(&camera, vw, vh, mm);
            let lines = rect_outline(vp);
            let _lod = lod_for_zoom(camera.zoom);
            black_box((&projected, &curves, rebuilt, lines));
            let dt = t0.elapsed();

            assert!(!rebuilt, "camera frame must never rebuild minimap cache");
            if iter >= WARMUP {
                samples.push(dt);
                total_visited += visible.visited;
                total_visible_cards += visible.cards.len();
                total_visible_edges += visible.edges.len();
            }
        }
        assert_eq!((minimap.rebuilds, minimap.recounts), (1, 0));
        samples.sort_unstable();
        let p50 = percentile(&samples, 0.50);
        let p95 = percentile(&samples, 0.95);
        let p99 = percentile(&samples, 0.99);
        let avg_visited = total_visited / ITERS;
        let avg_cards = total_visible_cards / ITERS;
        let avg_edges = total_visible_edges / ITERS;
        println!(
            "[tier2] {label}: nodes={} buckets={} rebuilds={} avg_cards={avg_cards} avg_edges={avg_edges} avg_visited={avg_visited} p50={:.1}us p95={:.1}us ({:.3}ms) p99={:.1}us",
            nodes.len(),
            minimap.buckets.len(),
            minimap.rebuilds,
            p50.as_secs_f64() * 1e6,
            p95.as_secs_f64() * 1e6,
            p95.as_secs_f64() * 1e3,
            p99.as_secs_f64() * 1e6,
        );
        let budget = if cfg!(debug_assertions) {
            Duration::from_millis(40)
        } else {
            Duration::from_millis(4)
        };
        assert!(
            p95 < budget,
            "{label} p95 {:?} exceeded budget {:?}",
            p95,
            budget
        );
        (p95, avg_visited, minimap.buckets.len())
    };

    let (_p95_2k, visited_2k, buckets_2k) = measure_camera_frames("2001-nodes-camera", &nodes_2k);
    let (_p95_4k, visited_4k, buckets_4k) = measure_camera_frames("4001-nodes-camera", &nodes_4k);

    // Proof of O(visible + minimap_buckets): doubling offscreen branches keeps visited primitives bounded & constant.
    assert!(buckets_2k <= MINIMAP_BUCKETS_MAX && buckets_4k <= MINIMAP_BUCKETS_MAX);
    assert!(
        visited_2k < 400 && visited_4k < 400,
        "expected O(visible) culling, got visited_2k={visited_2k} visited_4k={visited_4k}"
    );
    assert_eq!(
        visited_2k, visited_4k,
        "offscreen branches must not increase per-frame visited primitives"
    );
}

#[test]
fn per_deck_expand_and_refold_preserves_true_states_and_sibling_decks() {
    let agents = make_atlas_126_agents();
    let empty = HashSet::new();
    let folded = build_topology_with_decks(
        &agents,
        "agent-coordinator",
        None,
        &empty,
        false,
        None,
        LayoutMode::Laptop,
    );
    assert_eq!(folded.nodes.len(), 8);
    assert!(folded.expanded_deck_ids.is_empty());
    assert_states_are_true(&agents, &folded);
    assert_edges_are_real(&agents, &folded);
    assert_folded_decks_are_honest(&agents, &folded);

    let events_hidden = folded.folded_deck_counts["agent-events"];
    let map_hidden = folded.folded_deck_counts["agent-map-view"];
    assert!(events_hidden > 0 && map_hidden > 0);

    let mut expanded_events = HashSet::new();
    expanded_events.insert("agent-events".to_owned());
    let unfolded = build_topology_with_decks(
        &agents,
        "agent-coordinator",
        None,
        &expanded_events,
        false,
        None,
        LayoutMode::Laptop,
    );
    assert_eq!(unfolded.nodes.len(), 8 + events_hidden);
    assert!(unfolded.expanded_deck_ids.contains("agent-events"));
    assert_eq!(unfolded.folded_deck_counts.get("agent-events"), None);
    assert_eq!(
        unfolded.folded_deck_counts.get("agent-map-view"),
        Some(&map_hidden)
    );
    assert_states_are_true(&agents, &unfolded);
    assert_edges_are_real(&agents, &unfolded);
    assert_folded_decks_are_honest(&agents, &unfolded);

    let refolded = build_topology_with_decks(
        &agents,
        "agent-coordinator",
        None,
        &empty,
        false,
        None,
        LayoutMode::Laptop,
    );
    assert_eq!(refolded.nodes.len(), 8);
    assert!(refolded.expanded_deck_ids.is_empty());
    assert_eq!(
        refolded.folded_deck_counts.get("agent-events"),
        Some(&events_hidden)
    );
    assert_folded_decks_are_honest(&agents, &refolded);
}

#[test]
fn camera_writes_stay_inside_the_owning_view_state() {
    let layout = compute_layout(1100.0, 820.0, false, false);
    let world = Rect::new(0.0, 0.0, 900.0, 600.0);
    let main = TreeViewState::default();
    let mut popout = TreeViewState::default();
    let mut cam = effective_camera(&popout, &layout, world);
    cam.zoom_at((100.0, 100.0), cam.zoom * 1.25);
    write_camera(&mut popout, &layout, cam);
    assert!(popout.camera_custom);
    assert_eq!(main, TreeViewState::default());
    let reread = effective_camera(&popout, &layout, world);
    assert!((reread.zoom - cam.zoom).abs() < 1e-4);
    assert!((reread.pan.0 - cam.pan.0).abs() < 1e-3 && (reread.pan.1 - cam.pan.1).abs() < 1e-3);
    popout.reset_camera();
    assert_eq!(
        effective_camera(&popout, &layout, world),
        effective_camera(&main, &layout, world)
    );
}

#[test]
fn default_fit_keeps_deck_stacks_inside_and_hides_the_minimap() {
    let agents = make_atlas_126_agents();
    for (w, h) in [(1440.0, 900.0), (1512.0, 960.0), (2560.0, 1440.0)] {
        let rects = compute_layout(w, h, false, false);
        let topo = build_topology(&agents, "agent-coordinator", None, false, None, rects.mode);
        let layout = layout_tree(&topo.nodes, metrics_for_layout(&rects));
        let body = rects.panel_body;
        let camera = auto_fit_camera(layout.world, &rects);
        for card in &layout.cards {
            let (x, y) = camera.world_to_screen((card.rect.x, card.rect.y));
            let screen = Rect::new(x, y, card.rect.w * camera.zoom, card.rect.h * camera.zoom);
            for backing in deck_backing_rects(screen, camera.zoom) {
                assert!(backing.right() <= body.w, "{} clips at {w}x{h}", card.id);
                assert!(backing.bottom() <= body.h, "{} clips at {w}x{h}", card.id);
            }
        }
        assert!(!graph_exceeds_viewport(
            layout.world,
            &camera,
            body.w,
            body.h
        ));
        let mut panned = camera;
        panned.pan.0 += 200.0;
        assert!(graph_exceeds_viewport(
            layout.world,
            &panned,
            body.w,
            body.h
        ));
    }
}
