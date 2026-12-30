//! A snapshot load does without a list only when the host keeps it for the owner.

use std::sync::Arc;

use prost::Message;

use super::scripted::ScriptedClient;
use crate::outbox::DeviceScope;
use crate::store::AkortStore;
use crate::sync::{Collection, InterestSpec};
use crate::{ClientError, v1};

const OPTIONAL_READS: [&str; 7] = [
    "list_project_records",
    "list_imports",
    "list_thread_read_grants",
    "list_account_sources",
    "get_update_status",
    "list_tab_bindings",
    "list_scheduled_tasks",
];

/// Loads the whole environment from a host that answers `refused` with `error` and every other list emptily.
async fn load(refused: &'static str, error: ClientError) -> Result<(), ClientError> {
    let client = ScriptedClient(move |method: &str, _request: Vec<u8>| {
        if method == refused {
            return Err(error.clone());
        }
        if method == "list_account_sources" {
            let page = v1::ListAccountSourcesResponse {
                providers: vec![v1::ProviderDescriptor::default()],
                ..Default::default()
            };
            return Ok(page.encode_to_vec());
        }
        Ok(Vec::new())
    });
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    let store = AkortStore::new(Arc::new(client), scope);
    let spec = InterestSpec {
        interest_id: "all".into(),
        collection: Collection::All,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    };
    let generation = {
        let mut state = store.inner.state.lock();
        state.table.subscribe(spec.clone());
        state.table.generation("all").unwrap()
    };
    let loaded = store.inner.fetch(&spec, generation, 1, None).await;
    loaded.map(drop)
}

#[tokio::test]
async fn a_list_the_host_does_not_serve_fails_the_load() {
    for method in OPTIONAL_READS {
        let error = ClientError::IncompatibleProtocol(format!("{method} is not served"));
        assert_eq!(load(method, error.clone()).await, Err(error));
    }
}

#[tokio::test]
async fn a_list_kept_for_the_owner_does_not_fail_the_load() {
    for method in OPTIONAL_READS {
        let denied = ClientError::Unauthorized("owner only".into());
        assert_eq!(load(method, denied).await, Ok(()), "{method}");
    }
}
