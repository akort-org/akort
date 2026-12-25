use parking_lot::Mutex;

use super::bounded::BoundedRow;
use super::listing::{MAX_LIST_PAGES, collect_pages};
use super::{PagedList, ProviderListing};
use crate::client::{AkortClient, list_account_sources_request};
use crate::{ClientError, v1};

/// The account sources of a host, and what came with them.
pub(super) struct AccountListing {
    /// From the first page only, even when a later one failed; `None` when the listing began after it.
    pub(super) providers: Option<ProviderListing>,
    /// Every account source from `start` on, and the accounts folder the host reported with them.
    pub(super) sources: Result<(PagedList<v1::AccountSource>, Option<String>), ClientError>,
}

pub(super) async fn list_account_sources(
    client: &dyn AkortClient,
    start: Option<&str>,
    window: impl Fn(String, u32) -> v1::Window,
) -> AccountListing {
    let root = Mutex::new(None);
    let providers = Mutex::new(None);
    let listed = collect_pages(
        MAX_LIST_PAGES,
        v1::AccountSource::MAX_ROWS,
        start,
        |token, size| {
            let call = client
                .list_account_sources(list_account_sources_request(window(token.clone(), size)));
            let is_first = start.is_none() && token.is_empty();
            let (root, providers) = (&root, &providers);
            async move {
                let mut answer = call.await;
                if is_first {
                    let listed = answer
                        .as_mut()
                        .map(|response| std::mem::take(&mut response.providers))
                        .map_err(|error| &*error);
                    *providers.lock() = ProviderListing::of_first_page(listed);
                }
                let response = answer?;
                if let Some(reported) = response.accounts_root {
                    *root.lock() = Some(reported);
                }
                Ok((response.rows, response.page))
            }
        },
    )
    .await;
    AccountListing {
        providers: providers.into_inner(),
        sources: listed.map(|listed| (listed, usable_root(root.into_inner()))),
    }
}

fn usable_root(root: Option<String>) -> Option<String> {
    root.filter(|root| {
        let shown = !root.is_empty() && root.len() <= akort_proto::MAX_ACCOUNT_HOME_PATH_BYTES;
        if !shown {
            tracing::warn!(
                bytes = root.len(),
                "ignoring an unusable accounts folder from the host"
            );
        }
        shown
    })
}
