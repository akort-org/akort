//! Transcript rows held as one immutable window per resident thread, so a delta copies one chunk and never a whole history.

mod chunk;
mod counters;
mod diff;
mod edit;
mod guard;
mod line;
mod map;
mod older;
mod page;
mod summary;
mod trie;
mod window;

pub use chunk::TranscriptChunk;
#[cfg(feature = "test-support")]
pub use counters::{Counters, measure};
pub use diff::WindowDiff;
pub use guard::TranscriptItemMut;
pub use line::transcript_line;
pub use map::Transcripts;
pub(crate) use older::PageToken;
pub use older::{LoadOlder, OlderState};
pub(crate) use page::{Fit, Page};
pub use summary::{ThreadSummaries, ThreadSummary};
pub(crate) use window::Coverage;
pub use window::ThreadWindow;

#[cfg(test)]
mod tests;
