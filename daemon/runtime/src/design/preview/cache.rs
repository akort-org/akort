// SPDX-License-Identifier: AGPL-3.0-only
use std::sync::Arc;

use akort_design::engine::COMPILER_VERSION;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use super::report::Report;
use super::source::RenderOptions;
use super::work::StoredBlob;

/// A finished render, without anything that belongs to one scope or request.
#[derive(Debug)]
pub(super) struct Drawing {
    pub(super) png: StoredBlob,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) report: Report,
}

/// Least recently used first.
pub(super) struct RenderCache {
    capacity: usize,
    entries: Mutex<Vec<(String, Arc<Drawing>)>>,
}

impl RenderCache {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Mutex::default(),
        }
    }

    pub(super) fn get(&self, key: &str) -> Option<Arc<Drawing>> {
        let mut entries = self.entries.lock();
        let position = entries.iter().position(|(held, _)| held == key)?;
        let entry = entries.remove(position);
        let drawing = Arc::clone(&entry.1);
        entries.push(entry);
        Some(drawing)
    }

    pub(super) fn put(&self, key: String, drawing: Arc<Drawing>) {
        if self.capacity == 0 {
            return;
        }
        let mut entries = self.entries.lock();
        entries.retain(|(held, _)| *held != key);
        if entries.len() >= self.capacity {
            entries.remove(0);
        }
        entries.push((key, drawing));
    }
}

pub(super) fn render_key(
    bundle_sha256: &str,
    options: &RenderOptions,
    font_fingerprint: Option<&str>,
) -> String {
    digest_fields(&[
        bundle_sha256.as_bytes(),
        options.node.as_deref().unwrap_or_default().as_bytes(),
        &options.scale.to_bits().to_le_bytes(),
        &options.max_edge.to_le_bytes(),
        font_fingerprint.unwrap_or_default().as_bytes(),
        COMPILER_VERSION.as_bytes(),
    ])
}

/// Lowercase hex SHA-256 over the fields, each with its length in front.
pub(super) fn digest_fields(fields: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for field in fields {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field);
    }
    hex::encode(hasher.finalize())
}
