use crate::storage::Tx;

/// The ids of a new mission and its root agent.
pub(crate) fn create_mission_in_tx(
    tx: &mut Tx<'_>,
    project_id: &str,
    title: &str,
    archived: bool,
) -> (String, String) {
    super::create_mission_in_tx(tx, project_id, title, archived)
}
