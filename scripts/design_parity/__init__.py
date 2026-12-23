"""Akort Desktop design-parity manifest and tooling."""

from .manifest import (
    MAX_DIM,
    MIN_DIM,
    DefaultsConfig,
    Dimensions,
    ManifestError,
    ParityManifest,
    ScreenConfig,
    load_manifest,
    parse_size,
    png_dimensions,
    select_screens,
)

__all__ = [
    "MAX_DIM",
    "MIN_DIM",
    "DefaultsConfig",
    "Dimensions",
    "ManifestError",
    "ParityManifest",
    "ScreenConfig",
    "load_manifest",
    "parse_size",
    "png_dimensions",
    "select_screens",
]
