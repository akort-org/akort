//! Device storage whose next write of a kind can be held or refused, and an app that can be stopped and started on it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use akort_client::shadow::atlas::{ENV_LOCAL, THREAD_COORDINATOR};
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, DeviceScope, DeviceStorage, DraftOp,
    LocalBatch, LocalState, MemoryDeviceStorage, Rpc, ShadowControls, connect,
};
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::v1;
use akort_gpui::views::agent_chat::{
    StagedComposerAttachment, citations, stage_pasted_image, staged_attachments,
};
use gpui::{Image, ImageFormat, TestAppContext};
use tokio::sync::oneshot;

use crate::harness::*;
use crate::refusing_client::{Faults, RefusingClient};

pub const TEXT: &str = "Look at the map";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Write {
    Begin,
    End,
    /// The body of a message, on its way to the host.
    Body,
    /// The outbox takes the message.
    HandOver,
    /// The outbox lets go of the message.
    Settle,
}

struct Hold {
    write: Write,
    started: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

#[derive(Default)]
pub struct Device {
    memory: MemoryDeviceStorage,
    hold: Mutex<Option<Hold>>,
    refusals: Mutex<Vec<Write>>,
    sends: Mutex<Vec<String>>,
}

fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.into(),
        principal_id: "owner-test".into(),
        device_id: "desktop-local".into(),
    }
}

impl Device {
    pub fn hold_next(&self, write: Write) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let ((started, on_start), (go, release)) = (oneshot::channel(), oneshot::channel());
        *self.hold.lock().unwrap() = Some(Hold {
            write,
            started,
            release,
        });
        (on_start, go)
    }

    pub fn refuse_next(&self, write: Write) {
        self.refusals.lock().unwrap().push(write);
    }

    pub fn state(&self) -> LocalState {
        self.memory.state(&scope())
    }

    fn kind_of(&self, batch: &LocalBatch) -> Option<Write> {
        let mut sends = self.sends.lock().unwrap();
        if let Some(intent) = batch.put_intents.first() {
            if intent.method == "send" {
                sends.push(intent.client_request_id.clone());
                return Some(Write::HandOver);
            }
            return (intent.method == "stage_batch").then_some(Write::Body);
        }
        if batch.remove_intents.iter().any(|id| sends.contains(id)) {
            return Some(Write::Settle);
        }
        match batch.draft_ops.first()? {
            DraftOp::BeginSend { .. } => Some(Write::Begin),
            DraftOp::EndSend { .. } => Some(Write::End),
            DraftOp::Save { .. } => None,
        }
    }
}

impl DeviceStorage for Device {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        self.memory.load(scope)
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        let write = self.kind_of(&batch);
        let hold = self
            .hold
            .lock()
            .unwrap()
            .take_if(|hold| Some(hold.write) == write);
        let is_refused = {
            let mut refusals = self.refusals.lock().unwrap();
            let at = refusals.iter().position(|refused| Some(*refused) == write);
            at.map(|at| refusals.remove(at)).is_some()
        };
        let memory = self.memory.clone();
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.started.send(()).ok();
                hold.release.await.ok();
            }
            if is_refused {
                return Err(ClientError::DeviceStorage("disk full".into()));
            }
            memory.commit(batch).await
        })
    }
}

/// Where a message is on the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Composer,
    Unsent,
    Outbox,
}

pub struct App {
    pub h: Harness,
    pub cx: TestAppContext,
    pub device: Arc<Device>,
    pub faults: Arc<Faults>,
    client: Arc<dyn AkortClient>,
    shadow: Option<ShadowControls>,
}

impl App {
    /// The first start, with the Coordinator's composer focused.
    pub fn open(cx: &TestAppContext) -> Self {
        let rt = runtime();
        let connected = rt.block_on(connect(BackendMode::Shadow)).expect("shadow");
        let faults = Arc::new(Faults::default());
        let client = Arc::new(RefusingClient {
            inner: connected.client,
            faults: faults.clone(),
        });
        let device = Arc::new(Device::default());
        Self::start(cx.clone(), rt, client, connected.shadow, faults, device)
    }

    fn start(
        mut cx: TestAppContext,
        rt: Arc<tokio::runtime::Runtime>,
        client: Arc<dyn AkortClient>,
        shadow: Option<ShadowControls>,
        faults: Arc<Faults>,
        device: Arc<Device>,
    ) -> Self {
        let (store, mission_id) = rt.block_on(async {
            let store = AkortStore::with_storage(client.clone(), scope(), device.clone());
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            store.restore_outbox().await.expect("the host answers");
            store.load_drafts().await.expect("drafts are read");
            (store, mission_id)
        });
        let mut h = show(&mut cx, rt, store, shadow.clone(), mission_id);
        focus_coordinator(&mut h);
        Self {
            h,
            cx,
            device,
            faults,
            client,
            shadow,
        }
    }

