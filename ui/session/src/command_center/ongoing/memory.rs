//! The single Ongoing memory line: limited projects and the shared pool.

use crate::session::DesktopSession;

/// One memory summary line for the Ongoing section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryLine {
    pub text: String,
    /// True when the latest refresh failed and `text` comes from the previous reading.
    pub stale: bool,
    /// True when the host does not support memory limits and `text` is its reason.
    pub unavailable: bool,
}

impl MemoryLine {
    pub fn display_text(&self) -> String {
        if self.stale {
            format!("{} · outdated", self.text)
        } else {
            self.text.clone()
        }
    }
}

const BYTES_PER_GIB: u128 = 1 << 30;
const HALF_TENTH_GIB: u128 = BYTES_PER_GIB / 2;

fn bytes_to_tenths_gb(bytes: u64) -> u64 {
    ((u128::from(bytes) * 10 + HALF_TENTH_GIB) / BYTES_PER_GIB) as u64
}

/// Formats usage in GiB with one decimal place, such as `19.2` or `11.0`.
pub fn format_bytes_used_gb(bytes: u64) -> String {
    let tenths = bytes_to_tenths_gb(bytes);
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// Formats a limit in GiB, omitting `.0` for whole numbers, such as `26` or `28.1`.
pub fn format_bytes_limit_gb(bytes: u64) -> String {
    let tenths = bytes_to_tenths_gb(bytes);
    if tenths.is_multiple_of(10) {
        format!("{}", tenths / 10)
    } else {
        format!("{}.{}", tenths / 10, tenths % 10)
    }
}

/// Builds the Ongoing memory line, or `None` when no project has a limit or no reading exists yet.
pub fn memory_line(session: &DesktopSession) -> Option<MemoryLine> {
    memory_line_for(session, None)
}

/// Builds the Ongoing memory line; with `project`, shows it only when that project has a limit.
pub fn memory_line_for(session: &DesktopSession, project: Option<&str>) -> Option<MemoryLine> {
    let project_has_stored_limit = |id: &str| {
        session
            .snapshot
            .projects
            .get(id)
            .and_then(|p| p.settings.as_ref())
            .is_some_and(|s| s.memory_max_mib > 0)
    };
    let any_stored_limit = match project {
        Some(project_id) => project_has_stored_limit(project_id),
        None => session
            .snapshot
            .projects
            .values()
            .any(|p| p.settings.as_ref().is_some_and(|s| s.memory_max_mib > 0)),
    };
    let usage = session.resource_usage();
    let resp = usage.response.as_ref()?;
    let stale = usage.stale_error.is_some();

    if let Some(reason) = resp
        .unavailable_reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return any_stored_limit.then(|| MemoryLine {
            text: reason.to_owned(),
            stale,
            unavailable: true,
        });
    }

    let mut limited: Vec<(String, &str, u64, u64)> = Vec::new();
    let mut others_used: u64 = 0;
    for row in &resp.rows {
        if let Some(max_bytes) = row.max_bytes.filter(|&m| m > 0) {
            limited.push((
                session.project_name(&row.project_id),
                row.project_id.as_str(),
                row.used_bytes,
                max_bytes,
            ));
        } else {
            others_used = others_used.saturating_add(row.used_bytes);
        }
    }

    if let Some(project_id) = project {
        let project_is_limited =
            any_stored_limit || limited.iter().any(|(_, id, _, _)| *id == project_id);
        if !project_is_limited {
            return None;
        }
    } else if !any_stored_limit && limited.is_empty() {
        return None;
    }

    limited.sort_by(|a, b| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.1.cmp(b.1))
    });

    let mut parts: Vec<String> = limited
        .into_iter()
        .map(|(name, _, used, max)| {
            format!(
                "{name} {} of {} GB",
                format_bytes_used_gb(used),
                format_bytes_limit_gb(max)
            )
        })
        .collect();
    if resp.shared_error.is_some() {
        parts.push("others unknown".to_owned());
    } else if resp.shared_max_bytes > 0 {
        parts.push(format!(
            "others {} of {} GB",
            format_bytes_used_gb(others_used),
            format_bytes_limit_gb(resp.shared_max_bytes)
        ));
    }
    if parts.is_empty() {
        return None;
    }

    Some(MemoryLine {
        text: parts.join(" · "),
        stale,
        unavailable: false,
    })
}
