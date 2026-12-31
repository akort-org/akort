use tokio_stream::StreamExt;

use super::*;

async fn reported(events: &mut DesktopEvents) -> Option<bool> {
    let event = events.next().await.expect("open").expect("ok").event;
    let Some(Event::Supervision(supervision)) = event else {
        panic!("expected the supervision, got {event:?}");
    };
    supervision.allows_uncontained_workers
}

#[tokio::test]
async fn every_supervision_says_whether_agents_run_without_a_sandbox() {
    for allowed in [false, true] {
        let hub = Arc::new(DesktopHub::new());
        let events = hub.attach("ui".to_owned()).expect("attach");
        let mut events = events.of("/state".to_owned(), allowed);
        assert_eq!(reported(&mut events).await, Some(allowed));
        hub.set_tray(v1::DesktopTrayState::Visible);
        assert_eq!(reported(&mut events).await, Some(allowed), "after a change");
    }
}
