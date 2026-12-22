//! Environments: 3-mode remote connect, sovereign machines and their real routes.

mod connect;
mod detail;
mod devices;
mod machines;

use std::collections::{HashMap, HashSet};

use akort_client::StoreSnapshot;
use chrono::DateTime;
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, Entity, EntityId, Global, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::layout::{LayoutMode, LayoutRects};
use crate::session::{DesktopSession, EnvTab, ManagementView, RemoteConnectMode, SettingsTab};
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme::{self, Token};
use crate::v1;
use crate::views::settings::nav::{SettingsSection, settings_frame};
use crate::views::settings::widgets::{col, page_scroll, row};

const SEARCH_INPUT_KEY: &str = "env-machine-search";
const TS_IP_INPUT_KEY: &str = "env-connect-ts-ip";
const TS_CODE_INPUT_KEY: &str = "env-connect-ts-code";
const DIRECT_HOST_INPUT_KEY: &str = "env-connect-direct-host";
const LINK_UNAVAILABLE: &str = "Pairing from the app is not available yet";
const HANDOFF_UNAVAILABLE: &str = "Moving a thread to another machine is not available yet";
/// Why a live session cannot sign in to sync; no RPC backs the coordination account.
pub(in crate::views) const SYNC_UNAVAILABLE: &str =
    "Signing in to sync is not available in the app yet. Your workspace stays on this machine.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum MachinesSubTab {
    #[default]
    Machines,
    PairedDevices,
    Handoffs,
}

#[derive(Default)]
struct EnvUiState {
    sub_tab: MachinesSubTab,
    selected_env: String,
    search_query: String,
    portrait_picker_open: bool,
    direct_tls_verified: bool,
    direct_firewall_configured: bool,
    ts_ip: String,
    ts_code: String,
    direct_host: String,
    paired_devices: HashMap<String, devices::PairedDevices>,
    subscribed_inputs: HashSet<EntityId>,
}

impl Global for EnvUiState {}

fn ui_state(cx: &mut App) -> &mut EnvUiState {
    cx.default_global()
}

fn bound_input(
    key: &'static str,
    placeholder: &'static str,
    monospace: bool,
    cx: &mut Context<DesktopSession>,
    on_change: fn(&mut EnvUiState, String),
) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line(placeholder);
    cfg.monospace = monospace;
    cfg.font_size = if monospace {
        theme::size::MONO_LOG
    } else {
        theme::size::CHROME
    };
    cfg.line_height = if monospace {
        theme::size::MONO_LOG_LINE
    } else {
        18.0
    };
    let input = input_for(key, cfg, cx);
    let id = input.entity_id();
    if ui_state(cx).subscribed_inputs.insert(id) {
        cx.subscribe(&input, move |_session, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                on_change(ui_state(cx), next.clone());
                cx.notify();
            }
        })
        .detach();
    }
    input
}

fn env_id_of(env: &v1::Environment) -> &str {
    env.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

fn route_kind_label(kind: Option<i32>) -> &'static str {
    match kind.and_then(|k| v1::ConnectionRouteKind::try_from(k).ok()) {
        Some(v1::ConnectionRouteKind::Local) => "Local",
        Some(v1::ConnectionRouteKind::Lan) => "LAN",
        Some(v1::ConnectionRouteKind::Tailscale) => "Tailscale",
        Some(v1::ConnectionRouteKind::Ssh) => "SSH",
        Some(v1::ConnectionRouteKind::SelfHostedRelay) => "Self-hosted relay",
        Some(v1::ConnectionRouteKind::DirectPublic) => "Direct public",
        None => "Route",
    }
}

fn is_local_environment(session: &DesktopSession, env_id: &str) -> bool {
    if env_id.is_empty() {
        return false;
    }
    session
        .snapshot
        .preferred_route(env_id)
        .is_some_and(|route| route.kind == Some(v1::ConnectionRouteKind::Local as i32))
        || (!session.snapshot.environment_id.is_empty()
            && env_id == session.snapshot.environment_id)
}

fn env_transport_label(session: &DesktopSession, env_id: &str) -> &'static str {
    if let Some(route) = session.snapshot.preferred_route(env_id) {
        return route_kind_label(route.kind);
    }
    if is_local_environment(session, env_id) {
        "Local"
    } else {
        "Unconfigured"
    }
}

