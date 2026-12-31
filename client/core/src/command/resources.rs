use super::Command;
use crate::ClientError;

impl Command {
    pub fn with_memory_limits(
        self,
        max_mib: Option<u32>,
        high_mib: Option<u32>,
    ) -> Result<Self, ClientError> {
        let Self::UpdateProject(mut req) = self else {
            return Err(ClientError::InvalidArgument(
                "with_memory_limits is only valid on UpdateProject".into(),
            ));
        };
        if let Some(max) = max_mib {
            akort_proto::validate_memory_limits(max, high_mib.unwrap_or(0))?;
        }
        req.memory_max_mib = max_mib;
        req.memory_high_mib = high_mib;
        Ok(Self::UpdateProject(req))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1;

    fn update_cmd() -> Command {
        Command::update_project(None, None, None, false, None, None, false, Vec::new())
            .expect("update_project")
    }

    #[test]
    fn with_memory_limits_rejects_non_update_project() {
        let upsert = Command::upsert_project(None, "Atlas", None, v1::ProjectSettings::default())
            .expect("upsert_project");
        assert!(matches!(
            upsert.with_memory_limits(Some(2048), None),
            Err(ClientError::InvalidArgument(_))
        ));
    }

    #[test]
    fn with_memory_limits_sets_valid_and_refuses_invalid() {
        let Command::UpdateProject(req) = update_cmd()
            .with_memory_limits(Some(4096), Some(3072))
            .expect("valid")
        else {
            panic!("expected UpdateProject");
        };
        assert_eq!(
            (req.memory_max_mib, req.memory_high_mib),
            (Some(4096), Some(3072))
        );

        let Command::UpdateProject(cleared) = update_cmd()
            .with_memory_limits(Some(0), None)
            .expect("clear max")
        else {
            panic!("expected UpdateProject");
        };
        assert_eq!(
            (cleared.memory_max_mib, cleared.memory_high_mib),
            (Some(0), None)
        );

        assert!(update_cmd().with_memory_limits(None, Some(2048)).is_ok());
        assert!(update_cmd().with_memory_limits(None, Some(0)).is_ok());
        assert!(update_cmd().with_memory_limits(Some(0), Some(0)).is_ok());
        assert!(matches!(
            update_cmd().with_memory_limits(Some(1023), None),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            update_cmd().with_memory_limits(Some(2048), Some(2049)),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            update_cmd().with_memory_limits(Some(0), Some(1024)),
            Err(ClientError::InvalidArgument(_))
        ));
    }
}
