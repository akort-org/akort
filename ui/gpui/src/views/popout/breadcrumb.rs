//! Chrome label of a pop-out: project, thread, surface and machine.

use akort_client::shadow::atlas::ENV_LOCAL;

use akort_ui_session::session::{DesktopSession, PopoutSurface, WindowKey};

pub(super) fn label(session: &DesktopSession, key: &WindowKey) -> String {
    let snapshot = &session.snapshot;
    let mission = snapshot.missions.get(&key.mission_id);
    let project = mission
        .map(|m| m.project_id.trim())
        .filter(|id| !id.is_empty())
        .map(|id| session.project_name(id));
    let thread = mission.map_or(key.mission_id.as_str(), |m| m.title.as_str());
    let target = match key.surface {
        PopoutSurface::Agent => session
            .agent(&key.target_id)
            .map_or(key.target_id.as_str(), |a| a.title.as_str()),
        surface => surface.label(),
    };
    let environment_id = snapshot.environment_id.as_str();
    let machine = if environment_id == ENV_LOCAL {
        "Local"
    } else {
        snapshot
            .environments
            .get(environment_id)
            .map_or(environment_id, |e| e.name.as_str())
    };
    project
        .as_deref()
        .into_iter()
        .chain([thread, target, machine])
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect};
    use gpui::AppContext as _;

    use super::*;
    use crate::v1;

    #[gpui::test]
    fn names_the_project_and_never_invents_one(cx: &mut gpui::TestAppContext) {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let store = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: "env-box".to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-test".to_owned(),
            };
            let storage = Arc::new(MemoryDeviceStorage::new());
            AkortStore::with_storage(connected.client.clone(), scope, storage)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(rt.clone(), store, None, "Live", String::new(), false, cx)
        });
        let key = WindowKey::tree("mission-1");
        session.update(cx, |s, _| {
            let mut snap = (*s.snapshot).clone();
            snap.environment_id = "env-box".to_owned();
            s.snapshot = Arc::new(snap.clone());
            assert_eq!(label(s, &key), "mission-1 · Tree · env-box");

            snap.missions = Arc::new(BTreeMap::from([(
                "mission-1".to_owned(),
                v1::Mission {
                    project_id: "proj-7f3a91".to_owned(),
                    title: "Invoice tax".to_owned(),
                    ..Default::default()
                },
            )]));
            snap.projects = Arc::new(BTreeMap::from([(
                "proj-7f3a91".to_owned(),
                v1::Project {
                    name: "Acme Billing".to_owned(),
                    ..Default::default()
                },
            )]));
            s.snapshot = Arc::new(snap);
            assert_eq!(
                label(s, &key),
                "Acme Billing · Invoice tax · Tree · env-box"
            );
        });
    }
}
