use rusqlite::Connection;

use super::PipeliningState;
use crate::error::DaemonError;

#[doc(hidden)]
pub fn load(conn: &Connection) -> Result<PipeliningState, DaemonError> {
    super::load(conn)
}
