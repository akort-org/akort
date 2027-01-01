use std::collections::VecDeque;
use std::sync::Mutex;

use akort_gpui::session::BackgroundMode;
use akort_ui_session::test_support::test_session;
use gpui::TestAppContext;
use tokio::sync::mpsc::UnboundedSender as Sender;
use tokio::time::Instant;
use tokio_stream::wrappers::UnboundedReceiverStream;

use super::*;
use crate::test_support::TempDir;

type Reply = Result<v1::DesktopEvent, String>;
type Answer = Result<UnboundedReceiverStream<Reply>, ClientError>;

/// Answers each attach from a script, then refuses, and keeps when each one came.
struct Host {
    began: Instant,
    answers: Mutex<VecDeque<Answer>>,
    attached: Mutex<Vec<Duration>>,
    dir: TempDir,
    fence: QuitFence,
}

impl Host {
    /// At a socket of its own state directory, so its akortd is ours from the start.
    fn new(answers: impl IntoIterator<Item = Answer>) -> Self {
        Self::ours(answers, TempDir::new("presence"))
    }

    fn ours(answers: impl IntoIterator<Item = Answer>, dir: TempDir) -> Self {
        let path = dir.path().join("akortd.sock");
        Self::at(dir, BackendMode::Unix { path }, answers)
    }

    /// At a pipe where something that is not our child answered.
    fn found(answers: impl IntoIterator<Item = Answer>) -> Self {
        let name = r"\\.\pipe\akortd-S-1".to_owned();
        let mode = BackendMode::NamedPipe { name };
        let host = Self::at(TempDir::new("presence"), mode, answers);
        host.fence.owner().answered(false);
        host
    }

    fn at(dir: TempDir, mode: BackendMode, answers: impl IntoIterator<Item = Answer>) -> Self {
        Self {
            began: Instant::now(),
            answers: Mutex::new(answers.into_iter().collect()),
            attached: Mutex::default(),
            fence: QuitFence::new(dir.path(), &mode, std::time::SystemTime::now()),
            dir,
        }
    }

    async fn attach(&self) -> Answer {
        self.attached.lock().unwrap().push(self.began.elapsed());
        let next = self.answers.lock().unwrap().pop_front();
        next.unwrap_or_else(refused)
    }

    async fn run(&self, events: &UnboundedSender<PresenceEvent>) {
        let (contact, _) = watch::channel(Contact::Waiting);
        stay_attached(|| self.attach(), &self.fence, events, &contact).await;
    }

