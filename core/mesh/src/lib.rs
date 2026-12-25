//! Transport-neutral mesh crypto shared by `akortd` and `akort-client` (plan 3D-1, S1–S5, S9).

pub mod canon;
pub mod liveness;
pub mod mode2;
pub mod noise;
pub mod pake;
pub mod sealed;
pub mod tcp;
pub mod tls;
pub mod tunnel;
