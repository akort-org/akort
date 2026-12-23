//! Window keys, thread links, view stems and grid pins.

use akort_client::shadow::atlas::{
    AGENT_CLIENT, AGENT_EVENTS, AGENT_LOCATION_STREAM, AGENT_MAP_VIEW, MISSION_LIVE, PR_248,
    THREAD_MAP_VIEW,
};

use crate::session::{
    AgentAction, AgentTarget, MAX_GRID_PINS, PanelTab, PinGridOutcome, PopoutSurface, VIEW_STEMS,
    WindowKey, agent, pin_or_toggle_grid_agent,
};

fn key(mission_id: &str, surface: PopoutSurface, target_id: &str) -> WindowKey {
    WindowKey {
        mission_id: mission_id.to_owned(),
        surface,
        target_id: target_id.to_owned(),
    }
}

#[test]
fn interest_suffix_is_stable_sanitized_and_unique_per_key() {
    let tree = key(
        "mission-live-courier",
        PopoutSurface::Tree,
        "mission-live-courier",
    );
    assert_eq!(
        tree.interest_suffix(),
        "mission-live-courier-tree-mission-live-courier"
    );
    let agent = key(
        "mission-live-courier",
        PopoutSurface::Agent,
        "agent/Map view",
    );
    assert_eq!(
        agent.interest_suffix(),
        "mission-live-courier-agent-agent-map-view"
    );
    assert_ne!(
        tree.interest_suffix(),
        key("mission-search", PopoutSurface::Tree, "mission-search").interest_suffix()
    );
}

#[test]
fn grid_pin_cap_rejects_fifth_and_toggles_existing_pin() {
    let mut pins = vec![
        AGENT_LOCATION_STREAM.to_owned(),
        AGENT_MAP_VIEW.to_owned(),
        AGENT_CLIENT.to_owned(),
        AGENT_EVENTS.to_owned(),
    ];
    assert_eq!(
        pin_or_toggle_grid_agent(&mut pins, "agent-quality"),
        PinGridOutcome::AtLimit
    );
    assert_eq!(pins.len(), MAX_GRID_PINS);
    assert!(!pins.iter().any(|id| id == "agent-quality"));

    assert_eq!(
        pin_or_toggle_grid_agent(&mut pins, AGENT_EVENTS),
        PinGridOutcome::Unpinned
    );
    assert_eq!(pins.len(), 3);

    assert_eq!(
        pin_or_toggle_grid_agent(&mut pins, "agent-quality"),
        PinGridOutcome::Pinned
    );
    assert_eq!(pins.len(), MAX_GRID_PINS);
    assert!(pins.iter().any(|id| id == "agent-quality"));
}

#[test]
fn canonical_thread_link_and_view_stem_contracts() {
    let target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_MAP_VIEW.to_owned(),
        thread_id: THREAD_MAP_VIEW.to_owned(),
    };
    assert_eq!(
        target.canonical_thread_link(),
        "akort://mission/mission-live-courier/agent/agent-map-view/thread/thread-map-view"
    );
    assert_eq!(AgentAction::ALL.len(), 10);
    assert_eq!(VIEW_STEMS.len(), 57);
    assert!(VIEW_STEMS.contains(&"imports"));
    assert!(VIEW_STEMS.contains(&"131-inline-agent-chat"));
    assert!(VIEW_STEMS.contains(&"102-veteran"));
    assert!(VIEW_STEMS.contains(&"130-agent-menu"));
    assert!(VIEW_STEMS.contains(&"w2-tree"));
    assert!(VIEW_STEMS.contains(&"w2-new-thread-popover"));
    assert!(VIEW_STEMS.contains(&"w2-context-handoff"));
    assert!(VIEW_STEMS.contains(&"w2-account-popover"));
    assert!(VIEW_STEMS.contains(&"w2-environments-3mode"));
    assert!(VIEW_STEMS.contains(&"w2-portrait"));
    assert!(VIEW_STEMS.contains(&"w2-4k"));
    assert!(VIEW_STEMS.contains(&"w2-onboarding-connect"));
    assert!(VIEW_STEMS.contains(&"w2-onboarding-project"));
    assert!(VIEW_STEMS.contains(&"w2-onboarding-stages"));
    assert!(VIEW_STEMS.contains(&"w2-onboarding-launch"));
}

#[test]
fn active_popout_key_only_allows_detachable_surfaces() {
    let inline = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_MAP_VIEW.to_owned(),
        thread_id: THREAD_MAP_VIEW.to_owned(),
    };
    assert_eq!(
        agent::resolve_active_popout_key(
            false,
            false,
            Some(&inline),
            PanelTab::Tree,
            MISSION_LIVE,
            None,
            None,
            PR_248,
        ),
        Some(WindowKey::agent(MISSION_LIVE, AGENT_MAP_VIEW))
    );
    assert_eq!(
        agent::resolve_active_popout_key(
            false,
            false,
            None,
            PanelTab::Tree,
            MISSION_LIVE,
            Some(AGENT_MAP_VIEW),
            Some(MISSION_LIVE),
            PR_248,
        ),
        Some(WindowKey::agent(MISSION_LIVE, AGENT_MAP_VIEW))
    );
    assert_eq!(
        agent::resolve_active_popout_key(
            false,
            false,
            None,
            PanelTab::Grid,
            MISSION_LIVE,
            None,
            None,
            PR_248,
        ),
        Some(WindowKey::grid(MISSION_LIVE))
    );
    assert_eq!(
        agent::resolve_active_popout_key(
            false,
            false,
            None,
            PanelTab::Plan,
            MISSION_LIVE,
            None,
            None,
            PR_248,
        ),
        Some(WindowKey::plan(MISSION_LIVE))
    );
    assert_eq!(
        agent::resolve_active_popout_key(
            false,
            false,
            None,
            PanelTab::Prs,
            MISSION_LIVE,
            None,
            None,
            PR_248,
        ),
        Some(WindowKey::prs(MISSION_LIVE, PR_248))
    );
    assert_eq!(
        agent::resolve_active_popout_key(
            false,
            false,
            None,
            PanelTab::NeedsYou,
            MISSION_LIVE,
            Some(AGENT_MAP_VIEW),
            Some(MISSION_LIVE),
            PR_248,
        ),
        None
    );
    assert_eq!(
        agent::resolve_active_popout_key(
            false,
            false,
            None,
            PanelTab::Details,
            MISSION_LIVE,
            Some(AGENT_MAP_VIEW),
            Some(MISSION_LIVE),
            PR_248,
        ),
        None
    );
    assert_eq!(
        agent::resolve_active_popout_key(
            true,
            false,
            Some(&inline),
            PanelTab::Tree,
            MISSION_LIVE,
            Some(AGENT_MAP_VIEW),
            Some(MISSION_LIVE),
            PR_248,
        ),
        None
    );
    assert_eq!(
        agent::resolve_active_popout_key(
            false,
            true,
            None,
            PanelTab::Grid,
            MISSION_LIVE,
            None,
            None,
            PR_248,
        ),
        None
    );
}
