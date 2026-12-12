use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, Timelike, Utc};

const NANOS_PER_MILLISECOND: u64 = 1_000_000;
const NANOS_PER_SECOND: u64 = 1_000_000_000;
const NANOS_PER_MINUTE: u64 = 60 * NANOS_PER_SECOND;
const NANOS_PER_HOUR: u64 = 60 * NANOS_PER_MINUTE;
const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

#[derive(Clone, Copy)]
pub enum TimePrecision {
    Millisecond,
    Minute,
    Hour,
}

pub fn format_timestamp(timestamp_ns: u64, has_date: bool, precision: TimePrecision) -> String {
    if has_date && let Ok(timestamp_ns) = i64::try_from(timestamp_ns) {
        let time = DateTime::<Utc>::from_timestamp_nanos(timestamp_ns);
        return match precision {
            TimePrecision::Millisecond => format!(
                "{:04}-{:02}-{:02}-{:02}:{:02}:{:02}.{:03}",
                time.year(),
                time.month(),
                time.day(),
                time.hour(),
                time.minute(),
                time.second(),
                time.timestamp_subsec_millis()
            ),
            TimePrecision::Minute => format!(
                "{:04}-{:02}-{:02}-{:02}:{:02}",
                time.year(),
                time.month(),
                time.day(),
                time.hour(),
                time.minute()
            ),
            TimePrecision::Hour => format!(
                "{:04}-{:02}-{:02}-{:02}",
                time.year(),
                time.month(),
                time.day(),
                time.hour()
            ),
        };
    }

    let (hours, minutes, seconds, millis) = elapsed_parts(timestamp_ns);
    match precision {
        TimePrecision::Millisecond => {
            format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03}")
        }
        TimePrecision::Minute => format!("{hours:02}:{minutes:02}"),
        TimePrecision::Hour => format!("{hours:02}"),
    }
}

pub fn format_axis_timestamp(
    timestamp_ns: u64,
    has_date: bool,
    precision: TimePrecision,
) -> String {
    let label = format_timestamp(timestamp_ns, has_date, precision);
    match precision {
        TimePrecision::Hour if !has_date => format!("{label}h"),
        _ => label,
    }
}

fn elapsed_parts(timestamp_ns: u64) -> (u64, u64, u64, u32) {
    let total_seconds = timestamp_ns / NANOS_PER_SECOND;
    (
        total_seconds / 3600,
        (total_seconds / 60) % 60,
        total_seconds % 60,
        ((timestamp_ns / NANOS_PER_MILLISECOND) % 1000) as u32,
    )
}

pub fn parse_display_timestamp(value: &str, has_date: bool) -> Option<u64> {
    let value = value.trim();
    if has_date {
        let mut parts = value.splitn(4, '-');
        let year = parts.next()?.parse::<i32>().ok()?;
        let month = parts.next()?.parse::<u32>().ok()?;
        let day = parts.next()?.parse::<u32>().ok()?;
        let (hour, minute, second, nanosecond) = parse_clock(parts.next()?, false)?;
        let date = NaiveDate::from_ymd_opt(year, month, day)?;
        let time = NaiveTime::from_hms_nano_opt(hour, minute, second, nanosecond)?;
        return u64::try_from(date.and_time(time).and_utc().timestamp_nanos_opt()?).ok();
    }

    if value.contains(':') {
        let (hour, minute, second, nanosecond) = parse_clock(value, true)?;
        return u64::try_from(
            u128::from(hour) * u128::from(NANOS_PER_HOUR)
                + u128::from(minute) * u128::from(NANOS_PER_MINUTE)
                + u128::from(second) * u128::from(NANOS_PER_SECOND)
                + u128::from(nanosecond),
        )
        .ok();
    }

    value.parse::<f64>().ok().and_then(|seconds| {
        if seconds.is_finite() && seconds >= 0.0 {
            u64::try_from((seconds * NANOS_PER_SECOND as f64) as u128).ok()
        } else {
            None
        }
    })
}

pub fn parse_asc_date(line: &[u8]) -> Option<i64> {
    let line = std::str::from_utf8(line).ok()?.trim();
    let rest = line.strip_prefix("date")?.trim();
    let tokens = rest.split_whitespace().collect::<Vec<_>>();
    if tokens.len() < 5 {
        return None;
    }

    let month = tokens.get(1)?;
    let day = tokens.get(2)?;
    let clock = tokens.get(3)?;
    let (meridiem, year) = match tokens.get(4) {
        Some(value) if value.eq_ignore_ascii_case("am") || value.eq_ignore_ascii_case("pm") => {
            (Some(*value), *tokens.get(5)?)
        }
        Some(value) => (None, *value),
        None => return None,
    };

    let date = NaiveDate::parse_from_str(&format!("{month} {day} {year}"), "%b %d %Y").ok()?;
    let (hour, minute, second, nanosecond) = parse_clock(clock, false)?;
    let hour = match meridiem {
        Some(value) if value.eq_ignore_ascii_case("pm") && hour < 12 => hour + 12,
        Some(value) if value.eq_ignore_ascii_case("am") && hour == 12 => 0,
        _ => hour,
    };
    let time = NaiveTime::from_hms_nano_opt(hour, minute, second, nanosecond)?;
    date.and_time(time).and_utc().timestamp_nanos_opt()
}

