use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;

use crate::v1::event::Change;
use crate::{ClientError, v1};

use super::{Committed, Shared, check_revision, issue, world};

const MAX_CRON_SEARCH_YEARS: i16 = 8;
const MAX_FIXED_TIME_SEARCH_DAYS: usize = 14;
const MAX_INTERVAL_MS: u64 = (i64::MAX as u64) / 2;

fn is_once_trigger(trigger: Option<&v1::ScheduledTaskTrigger>) -> bool {
    matches!(
        trigger.and_then(|t| t.kind.as_ref()),
        Some(v1::scheduled_task_trigger::Kind::Once(_))
    )
}

#[derive(Debug, Clone, Copy)]
struct CronField {
    mask: u64,
    is_wildcard: bool,
}

#[derive(Debug, Clone, Copy)]
struct CronSchedule {
    minutes: CronField,
    hours: CronField,
    doms: CronField,
    months: CronField,
    dows: CronField,
}

impl CronSchedule {
    fn parse(expression: &str) -> Result<Self, super::Rejection> {
        if expression.len() > akort_proto::MAX_SCHEDULE_CRON_BYTES
            || expression
                .bytes()
                .any(|b| !b.is_ascii() || b == b'\n' || b == b'\r' || b == 0)
        {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        let fields: Vec<&str> = expression.split_ascii_whitespace().collect();
        if fields.len() != 5 {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        Ok(Self {
            minutes: parse_cron_field(fields[0], 0, 59, false)?,
            hours: parse_cron_field(fields[1], 0, 23, false)?,
            doms: parse_cron_field(fields[2], 1, 31, false)?,
            months: parse_cron_field(fields[3], 1, 12, false)?,
            dows: parse_cron_field(fields[4], 0, 7, true)?,
        })
    }

    fn matches_day(&self, date: Date) -> bool {
        let dom_match = (self.doms.mask & (1u64 << date.day() as u8)) != 0;
        let dow = date.weekday().to_sunday_zero_offset() as u8;
        let dow_match = (self.dows.mask & (1u64 << dow)) != 0;
        if !self.doms.is_wildcard && !self.dows.is_wildcard {
            dom_match || dow_match
        } else {
            dom_match && dow_match
        }
    }
}

fn parse_u8_strict(raw: &str) -> Result<u8, super::Rejection> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    raw.parse::<u8>()
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))
}

