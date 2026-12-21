//! Standard 5-field cron expression parser and next-fire-time calculator.
//!
//! Format: `minute hour day-of-month month day-of-week`
//! Supports `*`, `*/step`, `N`, `A-B`, `A-B/step`, comma-separated lists,
//! `0` and `7` for Sunday, and common macros (`@hourly`, `@daily`, `@weekly`,
//! `@every_minute`).

use chrono::DateTime;
use chrono::Datelike;
use chrono::Duration;
use chrono::Local;
use chrono::LocalResult;
use chrono::TimeZone;
use chrono::Timelike;

#[derive(Clone, Debug, PartialEq, Eq)]
struct FieldSpec {
    allowed: Vec<bool>,
    min: u32,
    is_wildcard: bool,
}

impl FieldSpec {
    fn matches(&self, value: u32) -> bool {
        value
            .checked_sub(self.min)
            .and_then(|idx| self.allowed.get(idx as usize))
            .copied()
            .unwrap_or(false)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CronSchedule {
    raw: String,
    minute: FieldSpec,
    hour: FieldSpec,
    day_of_month: FieldSpec,
    month: FieldSpec,
    day_of_week: FieldSpec,
}

impl CronSchedule {
    pub(crate) fn parse(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        let normalized = match trimmed {
            "@every_minute" | "@minutely" => "* * * * *",
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            other => other,
        };
        let fields: Vec<&str> = normalized.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "invalid cron expression {input:?}: expected 5 whitespace-separated fields (minute hour day-of-month month day-of-week), got {}",
                fields.len()
            ));
        }

        let minute = parse_field(fields[0], 0, 59, false, "minute")?;
        let hour = parse_field(fields[1], 0, 23, false, "hour")?;
        let day_of_month = parse_field(fields[2], 1, 31, false, "day-of-month")?;
        let month = parse_field(fields[3], 1, 12, false, "month")?;
        let day_of_week = parse_field(fields[4], 0, 6, true, "day-of-week")?;

        Ok(Self {
            raw: trimmed.to_string(),
            minute,
            hour,
            day_of_month,
            month,
            day_of_week,
        })
    }

    pub(crate) fn raw(&self) -> &str {
        &self.raw
    }

    /// Computes the next local wall-clock timestamp strictly after `after`.
    pub(crate) fn next_fire_after<Tz: TimeZone>(&self, after: DateTime<Tz>) -> Option<DateTime<Tz>>
    where
        Tz::Offset: Copy,
    {
        // Advance to the start of the next whole minute strictly after `after`.
        let tz = after.timezone();
        let truncated = after
            .with_second(0)
            .and_then(|dt| dt.with_nanosecond(0))
            .unwrap_or(after.clone());
        let start = truncated + Duration::minutes(1);

        // Search up to 4 years + 2 days ahead (covers leap year Feb 29).
        let max_year = start.year() + 5;
        let mut year = start.year();
        let mut month = start.month();
        let mut day = start.day();
        let mut hour = start.hour();
        let mut minute = start.minute();

        while year <= max_year {
            if !self.month.matches(month) {
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            }

            let dim = days_in_month(year, month);
            if day > dim {
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            }

            let Some(date) = chrono::NaiveDate::from_ymd_opt(year, month, day) else {
                day += 1;
                hour = 0;
                minute = 0;
                continue;
            };
            let dow = date.weekday().num_days_from_sunday();
            let day_matches = match (self.day_of_month.is_wildcard, self.day_of_week.is_wildcard) {
                (true, true) => true,
                (false, true) => self.day_of_month.matches(day),
                (true, false) => self.day_of_week.matches(dow),
                // Standard Vixie cron union semantics when both DOM and DOW are restricted.
                (false, false) => self.day_of_month.matches(day) || self.day_of_week.matches(dow),
            };
            if !day_matches {
                day += 1;
                hour = 0;
                minute = 0;
                continue;
            }

            if !self.hour.matches(hour) {
                hour += 1;
                if hour >= 24 {
                    hour = 0;
                    day += 1;
                }
                minute = 0;
                continue;
            }

            if !self.minute.matches(minute) {
                minute += 1;
                if minute >= 60 {
                    minute = 0;
                    hour += 1;
                    if hour >= 24 {
                        hour = 0;
                        day += 1;
                    }
                }
                continue;
            }

            let Some(naive) = date.and_hms_opt(hour, minute, 0) else {
                minute += 1;
                continue;
            };
            match tz.from_local_datetime(&naive) {
                LocalResult::Single(dt) if dt > after => return Some(dt),
                LocalResult::Ambiguous(first, second) => {
                    if first > after {
                        return Some(first);
                    }
                    if second > after {
                        return Some(second);
                    }
                }
                LocalResult::Single(_) | LocalResult::None => {}
            }

            // Advance by 1 minute (e.g. skipped DST hour).
            minute += 1;
            if minute >= 60 {
                minute = 0;
                hour += 1;
                if hour >= 24 {
                    hour = 0;
                    day += 1;
                }
            }
        }
        None
    }

    pub(crate) fn next_fire_after_now(&self) -> Option<DateTime<Local>> {
        self.next_fire_after(Local::now())
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let Some(first_of_next) = chrono::NaiveDate::from_ymd_opt(next_year, next_month, 1) else {
        return 31;
    };
    first_of_next
        .pred_opt()
        .map(|date| date.day())
        .unwrap_or(31)
}

