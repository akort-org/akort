//! Mission titles of the mission crate, plus the admissions that need a daemon.

pub(crate) use crate::bound::title::{
    admit_regenerate_mission_title, recover_pending_auto_titles, send_auto_title_settled,
};
pub(crate) use akort_daemon_mission::mission::title::*;
pub use akort_daemon_mission::mission::title::{
    LocalIntentTitleGenerator, TitleFuture, TitleGenerator,
};