fn parse_cron_field(
    raw: &str,
    min: u8,
    max: u8,
    wrap_seven_to_zero: bool,
) -> Result<CronField, super::Rejection> {
    if raw.is_empty() {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    let is_wildcard = raw.starts_with('*');
    let mut mask = 0u64;
    for part in raw.split(',') {
        if part.is_empty() {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        let (base, step, has_step) = match part.split_once('/') {
            Some((b, s)) => {
                let step = parse_u8_strict(s)?;
                if step == 0 {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                (b, step, true)
            }
            None => (part, 1, false),
        };
        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((a_str, b_str)) = base.split_once('-') {
            let a = parse_u8_strict(a_str)?;
            let b = parse_u8_strict(b_str)?;
            if a < min || a > max || b < min || b > max || a > b {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            (a, b)
        } else {
            if has_step {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            let val = parse_u8_strict(base)?;
            if val < min || val > max {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            (val, val)
        };
        let mut v = start;
        while v <= end {
            let bit = if wrap_seven_to_zero && v == 7 { 0 } else { v };
            mask |= 1u64 << bit;
            match v.checked_add(step) {
                Some(next) => v = next,
                None => break,
            }
        }
    }
    if mask == 0 {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    Ok(CronField { mask, is_wildcard })
}

fn next_set_bit(mask: u64, from: u8) -> Option<u8> {
    if from >= 64 {
        return None;
    }
    let shifted = mask >> from;
    if shifted == 0 {
        None
    } else {
        Some(from + shifted.trailing_zeros() as u8)
    }
}

fn parse_timezone(raw: &str) -> Result<TimeZone, super::Rejection> {
    if raw.len() > akort_proto::MAX_SCHEDULE_TIMEZONE_BYTES {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    if raw.is_empty() {
        return Ok(TimeZone::UTC);
    }
    if raw.eq_ignore_ascii_case("local") {
        return Ok(TimeZone::system());
    }
    TimeZone::get(raw).map_err(|_| issue(v1::IssueCode::InvalidArgument))
}

fn parse_fixed_time_of_day(raw: &str) -> Result<(i8, i8), super::Rejection> {
    let bytes = raw.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    let hour = ((bytes[0] - b'0') * 10 + (bytes[1] - b'0')) as i8;
    let minute = ((bytes[3] - b'0') * 10 + (bytes[4] - b'0')) as i8;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    Ok((hour, minute))
}

fn parse_weekdays(weekdays: &[u32]) -> Result<[bool; 7], super::Rejection> {
    if weekdays.len() > akort_proto::MAX_SCHEDULE_WEEKDAYS {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    if weekdays.is_empty() {
        return Ok([true; 7]);
    }
    let mut allowed = [false; 7];
    for &day in weekdays {
        if day > 6 {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        allowed[day as usize] = true;
    }
    Ok(allowed)
}

fn canonicalize_trigger(trigger: &mut v1::ScheduledTaskTrigger) -> Result<(), super::Rejection> {
    if let Some(v1::scheduled_task_trigger::Kind::FixedTime(ft)) = trigger.kind.as_mut() {
        let _ = parse_weekdays(&ft.weekdays)?;
        ft.weekdays.sort_unstable();
        ft.weekdays.dedup();
    }
    Ok(())
}

fn consider_candidate(best: &mut Option<i64>, candidate_ms: i64, after_ms: i64) {
    if candidate_ms > after_ms && best.is_none_or(|cur| candidate_ms < cur) {
        *best = Some(candidate_ms);
    }
}

fn fixed_time_on_date(
    tz: &TimeZone,
    date: Date,
    hour: i8,
    minute: i8,
    allowed: &[bool; 7],
) -> Result<Option<i64>, super::Rejection> {
    let dow = date.weekday().to_sunday_zero_offset() as usize;
    if !allowed[dow] {
        return Ok(None);
    }
    let dt = DateTime::new(date.year(), date.month(), date.day(), hour, minute, 0, 0)
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    let ms = tz
        .to_ambiguous_zoned(dt)
        .compatible()
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?
        .timestamp()
        .as_millisecond();
    Ok(Some(ms))
}

fn next_fixed_time_utc_ms(
    ft: &v1::FixedTimeTrigger,
    after_ms: i64,
) -> Result<i64, super::Rejection> {
    let (hour, minute) = parse_fixed_time_of_day(&ft.time_of_day)?;
    let allowed = parse_weekdays(&ft.weekdays)?;
    let tz = parse_timezone(&ft.timezone)?;
    let start_zdt = Timestamp::from_millisecond(after_ms)
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?
        .to_zoned(tz.clone());
    let anchor = start_zdt.date();
    let tomorrow = anchor
        .tomorrow()
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;

    // Evaluate [D-1, D, D+1] in UTC order so gaps and midnight DST shifts never skip or reorder.
    let mut best = None;
    if let Ok(yesterday) = anchor.yesterday()
        && let Some(ms) = fixed_time_on_date(&tz, yesterday, hour, minute, &allowed)?
    {
        consider_candidate(&mut best, ms, after_ms);
    }
    for date in [anchor, tomorrow] {
        if let Some(ms) = fixed_time_on_date(&tz, date, hour, minute, &allowed)? {
            consider_candidate(&mut best, ms, after_ms);
        }
    }
    if let Some(ms) = best {
        return Ok(ms);
    }

    let mut date = tomorrow
        .tomorrow()
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    for _ in 0..MAX_FIXED_TIME_SEARCH_DAYS {
        if let Some(ms) = fixed_time_on_date(&tz, date, hour, minute, &allowed)? {
            consider_candidate(&mut best, ms, after_ms);
            if let Ok(next) = date.tomorrow()
                && let Some(next_ms) = fixed_time_on_date(&tz, next, hour, minute, &allowed)?
            {
                consider_candidate(&mut best, next_ms, after_ms);
            }
            if let Some(ms) = best {
                return Ok(ms);
            }
        }
        date = date
            .tomorrow()
            .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    }
    Err(issue(v1::IssueCode::InvalidArgument))
}

fn resolve_local_candidates_ms(
    tz: &TimeZone,
    date: Date,
    hour: u8,
    minute: u8,
) -> Result<(i64, Option<i64>), super::Rejection> {
    let dt = DateTime::new(
        date.year(),
        date.month(),
        date.day(),
        hour as i8,
        minute as i8,
        0,
        0,
    )
    .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    let amb = tz.to_ambiguous_zoned(dt);
    let compat = amb
        .clone()
        .compatible()
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?
        .timestamp()
        .as_millisecond();
    let later = amb
        .later()
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?
        .timestamp()
        .as_millisecond();
    if later != compat {
        Ok((compat.min(later), Some(compat.max(later))))
    } else {
        Ok((compat, None))
    }
}

fn min_cron_candidate_on_date(
    sched: &CronSchedule,
    tz: &TimeZone,
    date: Date,
    after_ms: i64,
) -> Result<Option<i64>, super::Rejection> {
    let month = date.month() as u8;
    if (sched.months.mask & (1u64 << month)) == 0 || !sched.matches_day(date) {
        return Ok(None);
    }
    let mut best = None;
    let mut hour = 0u8;
    while let Some(h) = next_set_bit(sched.hours.mask, hour) {
        let mut minute = 0u8;
        while let Some(m) = next_set_bit(sched.minutes.mask, minute) {
            let (first, second) = resolve_local_candidates_ms(tz, date, h, m)?;
            consider_candidate(&mut best, first, after_ms);
            if let Some(alt) = second {
                consider_candidate(&mut best, alt, after_ms);
            }
            minute = m + 1;
        }
        hour = h + 1;
    }
    Ok(best)
}

fn next_cron_utc_ms(cron: &v1::CronTrigger, after_ms: i64) -> Result<i64, super::Rejection> {
    let sched = CronSchedule::parse(&cron.expression)?;
    let tz = parse_timezone(&cron.timezone)?;
    let start_zdt = Timestamp::from_millisecond(after_ms)
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?
        .to_zoned(tz.clone());
    let max_year = start_zdt
        .year()
        .checked_add(MAX_CRON_SEARCH_YEARS)
        .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
    let anchor = start_zdt.date();
    let tomorrow = anchor
        .tomorrow()
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;

    // Enumerate all matching local instants across [D-1, D, D+1] in UTC order for DST folds and gaps.
    let mut best = None;
    if let Ok(yesterday) = anchor.yesterday()
        && let Some(ms) = min_cron_candidate_on_date(&sched, &tz, yesterday, after_ms)?
    {
        consider_candidate(&mut best, ms, after_ms);
    }
    for date in [anchor, tomorrow] {
        if let Some(ms) = min_cron_candidate_on_date(&sched, &tz, date, after_ms)? {
            consider_candidate(&mut best, ms, after_ms);
        }
    }
    if let Some(ms) = best {
        return Ok(ms);
    }

    let mut date = tomorrow
        .tomorrow()
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    loop {
        if date.year() > max_year {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        let month = date.month() as u8;
        if (sched.months.mask & (1u64 << month)) == 0 {
            if let Some(next_month) = next_set_bit(sched.months.mask, month + 1) {
                date = Date::new(date.year(), next_month as i8, 1)
                    .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            } else {
                let first_month = next_set_bit(sched.months.mask, 1)
                    .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
                let next_year = date
                    .year()
                    .checked_add(1)
                    .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
                date = Date::new(next_year, first_month as i8, 1)
                    .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            }
            continue;
        }
        if !sched.matches_day(date) {
            date = date
                .tomorrow()
                .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            continue;
        }

        let mut found = min_cron_candidate_on_date(&sched, &tz, date, after_ms)?;
        if let Ok(next) = date.tomorrow()
            && let Some(next_ms) = min_cron_candidate_on_date(&sched, &tz, next, after_ms)?
        {
            consider_candidate(&mut found, next_ms, after_ms);
        }
        if let Some(ms) = found {
            return Ok(ms);
        }
        date = date
            .tomorrow()
            .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    }
}

fn validate_trigger(
    trigger: &v1::ScheduledTaskTrigger,
    now_ms: i64,
    require_future_once: bool,
) -> Result<(), super::Rejection> {
    let Some(kind) = trigger.kind.as_ref() else {
        return Err(issue(v1::IssueCode::InvalidArgument));
    };
    if crate::command::validate_scheduled_task_trigger(Some(trigger)).is_err() {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    match kind {
        v1::scheduled_task_trigger::Kind::Interval(iv) if iv.every_ms > MAX_INTERVAL_MS => {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        v1::scheduled_task_trigger::Kind::Once(once)
            if require_future_once && once.run_at_ms <= now_ms =>
        {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        v1::scheduled_task_trigger::Kind::FixedTime(ft) => {
            let _ = next_fixed_time_utc_ms(ft, now_ms)?;
        }
        v1::scheduled_task_trigger::Kind::Cron(cron) => {
            let _ = next_cron_utc_ms(cron, now_ms)?;
        }
        _ => {}
    }
    Ok(())
}

fn next_scheduled_run_ms(
    trigger: Option<&v1::ScheduledTaskTrigger>,
    now_ms: i64,
    enabled: bool,
) -> Option<i64> {
    if !enabled {
        return None;
    }
    match trigger?.kind.as_ref()? {
        v1::scheduled_task_trigger::Kind::Interval(interval) => {
            let delta = i64::try_from(interval.every_ms).unwrap_or(i64::MAX);
            Some(now_ms.saturating_add(delta))
        }
        v1::scheduled_task_trigger::Kind::Once(once) => {
            (once.run_at_ms > now_ms).then_some(once.run_at_ms)
        }
        v1::scheduled_task_trigger::Kind::FixedTime(ft) => next_fixed_time_utc_ms(ft, now_ms).ok(),
        v1::scheduled_task_trigger::Kind::Cron(cron) => next_cron_utc_ms(cron, now_ms).ok(),
    }
}

impl Shared {
    pub(crate) fn upsert_scheduled_task(
        &self,
        request: v1::UpsertScheduledTaskRequest,
    ) -> Result<v1::Receipt, ClientError> {
        let req = request.clone();
        self.command(
            "upsert_scheduled_task",
            &request,
            request.meta.as_ref(),
            |w, ctx| {
                let now_ms = w.now.timestamp_millis();
                if req.clear_max_iterations && req.max_iterations.is_some() {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                if req.max_iterations == Some(0) {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                if req.clear_bound_mission && req.bound_mission_id.is_some() {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }

                if let Some(raw_id) = req.scheduled_task_id.as_deref() {
                    let existing_id = raw_id.trim();
                    if existing_id.is_empty() {
                        return Err(issue(v1::IssueCode::InvalidArgument));
                    }
                    let Some(current) = w.scheduled_tasks.get(existing_id).cloned() else {
                        return Err(issue(v1::IssueCode::NotFound));
                    };
                    if ctx.expected_revision != 0 {
                        check_revision(ctx.expected_revision, current.revision)?;
                    }
                    if let Some(pid) = req
                        .project_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        && pid != current.project_id
                    {
                        return Err(issue(v1::IssueCode::InvalidArgument));
                    }
                    let mut task = current;
                    if req.clear_bound_mission {
                        task.bound_mission_id = None;
                    } else if let Some(bound) = req.bound_mission_id {
                        task.bound_mission_id = Some(bound);
                    }
                    if let Some(title) = req.title {
                        if title.trim().is_empty() {
                            return Err(issue(v1::IssueCode::InvalidArgument));
                        }
                        task.title = title;
                    }
                    if let Some(prompt) = req.prompt {
                        if prompt.trim().is_empty() {
                            return Err(issue(v1::IssueCode::InvalidArgument));
                        }
                        task.prompt = prompt;
                    }
                    let trigger_changed = req.trigger.is_some();
                    if let Some(mut trigger) = req.trigger {
                        canonicalize_trigger(&mut trigger)?;
                        validate_trigger(&trigger, now_ms, true)?;
                        // Replacing with a new future Once trigger rearms the one-shot counter.
                        if is_once_trigger(Some(&trigger)) {
                            task.run_count = 0;
                        }
                        task.trigger = Some(trigger);
                    }
                    let was_enabled = task.enabled;
                    if let Some(enabled) = req.enabled {
                        task.enabled = enabled;
                    }
                    let newly_enabled = !was_enabled && task.enabled;
                    if let Some(fresh_session) = req.fresh_session {
                        task.fresh_session = fresh_session;
                    }
                    if req.clear_max_iterations {
                        task.max_iterations = None;
                    } else if let Some(max_iterations) = req.max_iterations {
                        task.max_iterations = Some(max_iterations);
                    }
                    let hit_max = task
                        .max_iterations
                        .is_some_and(|max| max > 0 && task.run_count >= max);
                    if newly_enabled || req.enabled == Some(true) {
                        if hit_max {
                            return Err(issue(v1::IssueCode::InvalidArgument));
                        }
                        if is_once_trigger(task.trigger.as_ref())
                            && task.run_count >= 1
                            && !trigger_changed
                        {
                            return Err(issue(v1::IssueCode::InvalidArgument));
                        }
                    } else if task.enabled && hit_max {
                        task.enabled = false;
                        task.next_run_at_ms = None;
                    }
                    let Some(trigger) = task.trigger.as_ref() else {
                        return Err(issue(v1::IssueCode::InvalidArgument));
                    };
                    if newly_enabled {
                        validate_trigger(trigger, now_ms, true)?;
                    }
                    if !task.enabled {
                        task.next_run_at_ms = None;
                    } else if trigger_changed || newly_enabled || task.next_run_at_ms.is_none() {
                        task.next_run_at_ms = next_scheduled_run_ms(Some(trigger), now_ms, true);
                    }
                    task.revision += 1;
                    task.updated_at_ms = now_ms;
                    task.client_request_id = ctx.request_id.clone();
                    let id = task.id.clone();
                    let rev = task.revision;
                    w.scheduled_tasks.insert(id.clone(), task.clone());
                    w.emit(Change::ScheduledTask(task));
                    return Ok(Committed::completed(w.r("scheduled_tasks", &id, rev)));
                }

                let Some(title) = req.title.filter(|t| !t.trim().is_empty()) else {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                };
                let Some(prompt) = req.prompt.filter(|p| !p.trim().is_empty()) else {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                };
                let Some(mut trigger) = req.trigger else {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                };
                canonicalize_trigger(&mut trigger)?;
                // Reject past one-shot timestamps on create even when `enabled` is false.
                validate_trigger(&trigger, now_ms, true)?;
                let id = w.next_id("sched");
                let enabled = req.enabled.unwrap_or(true);
                let next_run_at_ms = next_scheduled_run_ms(Some(&trigger), now_ms, enabled);
                let project_id = req
                    .project_id
                    .or_else(|| ctx.target.project_id.clone())
                    .unwrap_or_default();
                let task = v1::ScheduledTask {
                    id: id.clone(),
                    project_id,
                    bound_mission_id: if req.clear_bound_mission {
                        None
                    } else {
                        req.bound_mission_id
                    },
                    title,
                    prompt,
                    trigger: Some(trigger),
                    enabled,
                    fresh_session: req.fresh_session.unwrap_or(false),
                    max_iterations: if req.clear_max_iterations {
                        None
                    } else {
                        req.max_iterations
                    },
                    run_count: 0,
                    next_run_at_ms,
                    last_run_at_ms: None,
                    last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
                    last_run_mission_id: None,
                    last_error: None,
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    client_request_id: ctx.request_id.clone(),
                    revision: 1,
                };
                w.scheduled_tasks.insert(id.clone(), task.clone());
                w.emit(Change::ScheduledTask(task));
                Ok(Committed::completed(w.r("scheduled_tasks", &id, 1)))
            },
        )
    }

    pub(crate) fn list_scheduled_tasks(
        &self,
        request: v1::ListScheduledTasksRequest,
    ) -> Result<v1::ListScheduledTasksResponse, ClientError> {
        let w = self.world.lock();
        let rows = w
            .scheduled_tasks
            .values()
            .filter(|task| {
                request
                    .project_id
                    .as_deref()
                    .is_none_or(|p| task.project_id == p)
                    && request
                        .scheduled_task_id
                        .as_deref()
                        .is_none_or(|id| task.id == id)
                    && (!request.enabled_only.unwrap_or(false) || task.enabled)
            })
            .map(|task| world::Row::new(task.id.clone(), task.id.clone(), task.clone()));
        let paged = w.page("scheduled_tasks", request.window.as_ref(), rows.collect())?;
        Ok(v1::ListScheduledTasksResponse {
            rows: paged.rows,
            page: Some(paged.page),
            at: Some(paged.at),
        })
    }

    pub(crate) fn delete_scheduled_task(
        &self,
        request: v1::DeleteScheduledTaskRequest,
    ) -> Result<v1::Receipt, ClientError> {
        let id = request.scheduled_task_id.clone();
        self.command(
            "delete_scheduled_task",
            &request,
            request.meta.as_ref(),
            |w, ctx| {
                if id.trim().is_empty() {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                let Some(current) = w.scheduled_tasks.get(&id) else {
                    return Err(issue(v1::IssueCode::NotFound));
                };
                if ctx.expected_revision != 0 {
                    check_revision(ctx.expected_revision, current.revision)?;
                }
                let project_id =
                    (!current.project_id.is_empty()).then(|| current.project_id.clone());
                let rev = current.revision + 1;
                w.scheduled_tasks.remove(&id);
                let change = Change::Deleted(w.r("scheduled_tasks", &id, rev));
                let mut scope = w.scope_of(&change);
                scope.project_id = project_id;
                w.emit_with_scope(change, scope);
                Ok(Committed::completed_without_result(rev))
            },
        )
    }

    pub(crate) fn run_scheduled_task_now(
        &self,
        request: v1::RunScheduledTaskNowRequest,
    ) -> Result<v1::Receipt, ClientError> {
        let id = request.scheduled_task_id.clone();
        self.command(
            "run_scheduled_task_now",
            &request,
            request.meta.as_ref(),
            |w, ctx| {
                if id.trim().is_empty() {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                let Some(current) = w.scheduled_tasks.get(&id).cloned() else {
                    return Err(issue(v1::IssueCode::NotFound));
                };
                if ctx.expected_revision != 0 {
                    check_revision(ctx.expected_revision, current.revision)?;
                }
                let is_once = is_once_trigger(current.trigger.as_ref());
                let already_hit_max = current
                    .max_iterations
                    .is_some_and(|max| max > 0 && current.run_count >= max);
                let once_exhausted = is_once && current.run_count >= 1 && !current.enabled;
                if already_hit_max || once_exhausted {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                let now_ms = w.now.timestamp_millis();
                let mut task = current;
                task.run_count = task.run_count.saturating_add(1);
                task.last_run_at_ms = Some(now_ms);
                task.last_run_status = Some(v1::ScheduledTaskRunStatus::Succeeded as i32);
                task.last_error = None;
                let hit_max = task
                    .max_iterations
                    .is_some_and(|max| max > 0 && task.run_count >= max);
                if is_once || hit_max {
                    task.enabled = false;
                    task.next_run_at_ms = None;
                } else if !task.enabled {
                    task.next_run_at_ms = None;
                } else if !task.next_run_at_ms.is_some_and(|next| next > now_ms) {
                    task.next_run_at_ms =
                        next_scheduled_run_ms(task.trigger.as_ref(), now_ms, true);
                }
                task.revision += 1;
                task.updated_at_ms = now_ms;
                task.client_request_id = ctx.request_id.clone();
                let rev = task.revision;
                w.scheduled_tasks.insert(id.clone(), task.clone());
                w.emit(Change::ScheduledTask(task));
                Ok(Committed::completed(w.r("scheduled_tasks", &id, rev)))
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc_ms(year: i16, month: i8, day: i8, hour: i8, minute: i8, second: i8) -> i64 {
        DateTime::new(year, month, day, hour, minute, second, 0)
            .unwrap()
            .to_zoned(TimeZone::UTC)
            .unwrap()
            .timestamp()
            .as_millisecond()
    }

    #[test]
    fn timezone_parsing_matches_daemon() {
        assert_eq!(parse_timezone("").unwrap(), TimeZone::UTC);
        assert!(parse_timezone("local").is_ok());
        assert!(parse_timezone("Local").is_ok());
        assert!(parse_timezone("America/New_York").is_ok());
        assert!(parse_timezone("Mars/Olympus").is_err());
    }

    #[test]
    fn iana_dst_edt_gap_and_fold_match_daemon() {
        // June in America/New_York is EDT (UTC-4): 09:30 local == 13:30Z.
        let june = utc_ms(2027, 6, 15, 10, 0, 0);
        let ft = v1::FixedTimeTrigger {
            time_of_day: "09:30".into(),
            weekdays: vec![],
            timezone: "America/New_York".into(),
        };
        let cron = v1::CronTrigger {
            expression: "30 9 * * *".into(),
            timezone: "America/New_York".into(),
        };
        assert_eq!(
            next_fixed_time_utc_ms(&ft, june).unwrap(),
            utc_ms(2027, 6, 15, 13, 30, 0)
        );
        assert_eq!(
            next_cron_utc_ms(&cron, june).unwrap(),
            utc_ms(2027, 6, 15, 13, 30, 0)
        );

        // Spring-forward gap 2026-03-08 02:30 -> shifts to 03:30 EDT (07:30Z).
        let before_gap = utc_ms(2026, 3, 8, 6, 59, 0);
        let ft_gap = v1::FixedTimeTrigger {
            time_of_day: "02:30".into(),
            weekdays: vec![],
            timezone: "America/New_York".into(),
        };
        let cron_gap = v1::CronTrigger {
            expression: "30 2 * * *".into(),
            timezone: "America/New_York".into(),
        };
        assert_eq!(
            next_fixed_time_utc_ms(&ft_gap, before_gap).unwrap(),
            utc_ms(2026, 3, 8, 7, 30, 0)
        );
        assert_eq!(
            next_cron_utc_ms(&cron_gap, before_gap).unwrap(),
            utc_ms(2026, 3, 8, 7, 30, 0)
        );

        // Fall-back fold 2026-11-01 01:30 hits 05:30Z then 06:30Z for Cron, and 05:30Z once for FixedTime.
        let cron_fold = v1::CronTrigger {
            expression: "30 1 * * *".into(),
            timezone: "America/New_York".into(),
        };
        assert_eq!(
            next_cron_utc_ms(&cron_fold, utc_ms(2026, 11, 1, 5, 0, 0)).unwrap(),
            utc_ms(2026, 11, 1, 5, 30, 0)
        );
        assert_eq!(
            next_cron_utc_ms(&cron_fold, utc_ms(2026, 11, 1, 5, 30, 0)).unwrap(),
            utc_ms(2026, 11, 1, 6, 30, 0)
        );
        let ft_fold = v1::FixedTimeTrigger {
            time_of_day: "01:30".into(),
            weekdays: vec![],
            timezone: "America/New_York".into(),
        };
        assert_eq!(
            next_fixed_time_utc_ms(&ft_fold, utc_ms(2026, 11, 1, 5, 0, 0)).unwrap(),
            utc_ms(2026, 11, 1, 5, 30, 0)
        );
        assert_eq!(
            next_fixed_time_utc_ms(&ft_fold, utc_ms(2026, 11, 1, 5, 30, 0)).unwrap(),
            utc_ms(2026, 11, 2, 6, 30, 0)
        );
    }
}
