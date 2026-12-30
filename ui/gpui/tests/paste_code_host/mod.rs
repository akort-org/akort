//! The app over the demo host, whose found logins a test sets and whose pasted codes it can read.

use std::any::Any;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
pub use akort_client::shadow::atlas::{REJECTED_SIGN_IN_CODE, SIGN_IN_URL};
use akort_client::{
    AkortClient, AkortStore, BackendMode, DeviceScope, Inbound, MemoryDeviceStorage, Rpc, connect,
    v1,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::views::shortcuts::register_keybindings;
use akort_ui_session::test_support::{shadow_session, wait_until};
use gpui::{
    AppContext as _, Bounds, ClipboardItem, Entity, Modifiers, Pixels, TestAppContext,
    VisualTestContext, point, px, size,
};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

/// The whole address the sign-in ends on.
pub const LANDING: &str = "https://antigravity.example/done?code=4/c0de&scope=a%20b";

#[derive(Default)]
pub struct Host {
    /// What a search of the host's computer finds.
    logins: Vec<v1::DetectedLogin>,
    pub codes: Mutex<Vec<String>>,
}

struct ScriptedClient {
    inner: Arc<dyn AkortClient>,
    host: Arc<Host>,
}

impl ScriptedClient {
    fn answer<R: Send + 'static>(&self, request: &dyn Any, ask: impl FnOnce() -> Rpc<R>) -> Rpc<R> {
        if let Some(call) = request.downcast_ref::<v1::ContinueAccountLoginRequest>() {
            self.host.codes.lock().extend(call.code.clone());
        }
        let listed = ask();
        if !request.is::<v1::ListAccountSourcesRequest>() {
            return listed;
        }
        let logins = self.host.logins.clone();
        Box::pin(async move {
            let mut page = listed.await?;
            let any: &mut dyn Any = &mut page;
            let sources: &mut v1::ListAccountSourcesResponse = any.downcast_mut().expect("a page");
            sources.local_logins = Some(v1::LocalLoginScan {
                logins,
                ..Default::default()
            });
            Ok(page)
        })
    }
}

macro_rules! impl_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                let asked = request.clone();
                self.answer(&asked, || self.inner.$method(request))
            }
        )*)*
    };
}

macro_rules! impl_scripted_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for ScriptedClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    let asked = request.clone();
                    self.answer(&asked, || self.inner.$method(request))
                }
            )*)*

            for_each_extended_unary_rpc!(impl_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
}
for_each_unary_rpc!(impl_scripted_client);

pub struct App {
    pub host: Arc<Host>,
    pub session: Entity<DesktopSession>,
    pub vcx: VisualTestContext,
    rt: Arc<tokio::runtime::Runtime>,
}

impl App {
    pub fn open(cx: &mut TestAppContext, logins: Vec<v1::DetectedLogin>) -> Self {
        // Single-threaded: GPUI's test scheduler rejects wakes from other threads.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let rt = Arc::new(rt);
        let host = Arc::new(Host {
            logins,
            ..Host::default()
        });
        let (store, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let shadow = connected.shadow.as_ref().expect("the demo host");
            assert!(
                shadow.list_seeded_sources(false),
                "a first run has no accounts"
            );
            let client = ScriptedClient {
                inner: connected.client,
                host: host.clone(),
            };
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let storage = Arc::new(MemoryDeviceStorage::new());
            let store = AkortStore::with_storage(Arc::new(client), scope, storage);
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (store, mission_id)
        });
        cx.update(register_keybindings);
        let session = cx.new(|cx| {
            let mut s = DesktopSession::new(rt.clone(), store, None, "Host", mission_id, false, cx);
            s.projects_loaded = true;
            s
        });
        let (_, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let vcx = vcx.clone();
        let mut app = Self {
            host,
            session,
            vcx,
            rt,
        };
        app.resize(1512.0, 1600.0);
        app.settle();
        app
    }

    /// What the capture of `stem` shows, on the demo host.
    pub fn capture(cx: &mut TestAppContext, stem: &str) -> Self {
        let (rt, _, session) = shadow_session(cx);
        let listed = |s: &DesktopSession| !s.snapshot.provider_listing.providers().is_empty();
        wait_until(cx, &rt, &session, listed);
        cx.update(register_keybindings);
        session.update(cx, |s, _| s.apply_initial_view(stem).expect("a stem"));
        let (_, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let vcx = vcx.clone();
        let mut app = Self {
            host: Arc::default(),
            session,
            vcx,
            rt,
        };
        app.resize(1512.0, 1600.0);
        app.settle();
        app
    }

    pub fn resize(&mut self, w: f32, h: f32) {
        self.vcx.simulate_resize(size(px(w), px(h)));
        self.vcx.run_until_parked();
    }

    /// Lets every request made so far finish and its answer reach the page.
    pub fn settle(&mut self) {
        for _ in 0..6 {
            self.rt.block_on(async {
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                }
            });
            self.vcx.run_until_parked();
        }
    }

    /// The host is asked for the sign-in page and has it.
    pub fn page_is_ready(&mut self) {
        self.vcx.executor().advance_clock(Duration::from_secs(1));
        self.settle();
    }