fn resolve_selected_environment<'a>(
    session: &'a DesktopSession,
    selected_env: &str,
    envs: &[&'a v1::Environment],
) -> Option<&'a v1::Environment> {
    if !selected_env.is_empty()
        && let Some(env) = session.snapshot.environments.get(selected_env)
    {
        return Some(env);
    }
    if !session.snapshot.environment_id.is_empty()
        && let Some(env) = session
            .snapshot
            .environments
            .get(&session.snapshot.environment_id)
    {
        return Some(env);
    }
    envs.first().copied()
}

fn format_proto_ts(seconds: i64, nanos: i32) -> String {
    let nanos = nanos.clamp(0, 999_999_999) as u32;
    DateTime::from_timestamp(seconds, nanos)
        .map(|dt| dt.format("%H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "Unknown".to_owned())
}

fn env_latency_label(env: &v1::Environment) -> String {
    if env.stale_since.is_some() {
        return "Offline".to_owned();
    }
    match env.latency_ms {
        Some(0) => "<1 ms".to_owned(),
        Some(ms) => format!("{ms} ms"),
        None => "—".to_owned(),
    }
}

fn env_summary(session: &DesktopSession, env: &v1::Environment) -> String {
    let id = env_id_of(env);
    let transport = env_transport_label(session, id);
    format!("{transport} · {}", env_latency_label(env))
}

fn live_environments<'a>(session: &'a DesktopSession, query: &str) -> Vec<&'a v1::Environment> {
    let needle = query.trim().to_ascii_lowercase();
    let mut envs: Vec<&v1::Environment> = session
        .snapshot
        .environments
        .values()
        .filter(|env| {
            if needle.is_empty() {
                return true;
            }
            let id = env_id_of(env);
            let transport = env_transport_label(session, id);
            env.name.to_ascii_lowercase().contains(&needle)
                || id.to_ascii_lowercase().contains(&needle)
                || transport.to_ascii_lowercase().contains(&needle)
        })
        .collect();
    envs.sort_by(|a, b| {
        let a_id = env_id_of(a);
        let b_id = env_id_of(b);
        let rank = |id: &str, online: bool| match (online, is_local_environment(session, id)) {
            (true, true) => 0,
            (true, false) => 1,
            (false, _) => 2,
        };
        rank(a_id, a.stale_since.is_none())
            .cmp(&rank(b_id, b.stale_since.is_none()))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a_id.cmp(b_id))
    });
    envs
}

fn thread_environment_id<'a>(session: &'a DesktopSession, mission: &'a v1::Mission) -> &'a str {
    if let Some(root) = session.snapshot.agents.get(&mission.root_id)
        && !root.execution_environment_id.is_empty()
    {
        return root.execution_environment_id.as_str();
    }
    mission
        .r#ref
        .as_ref()
        .map(|r| r.environment_id.as_str())
        .filter(|env| !env.is_empty())
        .unwrap_or(session.snapshot.environment_id.as_str())
}

fn thread_display_title(session: &DesktopSession, mission: &v1::Mission) -> String {
    let project_id = mission.project_id.trim();
    if project_id.is_empty() {
        mission.title.clone()
    } else {
        let name = session.project_name(project_id);
        format!("{name} / {}", mission.title)
    }
}

fn direct_public_ip_ready(tls_verified: bool, firewall_configured: bool) -> bool {
    tls_verified && firewall_configured
}

fn tailscale_connect_ready(ip: &str, code: &str) -> bool {
    !ip.trim().is_empty() && !code.trim().is_empty()
}

fn direct_connect_disabled_reason(tls_verified: bool, firewall_configured: bool) -> &'static str {
    if direct_public_ip_ready(tls_verified, firewall_configured) {
        LINK_UNAVAILABLE
    } else {
        "Confirm both TLS certificate verification and firewall IP allowlist before connecting."
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TailscalePeerState {
    Unpaired,
    ReadyToPair {
        ip: String,
    },
    PairedExisting {
        env_id: String,
        env_name: String,
        address: String,
        online: bool,
    },
}

impl TailscalePeerState {
    fn is_paired(&self) -> bool {
        matches!(self, Self::PairedExisting { .. })
    }
}

fn matched_paired_tailscale_env<'a>(
    snapshot: &'a StoreSnapshot,
    ts_ip: &str,
) -> Option<(&'a v1::Environment, &'a v1::ConnectionRoute)> {
    let needle = ts_ip.trim();
    if needle.is_empty() {
        return None;
    }
    let route = snapshot.connection_routes.values().find(|r| {
        if r.kind != Some(v1::ConnectionRouteKind::Tailscale as i32) {
            return false;
        }
        let addr = r.address.trim();
        let host = addr.split(':').next().unwrap_or(addr);
        addr.eq_ignore_ascii_case(needle) || host.eq_ignore_ascii_case(needle)
    })?;
    let env = snapshot.environments.get(&route.environment_id)?;
    Some((env, route))
}

