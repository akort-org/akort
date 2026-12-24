use rusqlite::Connection;

use super::PipeliningState;
use crate::error::DaemonError;

pub(crate) fn load(conn: &Connection) -> Result<PipeliningState, DaemonError> {
    super::load(conn)
}
