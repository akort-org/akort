use std::collections::BTreeMap;

use akort_proto::v1;
use prost::Message as _;
use prost::encoding::{WireType, decode_key, decode_varint};
use sha2::{Digest as _, Sha256};

#[cfg(test)]
mod tests;

pub const MAX_BUNDLE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_BUNDLE_FILES: usize = 256;
pub const MAX_BUNDLE_PATH_BYTES: usize = 1_024;
pub const INLINE_ENTRY: &str = "inline.akd";

const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BundleError {
    #[error("design bundle has {actual} bytes, more than {max}")]
    TooLarge { actual: usize, max: usize },
    #[error("design bundle has more than {max} files")]
    TooManyFiles { max: usize },
    #[error("design bundle digest is {actual}, expected {expected}")]
    DigestMismatch { expected: String, actual: String },
    #[error("design bundle is malformed: {0}")]
    Malformed(String),
    #[error("design bundle has unexpected field {0}")]
    UnexpectedField(u32),
    #[error("design bundle repeats field {0}")]
    RepeatedField(u32),
    #[error("design bundle version {0} is not supported")]
    Version(u32),
    #[error("design bundle path {path:?} {reason}")]
    Path { path: String, reason: &'static str },
    #[error("design bundle files are not in strict path order at {0:?}")]
    Order(String),
    #[error("design bundle does not contain its entry {0:?}")]
    MissingEntry(String),
    #[error("design bundle entry {0:?} is not a named .akd, .akdesign or .fig file")]
    EntrySuffix(String),
    #[error("design bundle is not in its canonical encoding")]
    NotCanonical,
}

impl BundleError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::TooLarge { .. } | Self::TooManyFiles { .. } => "LIMIT_EXCEEDED",
            Self::DigestMismatch { .. } => "DIGEST_MISMATCH",
            _ => "INVALID_BUNDLE",
        }
    }
}

/// Exactly the files one design uses; valid by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesignBundle {
    entry: String,
    files: BTreeMap<String, Vec<u8>>,
}

impl DesignBundle {
    pub fn new(
        entry: impl Into<String>,
        files: BTreeMap<String, Vec<u8>>,
    ) -> Result<Self, BundleError> {
        let entry = entry.into();
        if files.len() > MAX_BUNDLE_FILES {
            return Err(BundleError::TooManyFiles {
                max: MAX_BUNDLE_FILES,
            });
        }
        check_size(files.values().map(Vec::len).sum())?;
        for path in files.keys() {
            check_path(path)?;
        }
        check_entry(&entry, files.contains_key(&entry))?;
        let bundle = Self { entry, files };
        check_size(bundle.message().encoded_len())?;
        Ok(bundle)
    }

    /// A single source without a file of its own.
    pub fn inline(source: &str) -> Result<Self, BundleError> {
        let files = BTreeMap::from([(INLINE_ENTRY.to_owned(), source.as_bytes().to_vec())]);
        Self::new(INLINE_ENTRY, files)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, BundleError> {
        check_size(bytes.len())?;
        check_top_level(bytes)?;
        let message = v1::DesignBundle::decode(bytes).map_err(malformed)?;
        check_message(&message)?;
        if message.encode_to_vec() != bytes {
            return Err(BundleError::NotCanonical);
        }
        Ok(Self {
            entry: message.entry,
            files: message
                .files
                .into_iter()
                .map(|file| (file.path, file.data))
                .collect(),
        })
    }

    /// Checks the digest before it looks at the content.
    pub fn decode_expecting(bytes: &[u8], sha256: &str) -> Result<Self, BundleError> {
        let actual = sha256_hex(bytes);
        if actual != sha256 {
            return Err(BundleError::DigestMismatch {
                expected: sha256.to_owned(),
                actual,
            });
        }
        Self::decode(bytes)
    }

    pub fn encode(&self) -> Vec<u8> {
        self.message().encode_to_vec()
    }

    /// Lowercase hex SHA-256 of [`Self::encode`].
    pub fn digest(&self) -> String {
        sha256_hex(&self.encode())
    }

    pub fn entry(&self) -> &str {
        &self.entry
    }

    pub fn files(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.files
    }

    fn message(&self) -> v1::DesignBundle {
        v1::DesignBundle {
            version: VERSION,
            entry: self.entry.clone(),
            files: self
                .files
                .iter()
                .map(|(path, data)| v1::DesignBundleFile {
                    path: path.clone(),
                    data: data.clone(),
                })
                .collect(),
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn malformed(error: prost::DecodeError) -> BundleError {
    BundleError::Malformed(error.to_string())
}

fn check_size(actual: usize) -> Result<(), BundleError> {
    if actual > MAX_BUNDLE_BYTES {
        return Err(BundleError::TooLarge {
            actual,
            max: MAX_BUNDLE_BYTES,
        });
    }
    Ok(())
}

/// Counts the fields without allocating, so that prost never builds an oversized list.
fn check_top_level(mut bytes: &[u8]) -> Result<(), BundleError> {
    let (mut versions, mut entries, mut files) = (0_usize, 0_usize, 0_usize);
    while !bytes.is_empty() {
        let (field, wire) = decode_key(&mut bytes).map_err(malformed)?;
        let expected = match field {
            1 => WireType::Varint,
            2 | 3 => WireType::LengthDelimited,
            _ => return Err(BundleError::UnexpectedField(field)),
        };
        if wire != expected {
            return Err(BundleError::Malformed(format!(
                "field {field} has wire type {wire:?}"
            )));
        }
        let value = decode_varint(&mut bytes).map_err(malformed)?;
        if expected == WireType::LengthDelimited {
            bytes = usize::try_from(value)
                .ok()
                .and_then(|length| bytes.get(length..))
                .ok_or_else(|| BundleError::Malformed(format!("field {field} is cut off")))?;
        }
        match field {
            1 => versions += 1,
            2 => entries += 1,
            _ => files += 1,
        }
        if versions > 1 || entries > 1 {
            return Err(BundleError::RepeatedField(field));
        }
        if files > MAX_BUNDLE_FILES {
            return Err(BundleError::TooManyFiles {
                max: MAX_BUNDLE_FILES,
            });
        }
    }
    Ok(())
}

fn check_message(message: &v1::DesignBundle) -> Result<(), BundleError> {
    if message.version != VERSION {
        return Err(BundleError::Version(message.version));
    }
    let mut last = None;
    for file in &message.files {
        check_path(&file.path)?;
        if last.is_some_and(|last| last >= &file.path) {
            return Err(BundleError::Order(file.path.clone()));
        }
        last = Some(&file.path);
    }
    let is_present = message.files.iter().any(|file| file.path == message.entry);
    check_entry(&message.entry, is_present)
}

fn check_path(path: &str) -> Result<(), BundleError> {
    let reason = if path.is_empty() || path.len() > MAX_BUNDLE_PATH_BYTES {
        "must have 1 to 1024 bytes"
    } else if path.contains(['\0', '\\', ':']) {
        "contains NUL, a backslash or a colon"
    } else if path
        .split('/')
        .any(|segment| matches!(segment, "" | "." | ".."))
    {
        "must be relative, without empty, `.` or `..` segments"
    } else {
        return Ok(());
    };
    Err(BundleError::Path {
        path: path.to_owned(),
        reason,
    })
}

fn check_entry(entry: &str, is_present: bool) -> Result<(), BundleError> {
    check_path(entry)?;
    if akort_proto::design_path_stem(entry).is_none() {
        return Err(BundleError::EntrySuffix(entry.to_owned()));
    }
    if !is_present {
        return Err(BundleError::MissingEntry(entry.to_owned()));
    }
    Ok(())
}
