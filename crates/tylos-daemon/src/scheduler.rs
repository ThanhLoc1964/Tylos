//! Background cron / interval automation scheduler hosted inside `tylosd`.

use std::time::{SystemTime, UNIX_EPOCH};
use tylos_workspace::ScheduledTaskRecord;

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Converts days since Unix epoch (1970-01-01) into `(year, month 1..=12, day 1..=31, dow 0=Sun..6=Sat)`
/// using Howard Hinnant's exact civil-from-days algorithm.
fn civil_from_unix_secs(unix: u64) -> (u32, u32, u32, u32, u32) {
    let total_mins = unix / 60;
    let minute = (total_mins % 60) as u32;
    let total_hours = total_mins / 60;
    let hour = (total_hours % 24) as u32;
    let days = (total_hours / 24) as i64;
    // 1970-01-01 was a Thursday (dow = 4).
    let dow = ((days + 4).rem_euclid(7)) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (minute, hour, day, month, dow)
}

fn cron_field_matches(field: &str, value: u32, min: u32, max: u32, is_dow: bool) -> bool {
    let trimmed = field.trim();
    if trimmed == "*" {
        return true;
    }
    let norm = |v: u32| -> u32 {
        if is_dow && v == 7 { 0 } else { v }
    };
    let target = norm(value);
    for part in trimmed.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let (range_part, step) = if let Some((lhs, rhs)) = p.split_once('/') {
            let Ok(s) = rhs.parse::<u32>() else { continue };
            if s == 0 {
                continue;
            }
            (lhs, s)
        } else {
            (p, 1)
        };

        if range_part == "*" {
            if (target.saturating_sub(min)) % step == 0 && target >= min && target <= max {
                return true;
            }
            continue;
        }
        if let Some((a_str, b_str)) = range_part.split_once('-') {
            let (Ok(a), Ok(b)) = (a_str.parse::<u32>(), b_str.parse::<u32>()) else {
                continue;
            };
            let lo = norm(a).min(max);
            let hi = norm(b).min(max);
            if lo <= hi && target >= lo && target <= hi && (target - lo) % step == 0 {
                return true;
            }
            continue;
        }
        if let Ok(single) = range_part.parse::<u32>() {
            let s_norm = norm(single);
            if step == 1 {
                if target == s_norm {
                    return true;
                }
            } else if target >= s_norm && target <= max && (target - s_norm) % step == 0 {
                return true;
            }
        }
    }
    false
}

/// Computes the next UTC wall-clock Unix timestamp matching a standard 5-field cron expression
/// (`min hour dom month dow`), strictly after `from_unix`.
pub fn next_cron_match_unix(cron: &str, from_unix: u64) -> Option<u64> {
    let parts: Vec<&str> = cron.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    // Start at the next whole minute strictly after `from_unix`.
    let mut candidate = ((from_unix / 60) + 1) * 60;
    // Search up to 366 days of minutes (~527,040 steps max; typical matches finish in <1500 steps).
    const MAX_MINUTES: u64 = 366 * 24 * 60;
    for _ in 0..MAX_MINUTES {
        let (min, hour, dom, month, dow) = civil_from_unix_secs(candidate);
        let dom_wild = parts[2].trim() == "*";
        let dow_wild = parts[4].trim() == "*";
        let day_match = match (dom_wild, dow_wild) {
            (true, true) => true,
            (false, true) => cron_field_matches(parts[2], dom, 1, 31, false),
            (true, false) => cron_field_matches(parts[4], dow, 0, 6, true),
            (false, false) => {
                cron_field_matches(parts[2], dom, 1, 31, false)
                    || cron_field_matches(parts[4], dow, 0, 6, true)
            }
        };
        if cron_field_matches(parts[3], month, 1, 12, false)
            && day_match
            && cron_field_matches(parts[1], hour, 0, 23, false)
            && cron_field_matches(parts[0], min, 0, 59, false)
        {
            return Some(candidate);
        }
        candidate += 60;
    }
    None
}

/// Computes the next Unix execution timestamp for a schedule after `from_unix`.
/// Supports `interval_secs` and standard 5-field UTC cron expressions (`min hour dom month dow`).
pub fn compute_next_run_unix(schedule: &ScheduledTaskRecord, from_unix: u64) -> u64 {
    if let Some(interval) = schedule.interval_secs.filter(|&s| s >= 10) {
        return from_unix.saturating_add(interval);
    }
    if let Some(ref cron) = schedule.cron_expr
        && let Some(next_ts) = next_cron_match_unix(cron, from_unix)
    {
        return next_ts;
    }
    // Fallback: 1 hour
    from_unix.saturating_add(3600)
}

/// Returns `true` when `schedule` is enabled and due at or before `now_unix`.
pub fn is_schedule_due(schedule: &ScheduledTaskRecord, now_unix: u64) -> bool {
    schedule.enabled && schedule.next_run_unix > 0 && schedule.next_run_unix <= now_unix
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_next_run_for_interval_and_cron_expressions() {
        let mut s = ScheduledTaskRecord {
            id: "s1".to_string(),
            name: "test".to_string(),
            interval_secs: Some(300),
            enabled: true,
            next_run_unix: 1000,
            ..Default::default()
        };
        assert_eq!(compute_next_run_unix(&s, 1000), 1300);
        assert!(is_schedule_due(&s, 1000));
        assert!(!is_schedule_due(&s, 999));

        // 2000s = 1970-01-01 00:33:20 UTC -> next `*/15 * * * *` is 00:45:00 UTC = 2700s.
        s.interval_secs = None;
        s.cron_expr = Some("*/15 * * * *".to_string());
        assert_eq!(compute_next_run_unix(&s, 2000), 2700);

        // `30 9 * * 1-5` from 1970-01-01 09:00:00 (Thu) = 32400 -> 09:30:00 Thu = 34200.
        s.cron_expr = Some("30 9 * * 1-5".to_string());
        assert_eq!(compute_next_run_unix(&s, 32_400), 34_200);

        // From Friday 1970-01-02 10:00:00 (122400) -> skips Sat/Sun to Monday 1970-01-05 09:30:00 (379800).
        assert_eq!(compute_next_run_unix(&s, 122_400), 379_800);
    }
}
