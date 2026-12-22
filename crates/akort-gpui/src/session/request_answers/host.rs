//! Asks the host itself what became of one answer; the store's cached rows prove nothing here.

use std::time::Duration;

use akort_client::{AkortStore, ClientError, Rpc};

use crate::v1;

/// Giving up on a read loses nothing: the answer it asks about is untouched.
const READ_LIMIT: Duration = Duration::from_secs(10);
const PAGE_SIZE: u32 = 100;

pub(super) enum HostReceipt {
    Found(Box<v1::Receipt>),
    /// The host never committed the command.
    Absent,
    Unread,
}

pub(super) struct HostReading {
    pub(super) receipt: HostReceipt,
    /// The request as the host returned it; `None` when it was not listed or not read.
    pub(super) request: Option<v1::OwnerRequest>,
}

async fn read<T>(rpc: Rpc<T>) -> Result<T, ClientError> {
    let late = |_| Err(ClientError::Transport("read timed out".to_owned()));
    tokio::time::timeout(READ_LIMIT, rpc)
        .await
        .unwrap_or_else(late)
}

async fn read_receipt(store: &AkortStore, command_id: &str) -> HostReceipt {
    use v1::receipt_lookup::Lookup;
    let query = store.receipt(v1::ReceiptQuery {
        environment_id: store.scope().environment_id.clone(),
        device_id: store.scope().device_id.clone(),
        client_request_id: command_id.to_owned(),
    });
    match read(query).await.map(|found| found.lookup) {
        Ok(Some(Lookup::Receipt(receipt))) => HostReceipt::Found(Box::new(receipt)),
        Ok(Some(Lookup::Absent(_))) => HostReceipt::Absent,
        Ok(None) => {
            tracing::warn!(command_id, "empty receipt lookup; the answer stays unknown");
            HostReceipt::Unread
        }
        Err(error) => {
            tracing::warn!(%error, command_id, "receipt not read; the answer stays unknown");
            HostReceipt::Unread
        }
    }
}

/// Pages through the host's requests until `request_id` turns up or the list ends.
async fn find_request(
    store: &AkortStore,
    request_id: &str,
) -> Result<Option<v1::OwnerRequest>, ClientError> {
    let client = store.client();
    let mut page_token = String::new();
    loop {
        let listed = read(client.list_requests(v1::ListRequestsRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: store.scope().environment_id.clone(),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: PAGE_SIZE,
                    page_token: page_token.clone(),
                }),
                direction: Some(v1::Direction::Forward as i32),
                ..Default::default()
            }),
        }))
        .await?;
        let is_wanted =
            |row: &v1::OwnerRequest| row.r#ref.as_ref().is_some_and(|r| r.id == request_id);
        if let Some(row) = listed.rows.into_iter().find(is_wanted) {
            return Ok(Some(row));
        }
        let Some(page) = listed.page.filter(|page| page.has_more) else {
            return Ok(None);
        };
        if page.next_page_token.is_empty() || page.next_page_token == page_token {
            return Err(ClientError::IncompatibleProtocol(
                "request list has more rows but no next page".to_owned(),
            ));
        }
        page_token = page.next_page_token;
    }
}

/// Reads the receipt first, so a request read as open afterwards was open without that command.
pub(super) async fn read_answer(
    store: AkortStore,
    command_id: String,
    request_id: String,
) -> HostReading {
    let receipt = read_receipt(&store, &command_id).await;
    if matches!(receipt, HostReceipt::Found(_)) {
        let reconcile = store.reconcile_pending();
        tokio::spawn(async move {
            if let Err(error) = reconcile.await {
                tracing::warn!(%error, "some unanswered commands remain unresolved");
            }
        });
    }
    let request = match find_request(&store, &request_id).await {
        Ok(Some(request)) => Some(request),
        Ok(None) => {
            tracing::warn!(request_id, "the host does not list this request");
            None
        }
        Err(error) => {
            tracing::warn!(%error, request_id, "request not read from the host");
            None
        }
    };
    HostReading { receipt, request }
}