    pub fn has(&mut self, id: &str) -> bool {
        self.vcx.debug_bounds(id.to_owned().leak()).is_some()
    }

    pub fn bounds(&mut self, id: &str) -> Bounds<Pixels> {
        let bounds = self.vcx.debug_bounds(id.to_owned().leak());
        bounds.unwrap_or_else(|| panic!("{id}"))
    }

    pub fn click(&mut self, id: &str) {
        let center = self.bounds(id).center();
        self.vcx.simulate_click(center, Modifiers::none());
        self.vcx.run_until_parked();
    }

    /// Pastes `text` into the field `id`, whose input is its lowest part.
    pub fn paste(&mut self, id: &str, text: &str) {
        let field = self.bounds(id);
        let input = point(field.center().x, field.bottom() - px(14.0));
        self.vcx.simulate_click(input, Modifiers::none());
        self.vcx
            .write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        let paste = if cfg!(target_os = "macos") {
            "cmd-v"
        } else {
            "ctrl-v"
        };
        self.vcx.simulate_keystrokes(paste);
        self.vcx.run_until_parked();
    }

    /// Finish is narrower once it can be pressed, as it loses the icon that says it cannot.
    pub fn assert_field_is_empty(&mut self, field: &str, finish: &str) {
        let before = self.bounds(finish).size.width;
        self.paste(field, "4/c0de");
        assert!(self.bounds(finish).size.width < before, "it held text");
    }

    /// Every part of the form is inside the window and `around`.
    pub fn assert_form_fits(&mut self, account_id: &str, around: &str) {
        let around = self.bounds(around);
        let width = self.vcx.update(|window, _| window.viewport_size().width);
        for part in ["form", "open", "field", "finish"] {
            let id = format!("paste-code-{part}-{account_id}");
            let part = self.bounds(&id);
            let fits = part.left() >= around.left().max(px(0.0))
                && part.right() <= around.right().min(width);
            assert!(fits, "{id} at {part:?} is not inside {around:?}");
        }
    }

    /// What a screen reader is told about the element called `label`.
    fn aria(&mut self, label: &str) -> serde_json::Value {
        fn find(node: &serde_json::Value, label: &str) -> Option<serde_json::Value> {
            let aria = node.get("aria").filter(|aria| aria["label"] == label);
            aria.cloned().or_else(|| match node {
                serde_json::Value::Object(fields) => fields.values().find_map(|n| find(n, label)),
                serde_json::Value::Array(items) => items.iter().find_map(|n| find(n, label)),
                _ => None,
            })
        }
        self.vcx.simulate_accessibility_activation();
        self.settle();
        let tree = self.vcx.update(|window, _| {
            window.refresh();
            window.debug_a11y_tree_json()
        });
        let tree = serde_json::from_str(&tree.expect("a tree")).expect("json");
        find(&tree, label).unwrap_or_else(|| panic!("no {label} in {tree:#}"))
    }

    /// The card of a provider this machine cannot use: all of the reason is in it at every size, and nothing picks it.
    pub fn assert_held(&mut self, card: &str, around: &str) {
        let blocker = self.session.read_with(&self.vcx, |s, _| {
            let mut providers = s.snapshot.provider_listing.providers().iter();
            let held = providers.find(|provider| provider.provider_key == "antigravity");
            held.expect("listed").login_blocker.clone()
        });
        assert!(blocker.contains("Install bubblewrap"), "{blocker}");
        let reason = format!("{card}:{blocker}");
        for (width, height) in [(1512.0, 960.0), (640.0, 480.0), (320.0, 640.0)] {
            self.resize(width, height);
            self.settle();
            let (outer, text, area) =
                (self.bounds(card), self.bounds(&reason), self.bounds(around));
            let inside = text.left() >= outer.left()
                && text.right() <= outer.right()
                && text.top() >= outer.top()
                && text.bottom() <= outer.bottom()
                && outer.left() >= area.left()
                && outer.right() <= area.right()
                && outer.right() <= px(width);
            assert!(inside, "{width}: {text:?} in {outer:?} in {area:?}");
            // A letter is wider than 5 px, so fewer lines than this would be cut off.
            let lines = f32::from(text.size.height) / 18.0;
            let room = f32::from(text.size.width) / 5.0 * lines;
            assert!(room >= blocker.len() as f32, "{width}: {text:?}");
        }
        self.resize(1512.0, 1600.0);
        let held = self.aria("Antigravity");
        assert_eq!(held["role"], "RadioButton");
        assert_eq!(held["description"], blocker);
        let nothing = held.get("on_action").is_none() && held.get("toggled").is_none();
        assert!(nothing, "it cannot be picked: {held}");
        for (label, chosen) in [("Codex", "True"), ("Claude", "False")] {
            let card = self.aria(label);
            assert_eq!(card["role"], "RadioButton");
            assert_eq!(card["toggled"], chosen, "{label}");
        }
        self.click(card);
        for key in [
            "tab",
            "tab",
            "enter",
            "down",
            "right",
            "space",
            "shift-tab",
            "enter",
        ] {
            self.vcx.simulate_keystrokes(key);
        }
        self.settle();
    }
}
