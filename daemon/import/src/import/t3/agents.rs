// SPDX-License-Identifier: AGPL-3.0-only
//! Loads the transcripts and identities of the kept child agents.
#![allow(dead_code)]

use super::raw::{KeptAgent, RawGroup, TurnShare};
use super::reader::Reader;
use super::roles::Roles;
use super::schema::Schema;
use crate::error::Rejection;
use crate::import::umcode::LoadedAgent;

pub(super) fn load_agents(
    main: &Reader<'_>,
    schema: &Schema,
    roles: &Roles<'_>,
    group: &RawGroup,
    kept: &[KeptAgent],
    share: &TurnShare,
) -> Result<Vec<LoadedAgent>, Rejection> {
    let _ = (main, schema, roles, group, kept, share);
    unimplemented!("load_agents")
}
