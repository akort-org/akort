//! The app over the in-memory host, whose sign-ins wait for a pasted code; the right one adds the account.

use std::any::Any;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, DeviceScope, Inbound, MemoryDeviceStorage,
    Rpc, connect, v1,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::views::onboarding::reset_onboarding_ui_state;
use akort_gpui::views::shortcuts::register_keybindings;
use akort_ui_session::test_support::{shadow_session, wait_until};
use gpui::{
    AppContext as _, Bounds, ClipboardItem, Entity, Modifiers, Pixels, TestAppContext,
    VisualTestContext, point, px, size,
};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

pub const LINK: &str = "https://accounts.google.com/o/oauth2/auth?state=l1nk";
/// The whole address the sign-in ends on.
pub const LANDING: &str = "https://antigravity.example/done?code=4/c0de&scope=a%20b";

#[derive(Default)]
pub struct Host {
    /// What a search of the host's computer finds.
    logins: Vec<v1::DetectedLogin>,
    launched: Mutex<Option<v1::LaunchLocalAccountLoginRequest>>,
    pub codes: Mutex<Vec<String>>,
}

fn cast<R: 'static>(value: impl Any) -> R {
    let value: Box<dyn Any> = Box::new(value);
    *value.downcast().expect("the answer of this call")
}

struct ScriptedClient {
    inner: Arc<dyn AkortClient>,
    host: Arc<Host>,
}

impl ScriptedClient {
    fn answer<R: Send + 'static>(&self, request: &dyn Any, ask: impl FnOnce() -> Rpc<R>) -> Rpc<R> {
        if let Some(launch) = request.downcast_ref::<v1::LaunchLocalAccountLoginRequest>() {
            *self.host.launched.lock() = Some(launch.clone());
            let receipt = v1::Receipt {
                client_request_id: launch.meta.clone().unwrap_or_default().client_request_id,
                phase: Some(v1::ReceiptPhase::Accepted as i32),
                ..Default::default()
            };
            return Box::pin(async { Ok(cast(receipt)) });
        }
        if let Some(call) = request.downcast_ref::<v1::ContinueAccountLoginRequest>() {
            let told = self.told(call.code.as_deref());
            return Box::pin(async move { told.await.map(cast) });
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

    fn told(&self, code: Option<&str>) -> Rpc<v1::ContinueAccountLoginResponse> {
        let state = |state: v1::AccountLoginState, link: &str| v1::ContinueAccountLoginResponse {
            state: Some(state as i32),
            sign_in_url: link.to_owned(),
        };
        let Some(code) = code else {
            return Box::pin(async move { Ok(state(v1::AccountLoginState::AwaitingCode, LINK)) });
        };
        self.host.codes.lock().push(code.to_owned());
        if code != LANDING {
            return Box::pin(async { Err(ClientError::Conflict("ended".into())) });
        }
        let launch = self.host.launched.lock().take().expect("a sign-in");
        let added = self.inner.launch_local_account_login(launch);
        Box::pin(async move {
            added.await?;
            Ok(state(v1::AccountLoginState::Finishing, ""))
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
        reset_onboarding_ui_state();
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
        reset_onboarding_ui_state();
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
                tokio::time::sleep(Duration::from_millis(2)).await;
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
}