fn tailscale_peer_state(
    snapshot: &StoreSnapshot,
    ts_ip: &str,
    ts_code: &str,
) -> TailscalePeerState {
    if let Some((env, route)) = matched_paired_tailscale_env(snapshot, ts_ip) {
        return TailscalePeerState::PairedExisting {
            env_id: env_id_of(env).to_owned(),
            env_name: env.name.clone(),
            address: route.address.clone(),
            online: env.stale_since.is_none(),
        };
    }
    if tailscale_connect_ready(ts_ip, ts_code) {
        TailscalePeerState::ReadyToPair {
            ip: ts_ip.trim().to_owned(),
        }
    } else {
        TailscalePeerState::Unpaired
    }
}

fn tailscale_fingerprint_copy(
    state: &TailscalePeerState,
) -> (String, Option<(&'static str, Token)>) {
    match state {
        TailscalePeerState::Unpaired => (
            "Enter the address and pairing code to check the device.".to_owned(),
            None,
        ),
        TailscalePeerState::ReadyToPair { .. } => (
            "Address and code entered. The device is checked when it connects.".to_owned(),
            None,
        ),
        TailscalePeerState::PairedExisting {
            env_name,
            address,
            online,
            ..
        } => (
            format!("{env_name} ({address}) is linked over Tailscale"),
            Some((
                if *online { "Linked" } else { "Offline" },
                if *online {
                    theme::RUNNING_DOT
                } else {
                    theme::MUTED
                },
            )),
        ),
    }
}

/// Machines, paired devices, handoffs and Connect inside the Settings frame.
pub fn render_environments(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let connect_open =
        session.active_management == Some(ManagementView::Environments(EnvTab::Connect));
    let bump = layout.type_bump;
    let sub_tab = ui_state(cx).sub_tab;
    let shows_machine = !connect_open && sub_tab == MachinesSubTab::Machines;

    let detail = if connect_open {
        connect::render_connect_panel(session, layout, cx)
    } else {
        match sub_tab {
            MachinesSubTab::Machines => detail::render_machine_detail(session, bump, cx),
            MachinesSubTab::PairedDevices => devices::render_paired_devices(session, bump, cx),
            MachinesSubTab::Handoffs => detail::render_handoffs(session),
        }
    };
    let mut column = col().flex_1().h_full();
    let mut body = div().flex().flex_row().flex_1().min_h_0().w_full();
    if shows_machine && layout.mode == LayoutMode::Portrait {
        column = column.child(machines::render_portrait_picker(session, bump, cx));
    } else if shows_machine {
        body = body.child(machines::render_machine_list(session, bump, cx));
    }
    let page = col()
        .size_full()
        .child(render_header(sub_tab, connect_open, cx))
        .child(body.child(column.child(detail)));
    settings_frame(SettingsSection::Environments, layout, page, cx)
}

fn render_header(
    sub_tab: MachinesSubTab,
    connect_open: bool,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let tabs = components::segmented(
        [
            (MachinesSubTab::Machines, "Machines"),
            (MachinesSubTab::PairedDevices, "Paired devices"),
            (MachinesSubTab::Handoffs, "Handoffs"),
        ]
        .map(|(target, label)| {
            components::segment(
                SharedString::from(format!("env-tab-{label}")),
                label,
                !connect_open && sub_tab == target,
            )
            .debug_selector(move || format!("env-tab-{label}"))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                let st = ui_state(cx);
                st.sub_tab = target;
                st.portrait_picker_open = false;
                s.open_management(Some(ManagementView::Environments(EnvTab::Machines)), cx);
            }))
        }),
    );
    let (next_tab, button) = if connect_open {
        (
            EnvTab::Machines,
            components::secondary_button("env-connect-toggle", "Back to machines"),
        )
    } else {
        (
            EnvTab::Connect,
            components::primary_button("env-connect-toggle", "Connect a machine"),
        )
    };
    row()
        .flex_none()
        .justify_between()
        .gap(px(16.0))
        .h(px(52.0))
        .px(px(20.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(tabs)
        .child(
            button.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                ui_state(cx).portrait_picker_open = false;
                s.open_management(Some(ManagementView::Environments(next_tab)), cx);
            })),
        )
}

