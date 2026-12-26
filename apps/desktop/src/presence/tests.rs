use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use akort_gpui::session::BackgroundMode;
use akort_ui_session::test_support::test_session;
use gpui::TestAppContext;
use tokio::sync::mpsc::UnboundedSender as Sender;
use tokio::time::Instant;
use tokio_stream::wrappers::UnboundedReceiverStream;

use super::*;

type Reply = Result<v1::DesktopEvent, String>;
type Answer = Result<UnboundedReceiverStream<Reply>, ClientError>;

/// Answers each attach from a script, then refuses, and keeps when each one came.
struct Host {
    began: Instant,
    answers: Mutex<VecDeque<Answer>>,
    attached: Mutex<Vec<Duration>>,
    quit: AtomicBool,
}

impl Host {
    fn new(answers: impl IntoIterator<Item = Answer>) -> Self {
        Self {
            began: Instant::now(),
            answers: Mutex::new(answers.into_iter().collect()),
            attached: Mutex::default(),
            quit: AtomicBool::new(false),
        }
    }

    async fn attach(&self) -> Answer {
        self.attached.lock().unwrap().push(self.began.elapsed());
        let next = self.answers.lock().unwrap().pop_front();
        next.unwrap_or_else(refused)
    }

    async fn run(&self, events: &UnboundedSender<PresenceEvent>) {
        stay_attached(
            || self.attach(),
            || self.quit.load(Ordering::Relaxed),
            events,
        )
        .await;
    }

    /// Runs for `limit` and returns the pause before each attach after the first.
    async fn pauses(&self, limit: Duration) -> (Vec<u64>, Vec<PresenceEvent>) {
        let (events, mut seen) = unbounded_channel();
        let ended = tokio::time::timeout(limit, self.run(&events)).await;
        assert!(ended.is_err(), "only a Quit ends it");
        let attached = self.attached.lock().unwrap();
        let pauses = attached
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).as_millis() as u64);
        (pauses.collect(), drain(&mut seen))
    }
}

fn drain(seen: &mut UnboundedReceiver<PresenceEvent>) -> Vec<PresenceEvent> {
    std::iter::from_fn(|| seen.try_recv().ok()).collect()
}

fn refused() -> Answer {
    Err(ClientError::Transport("refused".into()))
}

fn event(event: Event) -> Reply {
    Ok(v1::DesktopEvent { event: Some(event) })
}

fn supervised(managed: bool, tray: Option<i32>) -> Reply {
    event(Event::Supervision(v1::DesktopSupervision {
        managed,
        tray,
        ..Default::default()
    }))
}

/// A stream that says `replies`; it ends once the returned sender is dropped.
fn stream(replies: impl IntoIterator<Item = Reply>) -> (Sender<Reply>, Answer) {
    let (sender, receiver) = unbounded_channel();
    for reply in replies {
        sender.send(reply).unwrap();
    }
    (sender, Ok(UnboundedReceiverStream::new(receiver)))
}

fn ended(replies: impl IntoIterator<Item = Reply>) -> Answer {
    stream(replies).1
}

#[tokio::test(start_paused = true)]
async fn attaching_backs_off_to_five_seconds_and_starts_over_once_akortd_answered() {
    let host = Host::new([]);
    let (pauses, seen) = host.pauses(Duration::from_secs(20)).await;
    assert_eq!(pauses, [250, 500, 1000, 2000, 4000, 5000, 5000]);
    assert!(seen.is_empty());

    let host = Host::new([
        refused(),
        refused(),
        ended([supervised(true, None)]),
        ended([Err("reset".into())]),
        ended([]),
    ]);
    let (pauses, seen) = host.pauses(Duration::from_millis(4000)).await;
    assert_eq!(pauses, [250, 500, 250, 500, 1000]);
    let tray = TrayIcon::Pending;
    assert_eq!(
        seen,
        [PresenceEvent::Host(BackgroundHost::Managed { tray })]
    );
}

