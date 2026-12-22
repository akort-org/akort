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
pub(crate) mod registry;
mod route_switch;
mod rows;
mod splice;
mod state;
#[cfg(test)]
mod test_host;
#[cfg(test)]
pub(in crate::views) mod test_rows;
mod view;

pub(crate) use jump::{CitationJump, jump_to_citation};
pub(crate) use model::{ChatModel, ChatStyle, CoordinatorModel, RouteSwitch};
pub(crate) use route_switch::switch_index;
#[cfg(test)]
pub(crate) use rows::Row;
pub(crate) use rows::{ChatRows, RowId};
pub(crate) use state::CodeBlock;
pub(crate) use view::{ChatView, RowScope};