/// Title of the open thread, once it is known.
fn active_thread_title(session: &DesktopSession) -> Option<String> {
    session
        .active_mission()
        .map(|m| m.title.trim().to_owned())
        .filter(|title| !title.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_public_ip_requires_both_preflight_checks() {
        assert!(!direct_public_ip_ready(false, false));
        assert!(!direct_public_ip_ready(true, false));
        assert!(!direct_public_ip_ready(false, true));
        assert!(direct_public_ip_ready(true, true));
    }

    #[test]
    fn tailscale_connect_requires_non_empty_ip_and_code() {
        assert!(!tailscale_connect_ready("", ""));
        assert!(!tailscale_connect_ready("100.64.0.12", "   "));
        assert!(!tailscale_connect_ready("   ", "AKRT-4920"));
        assert!(tailscale_connect_ready("100.64.0.12", "AKRT-4920"));
    }

    #[test]
    fn route_kind_labels_match_proto_variants() {
        assert_eq!(
            route_kind_label(Some(v1::ConnectionRouteKind::Local as i32)),
            "Local"
        );
        assert_eq!(
            route_kind_label(Some(v1::ConnectionRouteKind::Lan as i32)),
            "LAN"
        );
        assert_eq!(
            route_kind_label(Some(v1::ConnectionRouteKind::Tailscale as i32)),
            "Tailscale"
        );
        assert_eq!(
            route_kind_label(Some(v1::ConnectionRouteKind::Ssh as i32)),
            "SSH"
        );
        assert_eq!(
            route_kind_label(Some(v1::ConnectionRouteKind::SelfHostedRelay as i32)),
            "Self-hosted relay"
        );
        assert_eq!(route_kind_label(None), "Route");
    }

    #[test]
    fn default_ui_state_keeps_direct_public_ip_collapsed_and_unchecked() {
        let state = EnvUiState::default();
        assert_ne!(
            RemoteConnectMode::default(),
            RemoteConnectMode::DirectPublicIp
        );
        assert!(!state.direct_tls_verified);
        assert!(!state.direct_firewall_configured);
        assert!(!state.portrait_picker_open);
    }

    #[test]
    fn tailscale_pairing_state_stays_honest_when_unpaired_and_only_enables_paired_controls() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let mut envs = BTreeMap::new();
        envs.insert(
            "env-remote-ts".to_owned(),
            v1::Environment {
                r#ref: Some(v1::Ref {
                    kind: "environment".to_owned(),
                    id: "env-remote-ts".to_owned(),
                    revision: 1,
                    environment_id: "env-remote-ts".to_owned(),
                }),
                name: "Workstation".to_owned(),
                ..Default::default()
            },
        );
        let mut routes = BTreeMap::new();
        routes.insert(
            "route-workstation-ts".to_owned(),
            v1::ConnectionRoute {
                r#ref: Some(v1::Ref {
                    kind: "route".to_owned(),
                    id: "route-workstation-ts".to_owned(),
                    revision: 1,
                    environment_id: "env-remote-ts".to_owned(),
                }),
                environment_id: "env-remote-ts".to_owned(),
                kind: Some(v1::ConnectionRouteKind::Tailscale as i32),
                address: "100.64.0.12:7443".to_owned(),
                preferred: true,
                last_ok: None,
                tls_spki_sha256: None,
                next_spki_sha256: None,
                public_risk_acknowledged: false,
                coordination_url: None,
            },
        );
        let snap = StoreSnapshot {
            environments: Arc::new(envs),
            connection_routes: Arc::new(routes),
            ..StoreSnapshot::default()
        };

        let empty_state = tailscale_peer_state(&snap, "", "");
        assert_eq!(empty_state, TailscalePeerState::Unpaired);
        assert!(!empty_state.is_paired());
        let (empty_copy, empty_badge) = tailscale_fingerprint_copy(&empty_state);
        assert_eq!(
            empty_copy,
            "Enter the address and pairing code to check the device."
        );
        assert!(empty_badge.is_none());
        assert!(!empty_copy.contains("SHA256:9f4c"));

        let new_peer = tailscale_peer_state(&snap, "100.64.0.99", "AKRT-4920");
        assert!(matches!(new_peer, TailscalePeerState::ReadyToPair { .. }));
        assert!(!new_peer.is_paired());
        let (ready_copy, ready_badge) = tailscale_fingerprint_copy(&new_peer);
        assert_eq!(
            ready_copy,
            "Address and code entered. The device is checked when it connects."
        );
        assert!(ready_badge.is_none());

        let paired = tailscale_peer_state(&snap, "100.64.0.12", "");
        assert!(paired.is_paired());
        let (paired_copy, paired_badge) = tailscale_fingerprint_copy(&paired);
        assert!(paired_copy.contains("Workstation"));
        assert!(!paired_copy.contains("SHA256:9f4c"));
        assert_eq!(paired_badge.map(|(lbl, _)| lbl), Some("Linked"));
        assert_eq!(
            LINK_UNAVAILABLE,
            "Pairing from the app is not available yet"
        );
        assert_eq!(
            direct_connect_disabled_reason(true, true),
            "Pairing from the app is not available yet"
        );
        assert!(direct_connect_disabled_reason(false, true).contains("TLS certificate"));
    }

    #[test]
    fn default_ui_state_and_empty_snapshot_have_no_env_studio_or_atlas_defaults() {
        let state = EnvUiState::default();
        assert!(
            state.selected_env.is_empty(),
            "EnvUiState::default().selected_env must be empty, got {:?}",
            state.selected_env
        );
        assert!(!state.selected_env.contains("studio"));
        assert!(!state.selected_env.contains("ENV_STUDIO"));
    }

    #[test]
    fn environments_production_source_contains_no_atlas_or_env_studio_fixtures() {
        let src = include_str!("environments.rs");
        let prod = [
            src.split("#[cfg(test)]").next().unwrap_or(src),
            include_str!("environments/connect.rs"),
            include_str!("environments/detail.rs"),
            include_str!("environments/devices.rs"),
            include_str!("environments/machines.rs"),
        ]
        .concat();
        for forbidden in [
            "shadow::atlas",
            "ENV_STUDIO",
            "ENV_LOCAL",
            "MISSION_USAGE",
            "PROJECT_ATLAS",
            "PROJECT_BEACON",
            "MacBook Pro",
            "iPhone",
            "Pixel",
        ] {
            assert!(
                !prod.contains(forbidden),
                "production environments.rs must not contain {forbidden}"
            );
        }
    }

    #[gpui::test]
    fn environments_empty_and_live_stores_resolve_only_registered_machines(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect};
        use gpui::AppContext as _;

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: "env-live-box".to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-test".to_owned(),
            };
            let store = AkortStore::with_storage(
                connected.client.clone(),
                scope,
                Arc::new(MemoryDeviceStorage::new()),
            );
            (store, connected.shadow)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(rt.clone(), store, shadow, "live", String::new(), false, cx)
        });

        // Empty store returns zero environments and no fallback selection.
        session.read_with(cx, |s, _| {
            let envs = live_environments(s, "");
            assert!(envs.is_empty());
            assert!(resolve_selected_environment(s, "", &envs).is_none());
            assert!(resolve_selected_environment(s, "env-studio", &envs).is_none());
        });

        // Adding live environments resolves only registered machines and threads.
        session.update(cx, |s, _| {
            let mut snap = (*s.snapshot).clone();
            snap.environment_id = "env-live-box".to_owned();
            snap.projects = Arc::new(BTreeMap::from([(
                "proj-7f3a".to_owned(),
                v1::Project {
                    name: "Acme Billing".to_owned(),
                    ..Default::default()
                },
            )]));
            snap.environments = Arc::new(BTreeMap::from([(
                "env-live-box".to_owned(),
                v1::Environment {
                    r#ref: Some(v1::Ref {
                        kind: "environment".to_owned(),
                        id: "env-live-box".to_owned(),
                        revision: 1,
                        environment_id: "env-live-box".to_owned(),
                    }),
                    name: "Build Box".to_owned(),
                    latency_ms: Some(4),
                    ..Default::default()
                },
            )]));
            s.snapshot = Arc::new(snap);
        });

        session.read_with(cx, |s, _| {
            let envs = live_environments(s, "");
            assert_eq!(envs.len(), 1);
            let selected = resolve_selected_environment(s, "", &envs).expect("live env");
            assert_eq!(selected.name, "Build Box");
            assert_eq!(env_transport_label(s, "env-live-box"), "Local");

            let mission = v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "mission".to_owned(),
                    id: "mission-usage".to_owned(),
                    revision: 1,
                    environment_id: String::new(),
                }),
                ..Default::default()
            };
            assert_eq!(thread_environment_id(s, &mission), "env-live-box");

            let unnamed = v1::Mission {
                project_id: "proj-custom".to_owned(),
                title: "Nightly sync".to_owned(),
                ..Default::default()
            };
            assert_eq!(thread_display_title(s, &unnamed), "Custom / Nightly sync");
            let named = v1::Mission {
                project_id: "proj-7f3a".to_owned(),
                ..unnamed
            };
            assert_eq!(
                thread_display_title(s, &named),
                "Acme Billing / Nightly sync"
            );
        });
    }
}