#[tokio::test(start_paused = true)]
async fn an_older_akortd_is_external_and_asked_again_every_minute() {
    let old = || Err(ClientError::IncompatibleProtocol("unknown service".into()));
    let (_open, newer) = stream([supervised(true, Some(v1::DesktopTrayState::Visible as i32))]);
    let host = Host::new([old(), old(), newer]);
    let (pauses, seen) = host.pauses(Duration::from_secs(300)).await;
    assert_eq!(pauses, [60_000, 60_000], "and an open stream is kept");
    let external = PresenceEvent::Host(BackgroundHost::External);
    let tray = TrayIcon::Visible;
    let managed = PresenceEvent::Host(BackgroundHost::Managed { tray });
    assert_eq!(seen, [external, external, managed]);
}

#[tokio::test(start_paused = true)]
async fn raise_and_quit_reach_the_window_and_quit_ends_the_presence() {
    let (_open, answer) = stream([
        supervised(false, None),
        event(Event::Raise(v1::RaiseDesktop {})),
        Ok(v1::DesktopEvent { event: None }),
        event(Event::Quit(v1::QuitDesktop {})),
        event(Event::Raise(v1::RaiseDesktop {})),
    ]);
    let host = Host::new([answer]);
    let (events, mut seen) = unbounded_channel();
    host.run(&events).await;
    let expected = [
        PresenceEvent::Host(BackgroundHost::External),
        PresenceEvent::Raise,
        PresenceEvent::Quit,
    ];
    assert_eq!(drain(&mut seen), expected);
    assert_eq!(host.attached.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_quit_missed_while_detached_still_quits_without_attaching_again() {
    let (open, answer) = stream([supervised(true, None)]);
    let host = Host::new([answer]);
    let (events, mut seen) = unbounded_channel();
    let quit_while_detached = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        host.quit.store(true, Ordering::Relaxed);
        drop(open);
    };
    tokio::join!(host.run(&events), quit_while_detached);
    assert_eq!(drain(&mut seen).last(), Some(&PresenceEvent::Quit));
    assert_eq!(host.attached.lock().unwrap().len(), 1);
}

#[test]
fn every_supervision_state_has_its_host() {
    let host = |managed, tray| {
        host_of(&v1::DesktopSupervision {
            managed,
            tray,
            ..Default::default()
        })
    };
    let managed = |tray| BackgroundHost::Managed { tray };
    for (state, tray) in [
        (v1::DesktopTrayState::Off, TrayIcon::Pending),
        (v1::DesktopTrayState::Visible, TrayIcon::Visible),
        (v1::DesktopTrayState::Unavailable, TrayIcon::Unavailable),
    ] {
        assert_eq!(host(true, Some(state as i32)), managed(tray));
        assert_eq!(host(false, Some(state as i32)), BackgroundHost::External);
    }
    assert_eq!(host(true, None), managed(TrayIcon::Pending));
    assert_eq!(host(true, Some(99)), managed(TrayIcon::Pending));
}

#[test]
fn a_closed_window_stops_the_presence() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let dir = crate::handoff::tests::TempDir::new("presence-stop");
    let fence = QuitFence::new(dir.path(), std::time::SystemTime::now());
    let mode = BackendMode::local_ipc(dir.path()).unwrap();
    let events = start(&rt, mode, None, fence);
    assert_eq!(rt.metrics().num_alive_tasks(), 1);
    drop(events);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while rt.metrics().num_alive_tasks() > 0 {
        assert!(std::time::Instant::now() < deadline, "still attached");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui::test]
fn what_akortd_says_reaches_the_session(cx: &mut TestAppContext) {
    let session = test_session(cx, true);
    session.update(cx, |s, _| s.background = Some(BackgroundMode::new(true)));
    let (events, receiver) = unbounded_channel();
    cx.update(|cx| follow(receiver, session.clone(), cx));
    let tray = TrayIcon::Unavailable;
    for host in [BackgroundHost::Managed { tray }, BackgroundHost::External] {
        events.send(PresenceEvent::Host(host)).unwrap();
        events.send(PresenceEvent::Raise).unwrap();
        cx.run_until_parked();
        let shown = session.read_with(cx, |s, _| s.background.map(|b| b.host));
        assert_eq!(shown, Some(host));
    }
}
