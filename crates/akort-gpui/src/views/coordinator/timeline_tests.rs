use super::*;

const ROOT: &str = "agent-billing";

fn snapshot() -> StoreSnapshot {
    let mut snapshot = StoreSnapshot::default();
    let mission = v1::Mission {
        root_id: ROOT.to_owned(),
        ..Default::default()
    };
    Arc::make_mut(&mut snapshot.missions).insert("mission-billing".to_owned(), mission);
    let agents = Arc::make_mut(&mut snapshot.agents);
    agents.insert(ROOT.to_owned(), v1::Agent::default());
    let worker = v1::Agent {
        parent_id: Some(ROOT.to_owned()),
        ..Default::default()
    };
    agents.insert("a".to_owned(), worker);
    let mut event = v1::RouteEvent {
        r#ref: Some(v1::Ref {
            id: "switch".to_owned(),
            ..Default::default()
        }),
        agent_id: "a".to_owned(),
        kind: Some(v1::RouteEventKind::Rollover as i32),
        from_account_key: "first".to_owned(),
        to_account_key: "second".to_owned(),
        ..Default::default()
    };
    event.occurred_at.get_or_insert_default().seconds = 20;
    Arc::make_mut(&mut snapshot.route_events).insert("switch".to_owned(), event);
    snapshot
}

fn edit(snapshot: &mut StoreSnapshot, change: impl FnOnce(&mut v1::RouteEvent)) {
    let events = Arc::make_mut(&mut snapshot.route_events);
    change(events.get_mut("switch").expect("switch"));
}

#[test]
fn route_event_row_claims_only_what_the_event_records() {
    let mut snapshot = snapshot();
    let expected = UnrecordedSwitch {
        agent_id: "a".to_owned(),
        notice: v1::HandoffNotice {
            from_account_key: "first".to_owned(),
            to_account_key: "second".to_owned(),
            ..Default::default()
        },
        row: RouteSwitch {
            key: "switch".into(),
            occurred_at: Some((20, 0)),
        },
    };
    assert_eq!(
        UnrecordedSwitch::find(&snapshot, ROOT),
        Some(expected.clone())
    );

    for (kind, cause, reason) in [
        (
            v1::RouteEventKind::Rollover,
            Some(v1::ErrorClass::MacroQuotaExhausted),
            v1::HandoffReason::Quota,
        ),
        (
            v1::RouteEventKind::Rollover,
            Some(v1::ErrorClass::ProviderOutage),
            v1::HandoffReason::Outage,
        ),
        (
            v1::RouteEventKind::ManualSwitch,
            None,
            v1::HandoffReason::Manual,
        ),
        (
            v1::RouteEventKind::Failback,
            None,
            v1::HandoffReason::Failback,
        ),
    ] {
        edit(&mut snapshot, |event| {
            event.kind = Some(kind as i32);
            event.cause = cause.map(|cause| cause as i32);
        });
        let recorded = UnrecordedSwitch::find(&snapshot, ROOT).expect("route event");
        let mut with_reason = expected.clone();
        with_reason.notice.reason = Some(reason as i32);
        assert_eq!(recorded, with_reason, "no context policy or cache impact");
    }

    edit(&mut snapshot, |event| {
        event.kind = Some(v1::RouteEventKind::Released as i32);
        event.to_account_key.clear();
    });
    let released = UnrecordedSwitch::find(&snapshot, ROOT);
    assert_eq!(released, None, "a released route is not a switch");
}

#[gpui::test]
fn route_events_are_read_again_only_when_a_source_changes(cx: &mut gpui::TestAppContext) {
    let mut snapshot = snapshot();
    let latest = |snapshot: &StoreSnapshot, cx: &mut gpui::TestAppContext| {
        cx.update(|cx| UnrecordedSwitch::latest(snapshot, ROOT, cx))
    };
    let first = latest(&snapshot, cx).expect("route event");
    snapshot.revision += 1;
    let same = latest(&snapshot, cx).expect("route event");
    assert!(Arc::ptr_eq(&first, &same));

    edit(&mut snapshot, |event| {
        event.to_account_key = "third".to_owned()
    });
    let next = latest(&snapshot, cx).expect("route event");
    assert_eq!(next.notice.to_account_key, "third");
    assert!(cx.update(|cx| UnrecordedSwitch::latest(&snapshot, "elsewhere", cx).is_none()));
}
