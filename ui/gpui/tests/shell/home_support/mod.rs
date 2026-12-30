#![allow(dead_code)]

use std::any::Any;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, BackendMode, DeviceScope, Inbound, MemoryDeviceStorage, Rpc, connect,
    v1,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, ManagementView, bootstrap_store};
use akort_gpui::views::home::composer_input;
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, px, size};
use tokio_stream::wrappers::ReceiverStream;

pub const HOME: Option<ManagementView> = Some(ManagementView::Home);

pub fn open_home(
    cx: &mut TestAppContext,
    seeded: bool,
    prepare: impl FnOnce(&mut DesktopSession),
) -> (Entity<DesktopSession>, VisualTestContext) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: if seeded { ENV_LOCAL } else { "env-home-test" }.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::with_storage(
            connected.client.clone(),
            scope,
            Arc::new(MemoryDeviceStorage::new()),
        );
        let mission_id = if seeded {
            bootstrap_store(&store).await.expect("bootstraps")
        } else {
            String::new()
        };
        (store, connected.shadow, mission_id)
    });
    cx.update(register_keybindings);
    let session = cx.new(|cx| {
        let mut s = DesktopSession::new(rt.clone(), store, shadow, "Shadow", mission_id, false, cx);
        s.projects_loaded = true;
        prepare(&mut s);
        s
    });
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(1600.0)));
    session.update(&mut vcx, |s, cx| {
        s.open_management(HOME, cx);
    });
    vcx.run_until_parked();
    (session, vcx)
}

pub fn click(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is on screen"));
    vcx.simulate_click(bounds.center(), Modifiers::default());
    vcx.run_until_parked();
}

pub fn leak(selector: String) -> &'static str {
    Box::leak(selector.into_boxed_str())
}

pub fn settle(
    session: &Entity<DesktopSession>,
    vcx: &mut VisualTestContext,
    done: impl Fn(&DesktopSession) -> bool,
) {
    let rt = session.read_with(vcx, |s, _| s.rt.clone());
    for _ in 0..500 {
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(2)).await });
        vcx.run_until_parked();
        if session.read_with(vcx, |s, _| done(s)) {
            return;
        }
    }
    panic!("session did not settle within one second");
}

pub fn draft(vcx: &mut VisualTestContext) -> String {
    vcx.update(|_, cx| composer_input(cx).read(cx).text().to_owned())
}

pub fn project(id: &str, name: &str) -> v1::Project {
    v1::Project {
        r#ref: Some(v1::Ref {
            kind: "projects".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: "env-home-test".to_owned(),
        }),
        name: name.to_owned(),
        ..Default::default()
    }
}

pub fn composer_focused(vcx: &mut VisualTestContext) -> bool {
    vcx.update(|window, cx| composer_input(cx).read(cx).is_focused(window))
}

/// The shadow host with a project list of its own.
struct ListingClient {
    inner: Arc<dyn AkortClient>,
    rows: Vec<v1::Project>,
}

impl ListingClient {
    /// The own project list, if that is what an `R` is.
    fn listed<R: Any>(&self) -> Option<R> {
        let listed: Box<dyn Any> = Box::new(v1::ListProjectRecordsResponse {
            rows: self.rows.clone(),
            page: Some(v1::PageInfo::default()),
            at: None,
        });
        listed.downcast::<R>().ok().map(|listed| *listed)
    }
}

macro_rules! impl_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                match self.listed::<v1::$resp>() {
                    Some(listed) => Box::pin(async move { Ok(listed) }),
                    None => self.inner.$method(request),
                }
            }
        )*)*
    };
}

macro_rules! impl_listing_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for ListingClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*)*

            for_each_extended_unary_rpc!(impl_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
}
for_each_unary_rpc!(impl_listing_client);

/// Swaps in a store that lists exactly these projects, none of which the backend knows.
pub fn list_ghosts(session: &mut DesktopSession, projects: &[(&str, &str)]) {
    let client = Arc::new(ListingClient {
        inner: session.store.client(),
        rows: projects
            .iter()
            .map(|&(id, name)| project(id, name))
            .collect(),
    });
    let scope = session.store.scope().clone();
    let store = AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
    let listed = session.rt.block_on(store.refresh_projects());
    assert_eq!(listed.expect("projects").rows.len(), projects.len());
    session.snapshot = store.snapshot();
    session.store = store;
}

/// A project the backend does not know, so every launch into it is rejected.
pub fn ghost(session: &mut DesktopSession) {
    list_ghosts(session, &[("project-ghost", "Ghost")]);
}
