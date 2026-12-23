//! Cooldown countdown text and the one-second ticker that repaints it.

use super::*;

#[derive(Debug, Clone, Default)]
pub(super) struct CooldownTickerState {
    in_flight: bool,
    last_tick: Option<Instant>,
}

pub const COOLDOWN_TICK_INTERVAL: Duration = Duration::from_secs(1);

pub fn should_advance_cooldown_tick(last_tick: Option<Instant>, now: Instant) -> bool {
    last_tick.is_none_or(|t| now.saturating_duration_since(t) >= COOLDOWN_TICK_INTERVAL)
}

pub fn rows_have_active_countdown(rows: &[UnifiedAccountRow]) -> bool {
    rows.iter()
        .any(|row| row.in_cooldown && row.cooldown_remaining_secs.is_some_and(|secs| secs > 0))
}

pub fn cooldown_remaining_secs(resets_at_secs: Option<i64>, now_unix_secs: i64) -> Option<u64> {
    resets_at_secs.map(|reset| reset.saturating_sub(now_unix_secs).max(0) as u64)
}

pub fn format_cooldown_countdown(remaining_secs: u64) -> String {
    if remaining_secs == 0 {
        return "Ready".to_owned();
    }
    let hours = remaining_secs / 3600;
    let mins = (remaining_secs % 3600) / 60;
    let secs = remaining_secs % 60;
    if hours > 0 {
        format!("{hours}h {mins:02}m {secs:02}s")
    } else if mins > 0 {
        format!("{mins}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

pub fn ensure_cooldown_ticker(has_active_countdown: bool, cx: &mut Context<DesktopSession>) {
    if !has_active_countdown {
        return;
    }
    let session_id = cx.entity_id();
    let now = cx.background_executor().now();
    let delay = {
        let mut st = ui_state().lock();
        let ticker = st.cooldown_tickers.entry(session_id).or_default();
        if ticker.in_flight {
            return;
        }
        let remaining = if should_advance_cooldown_tick(ticker.last_tick, now) {
            COOLDOWN_TICK_INTERVAL
        } else {
            ticker.last_tick.map_or(Duration::ZERO, |last| {
                COOLDOWN_TICK_INTERVAL.saturating_sub(now.saturating_duration_since(last))
            })
        };
        ticker.in_flight = true;
        remaining
    };
    cx.spawn(async move |this, cx| {
        cx.background_executor().timer(delay).await;
        {
            let mut st = ui_state().lock();
            let now = cx.background_executor().now();
            if let Some(ticker) = st.cooldown_tickers.get_mut(&session_id) {
                ticker.in_flight = false;
                ticker.last_tick = Some(now);
            }
        }
        if this.update(cx, |_, cx| cx.notify()).is_err() {
            ui_state().lock().cooldown_tickers.remove(&session_id);
        }
    })
    .detach();
}

pub fn reset_cooldown_ticker_for_test(session_id: EntityId) {
    ui_state().lock().cooldown_tickers.remove(&session_id);
}
