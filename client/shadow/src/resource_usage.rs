//! Demo memory usage for `ShadowBackend::get_resource_usage`.

use super::{Shared, atlas};
use crate::{ClientError, v1};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

impl Shared {
    pub(crate) fn get_resource_usage(
        &self,
        _request: v1::GetResourceUsageRequest,
    ) -> Result<v1::GetResourceUsageResponse, ClientError> {
        Ok(v1::GetResourceUsageResponse {
            unavailable_reason: None,
            pool_bytes: 54 * GIB,
            shared_max_bytes: 28 * GIB,
            rows: vec![
                v1::ProjectMemory {
                    project_id: atlas::PROJECT_ATLAS.to_owned(),
                    used_bytes: 19_200 * MIB,
                    max_bytes: Some(26 * GIB),
                    high_bytes: None,
                    state: Some(v1::LimitState::Applied as i32),
                    detail: String::new(),
                },
                v1::ProjectMemory {
                    project_id: atlas::PROJECT_BEACON.to_owned(),
                    used_bytes: 6_144 * MIB,
                    max_bytes: Some(12 * GIB),
                    high_bytes: Some(10 * GIB),
                    state: Some(v1::LimitState::Capped as i32),
                    detail: "Limited to 12 GB. Protected from other projects once its running agents have stopped."
                        .to_owned(),
                },
            ],
            shared_error: None,
        })
    }
}