    /// Stops the process where it is, as a crash does, and starts it again on the same device and host.
    pub fn restart(self) -> Self {
        let store = self
            .h
            .session
            .read_with(&self.h.vcx, |s, _| s.store.clone());
        store.close();
        let next = self.cx.new_app();
        Self::start(
            next,
            runtime(),
            self.client.clone(),
            self.shadow.clone(),
            self.faults.clone(),
            self.device.clone(),
        )
    }

    pub fn quote(&mut self) {
        self.h.vcx.update(|_, cx| {
            let quote = v1::MessageCitation {
                source_item_id: "m-1".into(),
                quoted_text: "quoted".into(),
                end_offset: 6,
                ..Default::default()
            };
            cx.default_global::<citations::ComposerCitationsState>()
                .attach_citation(THREAD_COORDINATOR, quote)
                .expect("quote attached");
        });
    }

    pub fn quotes(&mut self) -> usize {
        self.h.vcx.update(|_, cx| {
            citations::snapshot_proto_citations_for_thread(THREAD_COORDINATOR, cx).len()
        })
    }

    pub fn stage(&mut self) {
        self.h.vcx.update(|_, cx| {
            let png = Image::from_bytes(ImageFormat::Png, PNG_1X1.to_vec());
            stage_pasted_image(THREAD_COORDINATOR, &png, cx).expect("stage png");
        });
    }

    /// Stages a file and starts its upload, which waits until the runtime is driven.
    pub fn upload(&mut self) {
        self.stage();
        self.h.session.update(&mut self.h.vcx, |s, cx| {
            StagedComposerAttachment::start_uploads_for_target(s, &coord_target(), cx);
        });
    }

    pub fn files(&mut self) -> Vec<StagedComposerAttachment> {
        self.h
            .vcx
            .update(|_, cx| staged_attachments(THREAD_COORDINATOR, cx))
    }

    pub fn send(&mut self, text: &str) {
        self.h.vcx.simulate_input(text);
        self.h.vcx.simulate_keystrokes("enter");
    }

    pub fn read<R>(&self, look: impl FnOnce(&DesktopSession) -> R) -> R {
        self.h.session.read_with(&self.h.vcx, |s, _| look(s))
    }

    pub fn draft(&self) -> String {
        draft(&self.h, THREAD_COORDINATOR)
    }

    pub fn rows(&self) -> Vec<String> {
        self.read(|s| {
            let rows = s.outgoing_in(THREAD_COORDINATOR);
            rows.map(|row| row.body.clone()).collect()
        })
    }

    /// How often the host has `text`.
    pub fn on_host(&self, text: &str) -> usize {
        let queued = queued(&self.h, THREAD_COORDINATOR);
        queued.iter().filter(|item| *item == text).count()
    }

    pub fn save(&self) {
        let flush = self.read(|s| s.store.flush_drafts());
        self.h.rt.block_on(flush).expect("drafts are saved");
    }

    /// Lets everything run that is not held.
    pub fn pump(&mut self) {
        for _ in 0..5 {
            pump_once(&self.h);
            self.h.vcx.run_until_parked();
        }
    }

    pub fn wait_until_uploaded(&mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !self.files()[0].is_uploaded() {
            assert!(std::time::Instant::now() < deadline, "never uploaded");
            self.pump();
        }
    }

    pub fn wait_for_error(&mut self) {
        pump_until(&mut self.h, |s| s.last_error.is_some());
    }

    pub fn wait_until_settled(&mut self) {
        pump_until(&mut self.h, |s| {
            s.outgoing_in(THREAD_COORDINATOR).next().is_none()
        });
    }

    /// Drives the app until `started` says that a held write has begun.
    pub fn wait_for_write(&mut self, mut started: oneshot::Receiver<()>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        self.h.vcx.run_until_parked();
        while started.try_recv().is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "the write never began"
            );
            pump_once(&self.h);
            self.h.vcx.run_until_parked();
        }
    }

    /// The one place that has `text` on the device; panics when there is more than one.
    pub fn place(&self, text: &str) -> Option<Place> {
        let state = self.device.state();
        let has = |content: &akort_client::DraftContent| content.text.contains(text);
        let in_drafts = state.drafts.values().filter(|draft| has(draft));
        let unsent = state.sending.values().filter(|held| has(&held.content));
        let in_outbox = state.handed_over.values().filter(|held| has(&held.content));
        let places: Vec<Place> = in_drafts
            .map(|_| Place::Composer)
            .chain(unsent.map(|_| Place::Unsent))
            .chain(in_outbox.map(|_| Place::Outbox))
            .collect();
        assert!(places.len() <= 1, "{places:?}");
        places.first().copied()
    }
}

fn runtime() -> Arc<tokio::runtime::Runtime> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    Arc::new(runtime.expect("tokio runtime"))
}
