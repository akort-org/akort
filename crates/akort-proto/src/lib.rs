//! Generated `akort.v1` wire contracts plus checked ID, time and enum conversions.

pub mod v1 {
    tonic::include_proto!("akort.v1");
}

use chrono::{DateTime, Utc};
use prost_types::Timestamp;
use uuid::Uuid;

/// Encoded `google.protobuf.FileDescriptorSet` covering every `akort/v1` file.
pub const FILE_DESCRIPTOR_SET: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/akort_v1_descriptor.bin"));

pub const PACKAGE: &str = "akort.v1";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConversionError {
    #[error("{field} is required")]
    Missing { field: &'static str },
    #[error("{field} has unknown enum value {value}")]
    UnknownEnum { field: &'static str, value: i32 },
    #[error("{field} is not a UUIDv7: {reason}")]
    InvalidRequestId { field: &'static str, reason: String },
    #[error("{field} is not a representable timestamp")]
    InvalidTimestamp { field: &'static str },
    #[error("{field} value {value} is below minimum {min}")]
    BelowMinimum {
        field: &'static str,
        value: u64,
        min: u64,
    },
    #[error("{field} value {value} exceeds maximum {max}")]
    AboveMaximum {
        field: &'static str,
        value: u64,
        max: u64,
    },
    #[error("{field} is invalid: {reason}")]
    Invalid {
        field: &'static str,
        reason: &'static str,
    },
}

/// Validates a Local /v1 configuration supplied by the operator.
pub fn validate_local_v1_config(config: &v1::LocalV1ProviderConfig) -> Result<(), &'static str> {
    let address = config
        .endpoint
        .strip_prefix("http://")
        .and_then(|address| address.parse::<std::net::SocketAddr>().ok())
        .filter(|address| address.ip().is_loopback() && address.port() != 0);
    if address.is_none() {
        return Err("Use an HTTP loopback IP address with an explicit port and no path.");
    }
    if config.model.is_empty()
        || config.model.len() > 128
        || config
            .model
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("Enter a model ID up to 128 bytes without whitespace.");
    }
    Ok(())
}
mod limits;
pub use limits::*;

pub const MIN_OUTAGE_FAILOVER_SECS: u64 = 45;
pub const MAX_OUTAGE_FAILOVER_SECS: u64 = 86_400;

pub fn validate_outage_failover_secs(secs: Option<u64>) -> Result<(), ConversionError> {
    if let Some(value) = secs {
        if value < MIN_OUTAGE_FAILOVER_SECS {
            return Err(ConversionError::BelowMinimum {
                field: "on_provider_outage_after_secs",
                value,
                min: MIN_OUTAGE_FAILOVER_SECS,
            });
        }
        if value > MAX_OUTAGE_FAILOVER_SECS {
            return Err(ConversionError::AboveMaximum {
                field: "on_provider_outage_after_secs",
                value,
                max: MAX_OUTAGE_FAILOVER_SECS,
            });
        }
    }
    Ok(())
}

/// Converts a presence-tracked closed enum field, rejecting absent or unknown values instead of defaulting.
pub fn require_enum<E>(field: &'static str, value: Option<i32>) -> Result<E, ConversionError>
where
    E: TryFrom<i32>,
{
    let raw = value.ok_or(ConversionError::Missing { field })?;
    E::try_from(raw).map_err(|_| ConversionError::UnknownEnum { field, value: raw })
}

/// Like [`require_enum`] for fields where absence is meaningful (for example an untriaged disposition).
pub fn optional_enum<E>(
    field: &'static str,
    value: Option<i32>,
) -> Result<Option<E>, ConversionError>
where
    E: TryFrom<i32>,
{
    value.map(|raw| require_enum(field, Some(raw))).transpose()
}

pub fn require_id<'a>(field: &'static str, value: &'a str) -> Result<&'a str, ConversionError> {
    if value.is_empty() {
        Err(ConversionError::Missing { field })
    } else {
        Ok(value)
    }
}

/// Parses a `client_request_id`, accepting only UUIDv7.
pub fn parse_request_id(field: &'static str, value: &str) -> Result<Uuid, ConversionError> {
    let id = Uuid::parse_str(require_id(field, value)?).map_err(|error| {
        ConversionError::InvalidRequestId {
            field,
            reason: error.to_string(),
        }
    })?;
    match id.get_version_num() {
        7 => Ok(id),
        other => Err(ConversionError::InvalidRequestId {
            field,
            reason: format!("version {other}"),
        }),
    }
}

pub fn new_request_id() -> String {
    Uuid::now_v7().to_string()
}

const NANOS_PER_SECOND: u32 = 1_000_000_000;

pub fn timestamp_to_utc(
    field: &'static str,
    value: &Timestamp,
) -> Result<DateTime<Utc>, ConversionError> {
    let nanos = u32::try_from(value.nanos)
        .ok()
        .filter(|nanos| *nanos < NANOS_PER_SECOND)
        .ok_or(ConversionError::InvalidTimestamp { field })?;
    DateTime::from_timestamp(value.seconds, nanos)
        .ok_or(ConversionError::InvalidTimestamp { field })
}

pub fn require_timestamp(
    field: &'static str,
    value: Option<&Timestamp>,
) -> Result<DateTime<Utc>, ConversionError> {
    timestamp_to_utc(field, value.ok_or(ConversionError::Missing { field })?)
}

/// Folds a chrono leap-second representation into the last nanosecond, since Timestamp forbids nanos >= 1e9.
pub fn utc_to_timestamp(value: DateTime<Utc>) -> Timestamp {
    let nanos = value.timestamp_subsec_nanos().min(NANOS_PER_SECOND - 1);
    Timestamp {
        seconds: value.timestamp(),
        nanos: nanos as i32,
    }
}