    /// What the startup learns, how long it waited, and what is left for the window.
    async fn settle(&self) -> (Result<Readiness, String>, Duration, Vec<PresenceEvent>) {
        let (sender, events) = unbounded_channel();
        let (contacted, contact) = watch::channel(Contact::Waiting);
        let mut presence = Presence { events, contact };
        let settled = tokio::select! {
            settled = presence.settled(&self.fence) => settled,
            () = async {
                stay_attached(|| self.attach(), &self.fence, &sender, &contacted).await;
                std::future::pending::<()>().await;
            } => unreachable!(),
        };
        let waited = self.began.elapsed();
        (settled, waited, drain(&mut presence.events))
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

fn supervised(dir: &TempDir, managed: bool) -> Reply {
    event(Event::Supervision(v1::DesktopSupervision {
        managed,
        state_dir: canonical(dir),
        ..Default::default()
    }))
}

fn canonical(dir: &TempDir) -> String {
    let path = std::fs::canonicalize(dir.path()).unwrap();
    path.display().to_string()
}

fn nameless() -> Reply {
    event(Event::Supervision(v1::DesktopSupervision {
        managed: true,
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

    let dir = TempDir::new("presence");
    let answers = [
        refused(),
        refused(),
        ended([supervised(&dir, true)]),
        ended([Err("reset".into())]),
        ended([]),
    ];
    let host = Host::ours(answers, dir);
    let (pauses, seen) = host.pauses(Duration::from_millis(4000)).await;
    assert_eq!(pauses, [250, 500, 250, 500, 1000]);
    let tray = TrayIcon::Pending;
    assert_eq!(
        seen,
        [PresenceEvent::Host(BackgroundHost::Managed { tray })]
    );
}

fn incompatible() -> Answer {
    Err(ClientError::IncompatibleProtocol("unknown service".into()))
}

#[tokio::test(start_paused = true)]
async fn an_akortd_without_the_desktop_service_fails_the_startup() {
    for host in [Host::new([incompatible()]), Host::found([incompatible()])] {
        let owner = host.fence.owner().get();
        let (settled, waited, seen) = host.settle().await;
        let error = settled.unwrap_err();
        assert!(error.contains("cannot serve desktops"), "{error}");
        assert_eq!(waited, Duration::ZERO);
        assert_eq!(seen, [PresenceEvent::Host(BackgroundHost::Unknown)]);
        assert_eq!(host.fence.owner().get(), owner, "it proves nothing");
    }
}

#[tokio::test(start_paused = true)]
async fn an_akortd_that_lost_the_desktop_service_locks_the_setting_until_one_serves_it() {
    let dir = TempDir::new("presence");
    let (_open, back) = stream([supervised(&dir, true)]);
    let answers = [
        ended([supervised(&dir, true)]),
        incompatible(),
        incompatible(),
        back,
    ];
    let host = Host::ours(answers, dir);
    let (pauses, seen) = host.pauses(Duration::from_secs(20)).await;
    assert_eq!(pauses, [250, 500, 1000]);
    let unknown = PresenceEvent::Host(BackgroundHost::Unknown);
    let managed = PresenceEvent::Host(PENDING);
    assert_eq!(seen, [managed, unknown, managed]);
}

#[tokio::test(start_paused = true)]
async fn raise_and_quit_reach_the_window_and_quit_ends_the_presence() {
    let dir = TempDir::new("presence");
    let (_open, answer) = stream([
        supervised(&dir, false),
        event(Event::Raise(v1::RaiseDesktop {})),
        Ok(v1::DesktopEvent { event: None }),
        event(Event::Quit(v1::QuitDesktop {})),
        event(Event::Raise(v1::RaiseDesktop {})),
    ]);
    let host = Host::ours([answer], dir);
    let (events, mut seen) = unbounded_channel();
    host.run(&events).await;
    let expected = [
        PresenceEvent::Host(BackgroundHost::External),
        PresenceEvent::Raise,
        PresenceEvent::Quit,
    ];
    assert_eq!(drain(&mut seen), expected);
    assert_eq!(host.attached.lock().unwrap().len(), 1);
    assert!(host.fence.quit_requested(), "latched without a marker");
}

const ATTACHED: Result<Readiness, String> = Ok(Readiness::Attached);
const PENDING: BackgroundHost = BackgroundHost::Managed {
    tray: TrayIcon::Pending,
};

#[tokio::test(start_paused = true)]
async fn the_startup_learns_whose_akortd_it_found_from_the_one_stream_it_keeps() {
    let other = TempDir::new("presence-other");
    let (_open, answer) = stream([supervised(&other, true)]);
    let host = Host::found([answer]);
    let external = vec![PresenceEvent::Host(BackgroundHost::External)];
    assert_eq!(host.settle().await, (ATTACHED, Duration::ZERO, external));
    assert_eq!(host.fence.owner().get(), Ownership::Foreign);
    assert_eq!(host.attached.lock().unwrap().len(), 1);

    let host = Host::found([]);
    let (_open, answer) = stream([supervised(&host.dir, true)]);
    host.answers.lock().unwrap().push_back(answer);
    let managed = vec![PresenceEvent::Host(PENDING)];
    assert_eq!(host.settle().await, (ATTACHED, Duration::ZERO, managed));
    assert_eq!(host.fence.owner().get(), Ownership::Ours);
}

#[tokio::test(start_paused = true)]
async fn an_akortd_lost_before_it_said_whose_it_is_ends_the_startup_and_writes_nothing() {
    let host = Host::found([ended([])]);
    let (settled, waited, seen) = host.settle().await;
    let error = settled.unwrap_err();
    assert!(error.contains("not starting another one"), "{error}");
    assert_eq!((waited, seen), (SETTLE_TIMEOUT, vec![]));
    assert!(!host.fence.owner().get().may_start());
    assert_eq!(std::fs::read_dir(host.dir.path()).unwrap().count(), 0);

    let host = Host::new([ended([])]);
    let ours = (ATTACHED, Duration::ZERO, vec![]);
    assert_eq!(
        host.settle().await,
        ours,
        "ours is supervised, not waited for"
    );
}

#[tokio::test(start_paused = true)]
async fn a_silent_akortd_holds_the_window_only_for_a_bounded_time() {
    for (found, owner) in [(true, Ownership::Unknown), (false, Ownership::Ours)] {
        let (open, answer) = stream([]);
        let host = if found {
            Host::found([answer])
        } else {
            Host::new([answer])
        };
        assert_eq!(host.settle().await, (ATTACHED, SETTLE_TIMEOUT, vec![]));
        assert_eq!(host.fence.owner().get(), owner);
        drop(open);
    }
}

#[tokio::test(start_paused = true)]
async fn a_quit_ends_the_startup() {
    let (_open, answer) = stream([event(Event::Quit(v1::QuitDesktop {}))]);
    let host = Host::found([answer]);
    let (settled, _, seen) = host.settle().await;
    assert_eq!(settled, Ok(Readiness::QuitRequested));
    assert_eq!(seen, [PresenceEvent::Quit]);
}

#[tokio::test(start_paused = true)]
async fn a_known_mismatch_outlives_its_stream_and_a_silent_successor() {
    let other = TempDir::new("presence-other");
    let host = Host::found([ended([supervised(&other, true)]), ended([nameless()])]);
    let (_, seen) = host.pauses(Duration::from_secs(2)).await;
    let hosts = [BackgroundHost::External, BackgroundHost::Unknown];
    assert_eq!(seen, hosts.map(PresenceEvent::Host));
    assert_eq!(host.fence.owner().get(), Ownership::Foreign);
}

#[tokio::test(start_paused = true)]
async fn a_supervision_report_without_a_state_dir_fails_the_startup() {
    for found in [true, false] {
        let (_open, answer) = stream([nameless()]);
        let host = if found {
            Host::found([answer])
        } else {
            Host::new([answer])
        };
        let owner = host.fence.owner().get();
        let (settled, waited, seen) = host.settle().await;
        let error = settled.unwrap_err();
        assert!(error.contains("names no state directory"), "{error}");
        assert_eq!(waited, Duration::ZERO);
        assert_eq!(seen, [PresenceEvent::Host(BackgroundHost::Unknown)]);
        assert_eq!(host.fence.owner().get(), owner, "it proves nothing");
    }
}

#[tokio::test(start_paused = true)]
async fn a_quit_missed_while_detached_still_quits_without_attaching_again() {
    let dir = TempDir::new("presence");
    let (open, answer) = stream([supervised(&dir, true)]);
    let host = Host::ours([answer], dir);
    let (events, mut seen) = unbounded_channel();
    let quit_while_detached = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let marker = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
            + 3_600_000)
            .to_string();
        std::fs::write(host.dir.path().join("desktop-quit"), marker).unwrap();
        drop(open);
    };
    tokio::join!(host.run(&events), quit_while_detached);
    assert_eq!(drain(&mut seen).last(), Some(&PresenceEvent::Quit));
    assert_eq!(host.attached.lock().unwrap().len(), 1);
}

#[test]
fn every_supervision_state_has_its_host() {
    let host = |managed, tray| {
        let supervision = v1::DesktopSupervision {
            managed,
            tray,
            ..Default::default()
        };
        assert_eq!(
            host_of(&supervision, Ownership::Foreign),
            BackgroundHost::External
        );
        host_of(&supervision, Ownership::Ours)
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
    let dir = TempDir::new("presence-stop");
    let mode = BackendMode::local_ipc(dir.path()).unwrap();
    let fence = QuitFence::new(dir.path(), &mode, std::time::SystemTime::now());
    let events = start(rt.handle(), mode, None, fence);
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
    let (_, contact) = watch::channel(Contact::Settled);
    events.send(PresenceEvent::Host(PENDING)).unwrap();
    let presence = Presence {
        events: receiver,
        contact,
    };
    let first = cx.update(|cx| {
        follow(presence, session.clone(), cx);
        session.read(cx).background.map(|b| b.host)
    });
    assert_eq!(first, Some(PENDING), "known before the first frame");
    let tray = TrayIcon::Unavailable;
    for host in [BackgroundHost::Managed { tray }, BackgroundHost::External] {
        events.send(PresenceEvent::Host(host)).unwrap();
        events.send(PresenceEvent::Raise).unwrap();
        cx.run_until_parked();
        let shown = session.read_with(cx, |s, _| s.background.map(|b| b.host));
        assert_eq!(shown, Some(host));
    }
}
