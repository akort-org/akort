//! Which rows were on screen, and what follows: read marks, held-back toasts and banners.

/// State of the last painted frame that only this module changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExposureState {}
