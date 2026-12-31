//! Route rollover journal rows and harness label resolution.

use super::*;

#[tokio::test]
async fn a_rollover_names_the_harness_it_moved_to() {
    let host = Host::open();
    host.write(|tx| {
        seed_quiet(tx);
        let harness = v1::Harness {
            r#ref: Some(tx.make_ref(v1::Harness::KIND, "codex", 1)),
            harness_key: "codex".into(),
            label: "Codex".into(),
            ..Default::default()
        };
        tx.put(harness);
    })
    .await;
    for (id, from) in [("moved", "claude"), ("stayed", "codex")] {
        host.write(move |tx| {
            let route = |harness: &str| v1::RouteTarget {
                harness_key: harness.into(),
                ..Default::default()
            };
            tx.put(v1::RouteEvent {
                r#ref: Some(tx.make_ref("route_events", id, 1)),
                agent_id: "root".into(),
                kind: Some(RouteEventKind::Rollover as i32),
                from_route: Some(route(from)),
                to_route: Some(route("codex")),
                ..Default::default()
            });
        })
        .await;
    }
    let titles: Vec<_> = host
        .rows()
        .iter()
        .map(|r| r.subject_title.clone())
        .collect();
    assert_eq!(titles, ["Codex", ""], "only another harness is a move");
}

#[tokio::test]
async fn two_rollovers_in_one_transaction_name_each_harness_and_keep_it_after_rename() {
    let host = Host::open();
    host.write(|tx| {
        seed_quiet(tx);
        put_agent(tx, "child", "mission", Some("root"), AgentState::Running);
        for (key, label) in [("codex", "Codex"), ("gemini", "Gemini")] {
            tx.put(v1::Harness {
                r#ref: Some(tx.make_ref(v1::Harness::KIND, key, 1)),
                harness_key: key.into(),
                label: label.into(),
                ..Default::default()
            });
        }
    })
    .await;

    host.write(|tx| {
        let route = |harness: &str| v1::RouteTarget {
            harness_key: harness.into(),
            ..Default::default()
        };
        for (id, agent, to) in [("m1", "root", "codex"), ("m2", "child", "gemini")] {
            tx.put(v1::RouteEvent {
                r#ref: Some(tx.make_ref("route_events", id, 1)),
                agent_id: agent.into(),
                kind: Some(RouteEventKind::Rollover as i32),
                from_route: Some(route("claude")),
                to_route: Some(route(to)),
                ..Default::default()
            });
        }
    })
    .await;

    let titles = || {
        host.rows()
            .into_iter()
            .map(|row| (row.agent_id, row.subject_title))
            .collect::<BTreeMap<_, _>>()
    };
    let expected = BTreeMap::from([
        (Some("root".into()), "Codex".into()),
        (Some("child".into()), "Gemini".into()),
    ]);
    assert_eq!(titles(), expected);

    host.write(|tx| {
        let mut harness = tx.get::<v1::Harness>("codex").cloned().expect("codex");
        harness.label = "Codex Renamed".into();
        tx.put(harness);
    })
    .await;
    assert_eq!(titles(), expected, "written rows keep the old label");
}

#[tokio::test]
async fn a_rollover_warns_once_per_event_when_the_harness_label_is_missing_or_empty() {
    #[derive(Clone, Default)]
    struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let host = Host::open();
    host.write(|tx| {
        seed_quiet(tx);
        put_agent(tx, "child", "mission", Some("root"), AgentState::Running);
        tx.put(v1::Harness {
            r#ref: Some(tx.make_ref(v1::Harness::KIND, "blank", 1)),
            harness_key: "blank".into(),
            label: String::new(),
            ..Default::default()
        });
    })
    .await;

    let log = Capture::default();
    let sink = log.clone();
    let done = host.store.run(move |writer| {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            writer.internal(|tx| {
                let route = |harness: &str| v1::RouteTarget {
                    harness_key: harness.into(),
                    ..Default::default()
                };
                for (id, agent, to) in [
                    ("r-missing", "root", "ghost"),
                    ("r-empty", "child", "blank"),
                ] {
                    tx.put(v1::RouteEvent {
                        r#ref: Some(tx.make_ref("route_events", id, 1)),
                        agent_id: agent.into(),
                        kind: Some(RouteEventKind::Rollover as i32),
                        from_route: Some(route("claude")),
                        to_route: Some(route(to)),
                        ..Default::default()
                    });
                }
                Ok(())
            })
        })
    });
    done.await
        .expect("run")
        .expect("no storage error")
        .expect("accepted");

    let titles: BTreeMap<_, _> = host
        .rows()
        .into_iter()
        .map(|row| (row.agent_id, row.subject_title))
        .collect();
    assert_eq!(
        titles,
        BTreeMap::from([
            (Some("root".into()), "ghost".into()),
            (Some("child".into()), "blank".into()),
        ])
    );
    let output = String::from_utf8(log.0.lock().expect("log").clone()).expect("utf-8");
    let warns: Vec<_> = output
        .lines()
        .filter(|line| line.contains("WARN"))
        .collect();
    assert_eq!(warns.len(), 2, "{output}");
    assert!(
        warns
            .iter()
            .any(|line| line.contains("harness_key=ghost") && line.contains("agent_id=root")),
        "{output}"
    );
    assert!(
        warns
            .iter()
            .any(|line| line.contains("harness_key=blank") && line.contains("agent_id=child")),
        "{output}"
    );
}
