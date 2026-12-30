//! A start that fails half way leaves every generation, endpoint and recorded flag as it was.

use akort_daemon_routing::routing::accounts::{
    SourceBinding, register_source, sync_routable_account_in_tx,
};

use super::*;

const FIRST: &str = "gpu-a";
const SECOND: &str = "gpu-b";

/// The generations in SQL, the stored endpoints and the recorded flags.
type Stored = (Vec<(String, i64)>, [Option<AccountEndpoint>; 2], Flags);

fn both(first: &str, second: &str) -> Flags {
    let flag = |id: &str, url: &str| {
        let secret = Some(SecretRef::Env(format!("KEY_{}", id.replace('-', "_"))));
        let url = url.to_owned();
        (id.to_owned(), AccountEndpoint { url, secret })
    };
    Flags::from([flag(FIRST, first), flag(SECOND, second)])
}

/// `gpu-a` is a Local /v1 account and `gpu-b` one of `second`.
async fn with_accounts(name: &str, second: &'static str) -> Host {
    let host = Host::new(name);
    let added = host.daemon.host(move |tx| {
        for (id, provider) in [(FIRST, "local_v1"), (SECOND, second)] {
            let binding = match provider {
                "local_v1" => SourceBinding::Endpoint(GPU),
                _ => SourceBinding::OwnHome,
            };
            let row = register_source(tx, provider, id, id, 200, binding).expect("source");
            sync_routable_account_in_tx(tx, &row);
        }
        Ok(())
    });
    added.await.expect("host").expect("accounts");
    host
}

async fn stored(host: &Host) -> Stored {
    let generations = host.daemon.query_ledger(|sql| {
        let mut rows = sql.prepare(
            "SELECT account_id, generation FROM account_sources WHERE account_id IN (?1, ?2) ORDER BY account_id",
        )?;
        let rows = rows.query_map([FIRST, SECOND], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    });
    let generations = generations.await.expect("generations");
    let (endpoints, flags) = host.daemon.read(|state| {
        let endpoint = |id: &str| state.internal.accounts[id].endpoint.clone();
        let flags = state.internal.route_endpoints.clone();
        ([endpoint(FIRST), endpoint(SECOND)], flags)
    });
    (generations, endpoints, flags)
}

fn at(first: i64, second: i64, flags: &Flags) -> Stored {
    let generations = vec![(FIRST.to_owned(), first), (SECOND.to_owned(), second)];
    let endpoints = [FIRST, SECOND].map(|id| flags.get(id).cloned());
    (generations, endpoints, flags.clone())
}

async fn run_sql(host: &Host, sql: &'static str) {
    let ran = host.daemon.host(move |tx| {
        tx.sql.execute_batch(sql).expect("test trigger");
        Ok(())
    });
    ran.await.expect("host").expect("test trigger");
}

#[tokio::test]
async fn f536_a_failure_on_the_second_account_undoes_the_first_and_a_retry_applies_both() {
    let host = with_accounts("route-half", "local_v1").await;
    let old = both("https://a1.example/v1", "https://b1.example/v1");
    host.start_with(&old).await;
    let before = stored(&host).await;
    assert_eq!(before, at(2, 2, &old));

    // Whichever account goes first gets through; the second one aborts.
    run_sql(
        &host,
        "CREATE TEMP TRIGGER fail_second_flag BEFORE UPDATE OF generation ON main.account_sources
           WHEN NEW.generation > OLD.generation AND EXISTS (SELECT 1 FROM main.account_sources
             WHERE account_id IN ('gpu-a', 'gpu-b') AND account_id <> NEW.account_id AND generation > 2)
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END",
    )
    .await;
    let new = both("https://a2.example/v1", "https://b2.example/v1");
    let failed = reconcile_route_endpoints(&host.daemon, &new).await;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(stored(&host).await, before);

    let mut one = old.clone();
    one.insert(FIRST.to_owned(), new[FIRST].clone());
    host.start_with(&one).await;
    assert_eq!(
        stored(&host).await,
        at(3, 2, &one),
        "the trigger lets a single change through"
    );
    host.start_with(&old).await;
    assert_eq!(stored(&host).await, at(4, 2, &old));

    run_sql(&host, "DROP TRIGGER temp.fail_second_flag").await;
    host.start_with(&new).await;
    assert_eq!(stored(&host).await, at(5, 3, &new));
    host.daemon.shutdown();
}

#[tokio::test]
async fn f536_a_flag_for_another_providers_account_refuses_every_flag_of_the_start() {
    let host = with_accounts("route-wrong-provider", "codex").await;
    let before = stored(&host).await;
    let flags = both("https://a1.example/v1", "https://b1.example/v1");
    let refused = reconcile_route_endpoints(&host.daemon, &flags).await;
    let refused = refused.expect_err("a Codex account takes no route endpoint");
    assert!(
        refused.contains(SECOND) && refused.contains("codex"),
        "{refused}"
    );
    assert!(
        !refused.contains("b1.example") && !refused.contains("KEY_"),
        "{refused}"
    );
    assert_eq!(stored(&host).await, before);

    let valid = Flags::from([(FIRST.to_owned(), flags[FIRST].clone())]);
    host.start_with(&valid).await;
    assert_eq!(stored(&host).await, at(2, 1, &valid));
    host.daemon.shutdown();
}
