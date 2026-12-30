use akort_design::linker::LoadedManifest;
use akort_design::{DesignEngineConfig, DesignLimits};

use crate::error::DesignHostError;

const MAX_PEAK_REQUEST_BYTES: usize = 256 * 1024 * 1024;
const MAX_RENDER_PIXELS: u64 = 8_388_608;

/// The engine settings every capture, stage and service uses.
pub fn engine_config() -> DesignEngineConfig {
    DesignEngineConfig {
        limits: DesignLimits {
            max_peak_request_bytes: MAX_PEAK_REQUEST_BYTES,
            max_render_pixels: MAX_RENDER_PIXELS,
            ..DesignLimits::default()
        },
        allow_manifest_limits: false,
        ..DesignEngineConfig::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveLimits {
    pub limits: DesignLimits,
    /// The manifest asked for more than is allowed; report it as `ManifestLimitsIgnored`.
    pub manifest_ignored: bool,
}

/// What the engine applies for `manifest`: tighter limits count, higher ones do not.
pub fn effective_limits(
    manifest: Option<&LoadedManifest>,
) -> Result<EffectiveLimits, DesignHostError> {
    let caller = engine_config().limits;
    let wanted = match manifest {
        Some(manifest) => manifest.validated_limits()?,
        None => None,
    };
    let limits = DesignLimits::resolve_with_manifest(&caller, false, wanted.as_ref());
    let raised = DesignLimits::resolve_with_manifest(&caller, true, wanted.as_ref());
    Ok(EffectiveLimits {
        limits,
        manifest_ignored: limits != raised,
    })
}

#[cfg(test)]
mod tests {
    use akort_design::linker::parse_manifest_toml;

    use super::*;

    fn with_nodes(max_nodes: usize) -> EffectiveLimits {
        let raw = format!("name = \"p\"\n\n[limits]\nmax_nodes = {max_nodes}\n");
        effective_limits(Some(&parse_manifest_toml(&raw).unwrap())).unwrap()
    }

    #[test]
    fn a_manifest_may_tighten_limits_but_not_raise_them() {
        let default = engine_config().limits;
        let tighter = with_nodes(10);
        assert_eq!(tighter.limits.max_nodes, 10);
        assert!(!tighter.manifest_ignored);

        let higher = with_nodes(default.max_nodes + 1);
        assert_eq!(higher.limits.max_nodes, default.max_nodes);
        assert!(higher.manifest_ignored);

        assert_eq!(effective_limits(None).unwrap().limits, default);
    }
}
