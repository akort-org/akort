// SPDX-License-Identifier: AGPL-3.0-only
//! Previews of workspace, inline and `.fig` designs through the real daemon.

#[cfg(unix)]
mod artifacts;
#[cfg(unix)]
mod attachments;
#[cfg(unix)]
mod authorization;
#[cfg(unix)]
mod jobs;
#[cfg(unix)]
mod multirepo;
pub(super) mod support;
#[cfg(not(unix))]
mod unsupported;
#[cfg(unix)]
mod workspace;
