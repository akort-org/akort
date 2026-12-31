//! One conversation as a virtual list: `registry::open` its view, `sync` it in the frame that draws it, then `render_rows`.

#[cfg(test)]
mod budget_tests;
#[cfg(test)]
mod counters;
#[cfg(test)]
mod follow_tests;
mod groups;
mod hold;
mod jump;
pub(crate) mod late;
mod mentions;
mod model;
mod older;
mod older_search;
#[doc(hidden)]
pub mod registry;
mod replies;
mod reply_rows;
#[cfg(test)]
mod reply_rows_tests;
mod reply_start;
mod route_switch;
mod rows;
mod splice;
mod state;
#[cfg(test)]
mod test_host;
#[cfg(test)]
pub(crate) mod test_rows;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
mod view;

pub(crate) use model::{ChatModel, ChatStyle, CoordinatorModel, RouteSwitch};
pub(crate) use older::load_ahead;
pub(crate) use older_search::{cancel_searches, follow_citation, render_search};
pub(crate) use replies::ReplySource;
pub(crate) use reply_rows::ReplyStart;
pub(crate) use route_switch::switch_index;
#[cfg(test)]
pub(crate) use rows::Row;
#[doc(hidden)]
pub use rows::{ChatRows, RowId};
#[doc(hidden)]
pub use state::CodeBlock;
#[doc(hidden)]
pub use view::ChatView;
pub(crate) use view::RowScope;
