use parking_lot::Mutex;

use super::PagedList;
use super::bounded::BoundedRow;
use super::listing::{MAX_LIST_PAGES, collect_pages};
use crate::client::{AkortClient, list_account_sources_request};
use crate::{ClientError, v1};

/// Every account source from `start` on, and the accounts folder the host reported with them.
pub(super) async fn list_account_sources(
    client: &dyn AkortClient,
    start: Option<&str>,
    window: impl Fn(String, u32) -> v1::Window,
) -> Result<(PagedList<v1::AccountSource>, Option<String>), ClientError> {
    let root = Mutex::new(None);
    let listed = collect_pages(
        MAX_LIST_PAGES,
        v1::AccountSource::MAX_ROWS,
        start,
        |token, size| {
            let call =
                client.list_account_sources(list_account_sources_request(window(token, size)));
            let root = &root;
            async move {
                call.await.map(|response| {
                    if let Some(reported) = response.accounts_root {
                        *root.lock() = Some(reported);
                    }
                    (response.rows, response.page)
                })
            }
        },
    )
    .await?;
    let root = root.into_inner().filter(|root| {
        let shown = !root.is_empty() && root.len() <= akort_proto::MAX_ACCOUNT_HOME_PATH_BYTES;
        if !shown {
            tracing::warn!(
                bytes = root.len(),
                "ignoring an unusable accounts folder from the host"
            );
        }
        shown
    });
    Ok((listed, root))
}
