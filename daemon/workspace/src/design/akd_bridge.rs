// SPDX-License-Identifier: AGPL-3.0-only
//! Pure parts of the akort-design preview bridge; the bridge itself needs the daemon.

#[doc(hidden)]
pub mod compat;
#[doc(hidden)]
pub mod config;
#[doc(hidden)]
pub mod exec;
#[doc(hidden)]
pub mod metadata;
#[doc(hidden)]
pub mod project;
#[doc(hidden)]
pub mod workspace;
mod xml;

use config::{AkortDesignBridgeConfig, PreviewScope};
