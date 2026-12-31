//! Work counters for the scale tests: region renders, and rows built and visited per surface.
//!
//! Compiled for tests only, in the crate under test or through the `test-support` feature. Every
//! count sits where the work happens, so work that later stops being done stops being counted.
//! "Visited" is a row read outside building its element: scanned, looked up, ordered, compared or
//! remeasured, once for each time that happens.

use std::cell::{Cell, RefCell};

#[derive(Clone, Copy, Debug)]
#[doc(hidden)]
pub enum Region {
    Rail,
    Header,
    Chat,
    Panel,
    Status,
    Overlays,
    Center,
}

#[doc(hidden)]
pub const REGIONS: usize = 7;

#[derive(Clone, Copy, Debug)]
#[doc(hidden)]
pub enum Surface {
    Coordinator,
    AgentChat,
    Sidebar,
    Home,
    /// Agent facts of the Tree, which are folded from transcript rows.
    Tree,
}

const SURFACES: usize = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[doc(hidden)]
pub struct Rows {
    #[doc(hidden)]
    pub built: usize,
    #[doc(hidden)]
    pub visited: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[doc(hidden)]
pub struct Counts {
    /// Indexed by [`Region`].
    #[doc(hidden)]
    pub renders: [usize; REGIONS],
    surfaces: [Rows; SURFACES],
}

impl Counts {
    #[doc(hidden)]
    pub fn rows(&self, surface: Surface) -> Rows {
        self.surfaces[surface as usize]
    }
}

thread_local! {
    static COUNTS: RefCell<Counts> = RefCell::new(Counts::default());
    static PROJECT_LIST_READER: Cell<Surface> = const { Cell::new(Surface::Sidebar) };
}

#[doc(hidden)]
pub fn rendered(region: Region) {
    COUNTS.with_borrow_mut(|counts| counts.renders[region as usize] += 1);
}

#[doc(hidden)]
pub fn built(surface: Surface) {
    COUNTS.with_borrow_mut(|counts| counts.surfaces[surface as usize].built += 1);
}

#[doc(hidden)]
pub fn visited(surface: Surface, rows: usize) {
    COUNTS.with_borrow_mut(|counts| counts.surfaces[surface as usize].visited += rows);
}

/// Counts since the last call.
#[doc(hidden)]
pub fn take() -> Counts {
    COUNTS.take()
}

/// One project or thread read by the grouping that the sidebar and Home share.
#[doc(hidden)]
pub fn project_list_visited() {
    visited(PROJECT_LIST_READER.get(), 1);
}

/// Charges project grouping to `surface` until dropped; otherwise it counts for the sidebar.
#[doc(hidden)]
pub fn project_list_read_by(surface: Surface) -> ProjectListReader {
    ProjectListReader(PROJECT_LIST_READER.replace(surface))
}

#[doc(hidden)]
pub struct ProjectListReader(Surface);

impl Drop for ProjectListReader {
    fn drop(&mut self) {
        PROJECT_LIST_READER.set(self.0);
    }
}
