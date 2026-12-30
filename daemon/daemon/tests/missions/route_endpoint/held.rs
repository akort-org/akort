//! An approved route held because its Local /v1 account lost its endpoint, and what a start that brings it back does.

use super::*;

const QUESTION: &str = "held-question";

type Card = (String, v1::ModelApprovalBinding);

/// Every model card of `child`, decided or not, and the ones still open.
fn cards(host: &Host, child: &str) -> (usize, Vec<Card>) {
    host.daemon.read(|state| {
        let requests = state.rows::<v1::OwnerRequest>().values();
        let cards = requests.filter_map(|request| match request.body.as_ref() {
            Some(v1::owner_request::Body::ModelApproval(body)) if request.source_id == child => {
                Some((request, body))
            }
            _ => None,
        });
        let cards: Vec<_> = cards.collect();
        let open = cards.iter().filter(|(row, _)| row.resolution.is_none());
        let open = open.map(|(row, body)| {
            let id = row.r#ref.clone().expect("card ref").id;
            (id, body.binding.clone().expect("card binding"))
        });
        (cards.len(), open.collect())
    })
}

fn is_parked(host: &Host, child: &str) -> bool {
    let daemon = &host.daemon;
    daemon.read(|state| state.internal.agents[child].pending_route.is_some())
}

/// How many turns of `child` were started.
fn started(host: &Host, child: &str) -> i64 {
    let sql = format!(
        "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_kind = 'agents' AND target_id = '{child}'"
    );
    common::count(&host.daemon, &sql)
}

async fn ask_question(host: &Host, child: &str) {
    let child = child.to_owned();
    let asked = host.daemon.host(move |tx| {
        let body = v1::owner_request::Body::Escalation(v1::EscalationBody::default());
        tx.put(v1::OwnerRequest {
            r#ref: Some(tx.make_ref("requests", QUESTION, 1)),
            source_id: child,
            blocking: true,
            body: Some(body),
            ..Default::default()
        });
        Ok(())
    });
    asked.await.expect("host").expect("question");
}

async fn answer_question(host: &Host) {
    let answer = v1::request_answer::Answer::OptionKey("go".into());
    let request = v1::AnswerRequestRequest {
        meta: common::meta(common::local(), 0),
        request_id: QUESTION.into(),
        answer: Some(v1::RequestAnswer {
            answer: Some(answer),
        }),
    };
    let answered = host.daemon.submit(&owner(), request).await;
    assert_accepted(&answered.expect("answer"));
}

#[tokio::test]
async fn a_returning_endpoint_asks_the_owner_once_and_the_new_approval_runs_the_task_once() {
    let host = Host::new("route-held");
    let key = account_secret_ref(SecretScheme::Vault, "local_v1", ACCOUNT);
    host.add(GPU, Some(key)).await;
    let flag = flags(FLAG);
    host.start_with(&flag).await;
    host.route_implementers(true).await;
    let (child, card) = host.spawned().await;
    ask_question(&host, &child).await;
    assert_accepted(&host.approve(&card.expect("a gated model")).await);
    assert!(is_parked(&host, &child), "the question still blocks it");

    host.start_with(&Flags::new()).await;
    assert_eq!(host.stored().0, None);
    answer_question(&host).await;
    assert!(
        is_parked(&host, &child),
        "held: its account has no endpoint"
    );
    assert_eq!(cards(&host, &child), (1, vec![]));
    assert_eq!(started(&host, &child), 0);

    // The returning flag bumps the generation, so the old approval no longer covers the account.
    for start in 1..=2 {
        host.start_with(&flag).await;
        assert_eq!(host.stored().0.as_deref(), Some(FLAG));
        let (all, open) = cards(&host, &child);
        assert_eq!((all, open.len()), (2, 1), "start {start}: asked once");
        assert!(is_parked(&host, &child));
        assert_eq!(started(&host, &child), 0);
    }

    let (_, open) = cards(&host, &child);
    assert_accepted(&host.approve(&open[0]).await);
    for start in [false, true] {
        if start {
            host.start_with(&flag).await;
        }
        assert!(!is_parked(&host, &child));
        let pin = |state: &akort_daemon::state::DaemonState| state.get::<v1::Pin>(&child).cloned();
        assert_eq!(host.daemon.read(pin).expect("pin").account_key, ACCOUNT);
        assert_eq!(started(&host, &child), 1, "start={start}");
        assert_eq!(cards(&host, &child), (2, vec![]));
    }
    host.daemon.shutdown();
}
