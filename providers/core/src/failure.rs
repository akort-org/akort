use akort_daemon_kernel::session::{ProviderSignal, QuotaWindowKind};

/// What a provider's error said, read by each adapter from its own wire shape.
#[doc(hidden)]
pub struct Failure<'a> {
    pub source: &'static str,
    pub status: Option<u16>,
    /// The provider's own error type or status name, such as `RESOURCE_EXHAUSTED`.
    pub tag: &'a str,
    pub message: &'a str,
    pub retry_after_ms: Option<u64>,
}

/// A wait shorter than this is a cooldown, never a quota window.
const MACRO_MIN_WAIT_MS: u64 = 5 * 60_000;
const FIVE_HOURS_MS: u64 = 5 * 3_600_000;

/// The one classification of a provider failure into [`ProviderSignal`]; `None` when it is not provider evidence, such as a 400.
#[doc(hidden)]
pub fn provider_signal(
    failure: &Failure<'_>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<ProviderSignal> {
    let text = format!("{} {}", failure.tag, failure.message).to_ascii_lowercase();
    let mentions = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    let status = failure.status;
    let server_status = status.filter(|status| (500..600).contains(status));
    let reason = match (failure.tag, status) {
        ("", Some(status)) => status.to_string(),
        ("", None) => "error".to_owned(),
        (tag, _) => tag.to_owned(),
    };
    let mut signal = ProviderSignal {
        reason_code: format!("{}:{reason}", failure.source),
        ..ProviderSignal::default()
    };
    let forbidden = status == Some(403);
    if status == Some(401)
        || !forbidden
            && mentions(&[
                "unauthenticated",
                "unauthorized",
                "invalid api key",
                "invalid_api_key",
                "autherror",
            ])
    {
        signal.http_status = Some(status.unwrap_or(401));
        signal.credential_rejected = true;
    } else if mentions(&[
        "model_not_found",
        "modelnotfound",
        "model not found",
        "unknown model",
    ]) {
        signal.http_status = status;
        signal.unknown_model = true;
    } else if forbidden
        || mentions(&["permission_denied"])
            && !matches!(status, Some(429))
            && server_status.is_none()
    {
        // Refuses this request, not the login: fatal for the turn, and the account stays usable.
        signal.http_status = Some(403);
    } else if status == Some(429)
        || mentions(&[
            "resource_exhausted",
            "rate limit",
            "rate_limit",
            "ratelimit",
            "too many requests",
            "quota",
            "usage limit",
        ])
    {
        signal.http_status = Some(429);
        signal.retry_after_ms = failure.retry_after_ms;
        let quota = mentions(&["quota", "usage limit", "insufficient_quota"]);
        match failure.retry_after_ms {
            Some(wait) if quota && wait > MACRO_MIN_WAIT_MS => {
                let wait_i64 = i64::try_from(wait).unwrap_or(i64::MAX);
                signal.resets_at = now.checked_add_signed(chrono::Duration::milliseconds(wait_i64));
                signal.quota_window = Some(match wait <= FIVE_HOURS_MS {
                    true => QuotaWindowKind::FiveHour,
                    false => QuotaWindowKind::Weekly,
                });
            }
            _ => signal.quota_window = Some(QuotaWindowKind::Burst),
        }
    } else if server_status.is_some()
        || mentions(&[
            "overloaded",
            "unavailable",
            "internal server error",
            "bad gateway",
        ])
    {
        signal.http_status = Some(server_status.unwrap_or(503));
    } else if status.is_none()
        && mentions(&[
            "econnrefused",
            "econnreset",
            "etimedout",
            "enotfound",
            "eai_again",
            "fetch failed",
            "socket hang up",
            "connection refused",
            "connection reset",
            "network",
            "timed out",
        ])
    {
        signal.network_failure = true;
    } else {
        return None;
    }
    Some(signal)
}

/// The wait a message names after "in" or "after", such as "retry in 2 hours 5 minutes" or "after 1.5s", in milliseconds.
#[doc(hidden)]
pub fn wait_ms(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let mut words = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
        .map(|word| word.trim_end_matches('.'))
        .filter(|word| !word.is_empty())
        .skip_while(|word| !matches!(*word, "in" | "after"))
        .skip(1)
        .peekable();
    let mut total: Option<f64> = None;
    while let Some(word) = words.next() {
        let digits = word
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(word.len());
        let Ok(count) = word[..digits].parse::<f64>() else {
            continue;
        };
        let attached = digits < word.len();
        let unit = match attached {
            true => &word[digits..],
            false => words.peek().copied().unwrap_or_default(),
        };
        let unit_ms = match unit {
            "d" | "day" | "days" => 86_400_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
            "ms" | "millisecond" | "milliseconds" => 1.0,
            _ => continue,
        };
        if !attached {
            words.next();
        }
        total = Some(total.unwrap_or(0.0) + count * unit_ms);
    }
    total.map(|ms| ms.round() as u64)
}

#[cfg(test)]
#[path = "failure_tests.rs"]
mod tests;
