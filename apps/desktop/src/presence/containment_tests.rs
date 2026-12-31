use akort_gpui::session::BackgroundMode;
use akort_ui_session::test_support::test_session;
use gpui::TestAppContext;
use tokio_stream::wrappers::UnboundedReceiverStream;

use super::*;
use crate::handoff::tests::TempDir;

type Reply = Result<v1::DesktopEvent, String>;

fn supervised(dir: &TempDir, allows: Option<bool>) -> Reply {
    let state_dir = std::fs::canonicalize(dir.path()).unwrap();
    Ok(v1::DesktopEvent {
        event: Some(Event::Supervision(v1::DesktopSupervision {
            managed: true,
            state_dir: state_dir.display().to_string(),
            allows_uncontained_workers: allows,
            ..Default::default()
        })),
    })
}

#[tokio::test(start_paused = true)]
async fn the_window_hears_what_the_running_host_does_whenever_that_changes() {
    let dir = TempDir::new("presence-containment");
    let path = dir.path().join("akortd.sock");
    let mode = BackendMode::Unix { path };
    let fence = QuitFence::new(dir.path(), &mode, std::time::SystemTime::now(), None);
    let (host, replies) = unbounded_channel();
    for allows in [Some(false), Some(false), Some(true), None] {
        host.send(supervised(&dir, allows)).unwrap();
    }
    let quit = Event::Quit(v1::QuitDesktop {});
    host.send(Ok(v1::DesktopEvent { event: Some(quit) }))
        .unwrap();
    let stream = std::sync::Mutex::new(Some(UnboundedReceiverStream::new(replies)));
    let attach = || {
        let stream = stream.lock().unwrap().take();
        async move { stream.ok_or_else(|| ClientError::Transport("refused".into())) }
    };
    let (events, mut seen) = unbounded_channel();
    let (contact, _) = watch::channel(Contact::Waiting);
    let run = stay_attached(attach, &fence, &events, &contact);
    let ended = tokio::time::timeout(Duration::from_secs(5), run).await;
    ended.expect("the Quit ends it");
    let heard: Vec<_> = std::iter::from_fn(|| seen.try_recv().ok())
        .filter_map(|event| match event {
            PresenceEvent::Containment(applied) => Some(applied),
            _ => None,
        })
        .collect();
    assert_eq!(heard, [Some(false), Some(true), None]);
}

#[gpui::test]
fn the_report_reaches_the_session_only_where_the_choice_exists(cx: &mut TestAppContext) {
    let session = test_session(cx, true);
    session.update(cx, |s, _| s.background = Some(BackgroundMode::new(true)));
    let report = PresenceEvent::Containment(Some(true));
    cx.update(|cx| apply(report, &session, cx));
    session.read_with(cx, |s, _| assert_eq!(s.worker_containment, None));

    session.update(cx, |s, cx| s.show_saved_containment(false, None, cx));
    cx.update(|cx| apply(report, &session, cx));
    let applied = session.read_with(cx, |s, _| s.worker_containment.unwrap().applied);
    assert_eq!(applied, Some(true));
}
