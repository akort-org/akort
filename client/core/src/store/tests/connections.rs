//! A reader that sees only the newest snapshot still learns of every connection.

use std::sync::Arc;
use std::time::Duration;

use super::scripted::ScriptedClient;
use crate::outbox::DeviceScope;
use crate::store::{AkortStore, ConnectionState};

const LONG: Duration = Duration::from_secs(600);

async fn until_live(store: &AkortStore, connections: u64) {
    let shown = store.wait_for(move |s| {
        s.connection == ConnectionState::Live && s.live_connections == connections
    });
    tokio::time::timeout(LONG, shown).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn each_live_connection_is_counted_once() {
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    let client = ScriptedClient(|_: &str, _: Vec<u8>| Ok(Vec::new()));
    let store = AkortStore::new(Arc::new(client), scope);
    assert_eq!(store.snapshot().live_connections, 0);
    store.start();
    for connections in 1..=3 {
        until_live(&store, connections).await;
        tokio::time::sleep(LONG).await;
        assert_eq!(store.snapshot().live_connections, connections);
        store.reconnect_now();
    }
}
