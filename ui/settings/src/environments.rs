//! Machines: where threads can run, how each machine is reached and which devices are paired.

mod detail;
mod devices;
mod machines;
mod running;

use std::collections::{HashMap, HashSet};

use gpui::{
    AnyElement, App, ClickEvent, Context, Div, Entity, EntityId, Global, InteractiveElement,
    IntoElement, ParentElement, StatefulInteractiveElement, Styled, div, px,
};

use crate::routing::now_unix_secs;
use crate::settings::parts::{anchor_target, page_title};
use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::form::{col, row, rows_card, section};
use akort_ui_kit::format::relative_age;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use akort_ui_kit::theme;
use akort_ui_session::session::{DesktopSession, SettingsAnchor, SettingsPage};

const SEARCH_INPUT_KEY: &str = "env-machine-search";

#[derive(Default)]
struct EnvUiState {
    search_query: String,
    paired_devices: HashMap<String, devices::PairedDevices>,
    subscribed_inputs: HashSet<EntityId>,
}

impl Global for EnvUiState {}

fn ui_state(cx: &mut App) -> &mut EnvUiState {
    cx.default_global()
}

fn search_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("Search machines");
    cfg.font_size = theme::size::CHROME;
    cfg.line_height = 18.0;
    let input = input_for(SEARCH_INPUT_KEY, cfg, cx);
    if ui_state(cx).subscribed_inputs.insert(input.entity_id()) {
        cx.subscribe(&input, |_, _, event, cx| {
            if let TextInputEvent::Change(next) = event {
                ui_state(cx).search_query.clone_from(next);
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

fn is_online(session: &DesktopSession, env: &v1::Environment) -> bool {
    session.snapshot.is_online(env_id_of(env))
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

/// How long ago a host time was; a clock slightly ahead of ours still reads as now.
fn time_ago(at: i64, now: i64) -> String {
    relative_age(Some(at.min(now)), now).unwrap_or_else(|| "at an unknown time".to_owned())
}

fn latency_label(latency_ms: u32) -> String {
    match latency_ms {
        0 => "<1 ms".to_owned(),
        ms => format!("{ms} ms"),
    }
}

/// Whether a machine answers now, or when it last did.
fn contact_label(session: &DesktopSession, env: &v1::Environment, now: i64) -> String {
    if !is_online(session, env) {
        // akortd keeps no time of its own last contact up to date.
        if env_id_of(env) == session.snapshot.environment_id {
            return "Not connected".to_owned();
        }
        let seen = env.last_contact.as_ref().or(env.stale_since.as_ref());
        return seen.map_or_else(
            || "No contact yet".to_owned(),
            |at| format!("Last contact {}", time_ago(at.seconds, now)),
        );
    }
    let id = env_id_of(env);
    if is_local_environment(session, id) {
        return "Connected now".to_owned();
    }
    let route = session.snapshot.preferred_route(id);
    let over = route.map_or_else(String::new, |route| {
        format!(" over {}", route_kind_label(route.kind))
    });
    let latency = env
        .latency_ms
        .map_or_else(String::new, |ms| format!(", {}", latency_label(ms)));
    format!("Online{over}{latency}")
}

/// Machines whose name or connection matches, this one first.
fn matching_machines<'a>(session: &'a DesktopSession, query: &str) -> Vec<&'a v1::Environment> {
    let needle = query.trim().to_lowercase();
    let matches = |env: &&v1::Environment| {
        let route = session.snapshot.preferred_route(env_id_of(env));
        env.name.to_lowercase().contains(&needle)
            || route.is_some_and(|route| {
                route_kind_label(route.kind)
                    .to_lowercase()
                    .contains(&needle)
            })
    };
    let environments = session.snapshot.environments.values();
    let mut found: Vec<&v1::Environment> = environments.filter(matches).collect();
    found.sort_by_cached_key(|env| {
        let id = env_id_of(env);
        let local = is_local_environment(session, id);
        (!local, env.name.clone(), id.to_owned())
    });
    found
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

pub(crate) fn machine_name(session: &DesktopSession, env_id: &str) -> String {
    let env = session.snapshot.environments.get(env_id);
    env.map(|env| env.name.trim())
        .filter(|name| !name.is_empty())
        .unwrap_or("Unknown machine")
        .to_owned()
}

/// Reads the paired devices for Settings search, as their page does.
pub(crate) fn load_paired_devices(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    devices::ensure_loaded(session, cx);
}

pub(crate) fn paired_devices_count(session: &DesktopSession, cx: &App) -> Option<usize> {
    devices::count_with_access(session, cx)
}

pub(crate) fn render_machines(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let at = SettingsAnchor::Section;
    let list = machines::render_machine_list(session, bump, cx);
    let paired = devices::render_paired_devices(session, bump, cx);
    let summary = machines::summary(session);
    let selector = format!("env-summary:{}", summary.as_deref().unwrap_or_default());
    col()
        .debug_selector(move || selector)
        .gap(px(24.0))
        .child(page_title("Machines", summary.map(Into::into), None, bump))
        .child(anchor_target(session, &at("machines"), list, cx))
        .child(anchor_target(session, &at("devices"), paired, cx))
}

pub(crate) fn render_machine(
    session: &DesktopSession,
    env_id: &str,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let now = now_unix_secs(session, cx);
    detail::render_machine_detail(session, env_id, now, layout.type_bump)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_host_clock_ahead_of_ours_reads_as_now() {
        assert_eq!(time_ago(1_000, 940), "just now");
        assert_eq!(time_ago(1_000, 8_200), "2h ago");
        assert_eq!(time_ago(0, 8_200), "at an unknown time");
    }

    #[test]
    fn environments_production_source_contains_no_atlas_or_env_studio_fixtures() {
        let src = include_str!("environments.rs");
        let prod = [
            src.split("#[cfg(test)]").next().unwrap_or(src),
            include_str!("environments/detail.rs"),
            include_str!("environments/devices.rs"),
            include_str!("environments/machines.rs"),
            include_str!("environments/running.rs"),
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

        // An empty store lists no machine and names none.
        session.read_with(cx, |s, _| {
            let envs = matching_machines(s, "");
            assert!(envs.is_empty());
            assert_eq!(machine_name(s, "env-studio"), "Unknown machine");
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
            let envs = matching_machines(s, "");
            assert_eq!(envs.len(), 1);
            assert_eq!(machine_name(s, "env-live-box"), "Build Box");
            assert!(is_local_environment(s, "env-live-box"));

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
