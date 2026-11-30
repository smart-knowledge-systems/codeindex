//! Unix-millisecond times, their UTC ISO 8601 form, and the legacy `since` syntax.

const MS_PER_DAY: i64 = 86_400_000;

/// The current time in Unix milliseconds.
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

#[cfg(any(feature = "inference", test))]
/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(any(feature = "inference", test))]
fn days_in_month(year: i64, month: i64) -> i64 {
    let next = if month == 12 {
        days_from_civil(year + 1, 1, 1)
    } else {
        days_from_civil(year, month + 1, 1)
    };
    next - days_from_civil(year, month, 1)
}

/// Formats Unix milliseconds as `YYYY-MM-DDTHH:MM:SS.sssZ`.
pub(crate) fn format_iso(ms: i64) -> String {
    let (days, in_day) = (ms.div_euclid(MS_PER_DAY), ms.rem_euclid(MS_PER_DAY));
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        in_day / 3_600_000,
        in_day / 60_000 % 60,
        in_day / 1000 % 60,
        in_day % 1000
    )
}

#[cfg(any(feature = "inference", test))]
const INVALID_SINCE: &str =
    "changed_since must be a duration such as 7d, 2w or 3m, or an ISO 8601 date or UTC time";

#[cfg(any(feature = "inference", test))]
/// Parses `Nd`, `Nw` or `Nm` before `now`, a `YYYY-MM-DD` date at UTC midnight, or a
/// `YYYY-MM-DDTHH:MM[:SS[.fff]]` time in UTC or with a `Z` or `±HH:MM` offset.
pub(crate) fn parse_since(text: &str, now: i64) -> Result<i64, &'static str> {
    let text = text.trim();
    if let Some(unit) = text.chars().last().filter(|unit| "dwm".contains(*unit)) {
        let count: i64 = text[..text.len() - 1]
            .parse()
            .ok()
            .filter(|count| (0..=100_000).contains(count))
            .ok_or(INVALID_SINCE)?;
        return Ok(match unit {
            'd' => now - count * MS_PER_DAY,
            'w' => now - count * 7 * MS_PER_DAY,
            _ => months_before(now, count),
        });
    }
    parse_iso(text).ok_or(INVALID_SINCE)
}

#[cfg(any(feature = "inference", test))]
/// Steps back whole calendar months, clamping the day to the target month's length.
fn months_before(now: i64, months: i64) -> i64 {
    let (days, in_day) = (now.div_euclid(MS_PER_DAY), now.rem_euclid(MS_PER_DAY));
    let (year, month, day) = civil_from_days(days);
    let index = year * 12 + (month - 1) - months;
    let (year, month) = (index.div_euclid(12), index.rem_euclid(12) + 1);
    let day = day.min(days_in_month(year, month));
    days_from_civil(year, month, day) * MS_PER_DAY + in_day
}

#[cfg(any(feature = "inference", test))]
fn number(text: &str, digits: usize) -> Option<i64> {
    (text.len() == digits && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

#[cfg(any(feature = "inference", test))]
fn parse_iso(text: &str) -> Option<i64> {
    let (date, time) = match text.split_once(['T', 't', ' ']) {
        Some((date, time)) => (date, Some(time)),
        None => (text, None),
    };
    let mut parts = date.split('-');
    let year = number(parts.next()?, 4)?;
    let month = number(parts.next()?, 2).filter(|month| (1..=12).contains(month))?;
    let day =
        number(parts.next()?, 2).filter(|day| (1..=days_in_month(year, month)).contains(day))?;
    if parts.next().is_some() {
        return None;
    }
    let midnight = days_from_civil(year, month, day) * MS_PER_DAY;
    let Some(time) = time else {
        return Some(midnight);
    };
    let (clock, offset) = if let Some(clock) = time.strip_suffix(['Z', 'z']) {
        (clock, 0)
    } else if let Some(at) = time.rfind(['+', '-']) {
        let (clock, offset) = time.split_at(at);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let (hours, minutes) = offset[1..].split_once(':')?;
        let hours = number(hours, 2).filter(|hours| *hours <= 23)?;
        let minutes = number(minutes, 2).filter(|minutes| *minutes <= 59)?;
        (clock, sign * (hours * 60 + minutes) * 60_000)
    } else {
        (time, 0)
    };
    let (clock, fraction) = match clock.split_once('.') {
        Some((clock, fraction))
            if (1..=9).contains(&fraction.len())
                && fraction.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            (clock, format!("{fraction:0<3}")[..3].parse::<i64>().ok()?)
        }
        Some(_) => return None,
        None => (clock, 0),
    };
    let mut fields = clock.split(':');
    let hours = number(fields.next()?, 2).filter(|hours| *hours <= 23)?;
    let minutes = number(fields.next()?, 2).filter(|minutes| *minutes <= 59)?;
    let seconds = match fields.next() {
        Some(seconds) => number(seconds, 2).filter(|seconds| *seconds <= 59)?,
        None if fraction == 0 => 0,
        None => return None,
    };
    if fields.next().is_some() {
        return None;
    }
    Some(midnight + ((hours * 60 + minutes) * 60 + seconds) * 1000 + fraction - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_709_294_400_123; // 2024-03-01T12:00:00.123Z

    #[test]
    fn formats_and_parses_utc_times() {
        assert_eq!(format_iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_iso(NOW), "2024-03-01T12:00:00.123Z");
        assert_eq!(format_iso(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(parse_since("2024-03-01T12:00:00.123Z", 0), Ok(NOW));
        assert_eq!(parse_since("2024-03-01T13:30:00.123+01:30", 0), Ok(NOW));
        assert_eq!(parse_since("2024-03-01T12:00", 0), Ok(NOW - 123));
        assert_eq!(parse_since("2024-03-01", 0), Ok(NOW - 43_200_123));
        assert_eq!(
            parse_since("2024-02-29", 0),
            Ok(NOW - 43_200_123 - MS_PER_DAY)
        );
        for invalid in [
            "",
            "yesterday",
            "2023-02-29",
            "2024-13-01",
            "2024-03-01T24:00",
            "2024-03-01T12",
            "2024-03-01T12:00+5",
            "24-03-01",
            "-1d",
            "1.5w",
        ] {
            assert!(parse_since(invalid, NOW).is_err(), "{invalid}");
        }
    }

    #[test]
    fn steps_back_relative_durations_from_the_given_time() {
        assert_eq!(parse_since("0d", NOW), Ok(NOW));
        assert_eq!(parse_since("2d", NOW), Ok(NOW - 2 * MS_PER_DAY));
        assert_eq!(parse_since("1w", NOW), Ok(NOW - 7 * MS_PER_DAY));
        assert_eq!(
            format_iso(parse_since("1m", NOW).unwrap()),
            "2024-02-01T12:00:00.123Z"
        );
        let may_31 = parse_since("2024-05-31T08:00:00Z", 0).unwrap();
        assert_eq!(
            format_iso(parse_since("3m", may_31).unwrap()),
            "2024-02-29T08:00:00.000Z"
        );
        assert_eq!(
            format_iso(parse_since("14m", may_31).unwrap()),
            "2023-03-31T08:00:00.000Z"
        );
    }
}