fn parse_field(
    raw: &str,
    min: u32,
    max: u32,
    sunday_seven: bool,
    label: &str,
) -> Result<FieldSpec, String> {
    if raw.is_empty() {
        return Err(format!("empty {label} field in cron expression"));
    }
    let len = (max - min + 1) as usize;
    let mut allowed = vec![false; len];
    let is_wildcard = raw == "*";

    for part in raw.split(',') {
        if part.is_empty() {
            return Err(format!("invalid empty list item in {label} field: {raw:?}"));
        }
        let (range_part, step) = match part.split_once('/') {
            Some((lhs, rhs)) => {
                let step: u32 = rhs
                    .parse()
                    .map_err(|_| format!("invalid step {rhs:?} in {label} field: {raw:?}"))?;
                if step == 0 {
                    return Err(format!("step must be >= 1 in {label} field: {raw:?}"));
                }
                (lhs, step)
            }
            None => (part, 1),
        };

        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let start = parse_value(a, min, max, sunday_seven, label)?;
            let end = parse_value(b, min, max, sunday_seven, label)?;
            // Allow `5-0` or `5-7` for Fri-Sun when sunday_seven is set.
            if sunday_seven && b.trim() == "7" && start <= 6 {
                // Handle start..=6 plus 0 (Sunday).
                for v in (start..=6).step_by(step as usize) {
                    allowed[(v - min) as usize] = true;
                }
                if (7 - start).is_multiple_of(step) {
                    allowed[0] = true;
                }
                continue;
            }
            if start > end {
                return Err(format!(
                    "range start {start} exceeds end {end} in {label} field: {raw:?}"
                ));
            }
            (start, end)
        } else {
            let val = parse_value(range_part, min, max, sunday_seven, label)?;
            if part.contains('/') {
                (val, max)
            } else {
                (val, val)
            }
        };

        let mut cur = start;
        while cur <= end {
            allowed[(cur - min) as usize] = true;
            match cur.checked_add(step) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }

    if !allowed.iter().any(|&b| b) {
        return Err(format!("no valid values matched in {label} field: {raw:?}"));
    }

    Ok(FieldSpec {
        allowed,
        min,
        is_wildcard,
    })
}

fn parse_value(
    token: &str,
    min: u32,
    max: u32,
    sunday_seven: bool,
    label: &str,
) -> Result<u32, String> {
    let val: u32 = token
        .parse()
        .map_err(|_| format!("invalid number {token:?} in {label} field"))?;
    if sunday_seven && val == 7 {
        return Ok(0);
    }
    if val < min || val > max {
        return Err(format!(
            "value {val} out of range {min}..={max} in {label} field"
        ));
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use pretty_assertions::assert_eq;

    #[test]
    fn parses_step_expression_and_finds_next_fire() {
        let sched = CronSchedule::parse("*/5 * * * *").expect("valid cron");
        let base = Utc.with_ymd_and_hms(2026, 12, 22, 6, 12, 30).unwrap();
        let next = sched.next_fire_after(base).expect("next fire");
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 12, 22, 6, 15, 0).unwrap());
    }

    #[test]
    fn strictly_after_exact_minute_boundary() {
        let sched = CronSchedule::parse("*/5 * * * *").expect("valid cron");
        let base = Utc.with_ymd_and_hms(2026, 12, 22, 6, 15, 0).unwrap();
        let next = sched.next_fire_after(base).expect("next fire");
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 12, 22, 6, 20, 0).unwrap());
    }

    #[test]
    fn supports_sunday_as_zero_and_seven_and_ranges() {
        let sched = CronSchedule::parse("30 9 * * 5-7").expect("valid cron");
        // 2026-12-26 is Saturday (dow=6), 2026-12-27 is Sunday (dow=0).
        let base = Utc.with_ymd_and_hms(2026, 12, 26, 10, 0, 0).unwrap();
        let next = sched.next_fire_after(base).expect("next fire");
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 12, 27, 9, 30, 0).unwrap());
    }

    #[test]
    fn supports_leap_year_feb_29() {
        let sched = CronSchedule::parse("0 0 29 2 *").expect("valid cron");
        let base = Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap();
        let next = sched.next_fire_after(base).expect("next fire");
        assert_eq!(next, Utc.with_ymd_and_hms(2028, 2, 29, 0, 0, 0).unwrap());
    }

    #[test]
    fn supports_macros() {
        let sched = CronSchedule::parse("@hourly").expect("valid macro");
        let base = Utc.with_ymd_and_hms(2026, 12, 22, 6, 1, 0).unwrap();
        let next = sched.next_fire_after(base).expect("next fire");
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 12, 22, 7, 0, 0).unwrap());
    }

    #[test]
    fn rejects_invalid_expressions() {
        assert!(CronSchedule::parse("* * *").is_err());
        assert!(CronSchedule::parse("60 * * * *").is_err());
        assert!(CronSchedule::parse("*/0 * * * *").is_err());
        assert!(CronSchedule::parse("10-5 * * * *").is_err());
    }
}