pub fn parse_ole_datetime(value: &str) -> Option<i64> {
    let serial = value.trim().parse::<f64>().ok()?;
    if !serial.is_finite() || !(0.0..=100_000.0).contains(&serial) {
        return None;
    }

    let days = serial.floor() as i64;
    let fraction = serial - days as f64;
    let nanoseconds = (fraction * NANOS_PER_DAY as f64).round() as i64;
    let base = NaiveDate::from_ymd_opt(1899, 12, 30)?.and_hms_opt(0, 0, 0)?;
    base.checked_add_signed(Duration::days(days))?
        .checked_add_signed(Duration::nanoseconds(nanoseconds))?
        .and_utc()
        .timestamp_nanos_opt()
}

pub fn parse_blf_system_time(data: &[u8]) -> Option<i64> {
    if data.len() < 16 {
        return None;
    }

    let field = |index: usize| {
        let offset = index * 2;
        u16::from_le_bytes([data[offset], data[offset + 1]])
    };
    let year = field(0);
    let month = field(1);
    let day = field(3);
    let hour = field(4);
    let minute = field(5);
    let second = field(6);
    let millisecond = field(7);
    if year == 0 || month == 0 || day == 0 {
        return None;
    }

    let date = NaiveDate::from_ymd_opt(i32::from(year), u32::from(month), u32::from(day))?;
    let time = NaiveTime::from_hms_milli_opt(
        u32::from(hour),
        u32::from(minute),
        u32::from(second),
        u32::from(millisecond),
    )?;
    date.and_time(time).and_utc().timestamp_nanos_opt()
}

fn parse_clock(value: &str, allow_large_hours: bool) -> Option<(u32, u32, u32, u32)> {
    let (clock, fraction) = value.split_once('.').unwrap_or((value, ""));
    let mut parts = clock.split(':');
    let hour = parts.next()?.parse::<u32>().ok()?;
    let minute = parts.next()?.parse::<u32>().ok()?;
    let second = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || minute > 59 || second > 59 || (!allow_large_hours && hour > 23) {
        return None;
    }

    let mut digits = fraction.chars().take(9).collect::<String>();
    while digits.len() < 9 {
        digits.push('0');
    }
    let nanosecond = digits.parse::<u32>().ok()?;
    Some((hour, minute, second, nanosecond))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Timelike};

    #[test]
    fn formats_absolute_and_relative_timestamps() {
        assert_eq!(
            format_timestamp(0, false, TimePrecision::Millisecond),
            "00:00:00.000"
        );
        assert_eq!(
            format_timestamp(3_723_456_789_000, false, TimePrecision::Millisecond),
            "01:02:03.456"
        );

        let timestamp = parse_asc_date(b"date Thu Dec 03 10:00:00 2026").unwrap();
        assert_eq!(
            format_timestamp(timestamp as u64, true, TimePrecision::Millisecond),
            "2026-12-03-10:00:00.000"
        );
    }

    #[test]
    fn parses_asc_dates_with_fraction_and_meridiem() {
        let timestamp = parse_asc_date(b"date Thu Feb 13 08:27:45.123456 AM 2020").unwrap();
        let time = DateTime::<Utc>::from_timestamp_nanos(timestamp);
        assert_eq!((time.year(), time.month(), time.day()), (2020, 2, 13));
        assert_eq!((time.hour(), time.minute(), time.second()), (8, 27, 45));
        assert_eq!(time.timestamp_subsec_millis(), 123);
    }

    #[test]
    fn parses_ole_and_blf_start_times() {
        let ole = parse_ole_datetime("43483.3634219097").unwrap();
        let time = DateTime::<Utc>::from_timestamp_nanos(ole);
        assert_eq!((time.year(), time.month(), time.day()), (2019, 1, 18));
        assert_eq!((time.hour(), time.minute(), time.second()), (8, 43, 19));

        let mut system_time = [0u8; 16];
        for (index, value) in [2026u16, 12, 4, 3, 10, 20, 30, 456].into_iter().enumerate() {
            system_time[index * 2..index * 2 + 2].copy_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            format_timestamp(
                parse_blf_system_time(&system_time).unwrap() as u64,
                true,
                TimePrecision::Millisecond,
            ),
            "2026-12-03-10:20:30.456"
        );
    }

    #[test]
    fn formats_compact_axis_labels() {
        assert_eq!(
            format_axis_timestamp(3_723_456_789_000, false, TimePrecision::Hour),
            "01h"
        );
        let start = parse_asc_date(b"date Thu Dec 03 10:00:00 2026").unwrap() as u64;
        assert_eq!(
            format_axis_timestamp(start + 2 * NANOS_PER_HOUR, true, TimePrecision::Hour),
            "2026-12-03-12"
        );
        assert_eq!(
            format_axis_timestamp(start + 5 * NANOS_PER_MINUTE, true, TimePrecision::Minute),
            "2026-12-03-10:05"
        );
    }

    #[test]
    fn parses_displayed_timestamps() {
        assert_eq!(
            parse_display_timestamp("01:02:03.456", false),
            Some(3_723_456_000_000)
        );
        let absolute = parse_display_timestamp("2026-12-03-10:00:00.123", true).unwrap();
        assert_eq!(
            format_timestamp(absolute, true, TimePrecision::Millisecond),
            "2026-12-03-10:00:00.123"
        );
    }
}
