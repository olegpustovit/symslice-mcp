//! UTC timestamps for index metadata and the session ledger.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn now_rfc3339() -> String {
    format_utc(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

fn format_utc(since_epoch: Duration) -> String {
    let seconds = since_epoch.as_secs();
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    let (hour, minute, second) = (seconds / 3600 % 24, seconds / 60 % 60, seconds % 60);
    let mut stamp = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}");
    if since_epoch.subsec_nanos() != 0 {
        // Match the former writer's seconds/milliseconds/microseconds/nanoseconds widths.
        let fraction = format!("{:09}", since_epoch.subsec_nanos());
        let width = fraction.trim_end_matches('0').len().div_ceil(3) * 3;
        stamp.push('.');
        stamp.push_str(&fraction[..width]);
    }
    stamp.push_str("+00:00");
    stamp
}

/// Parse timestamps from current and previous indexes and session ledgers.
pub fn parse_rfc3339(text: &str) -> Option<SystemTime> {
    let [
        y0,
        y1,
        y2,
        y3,
        b'-',
        m0,
        m1,
        b'-',
        d0,
        d1,
        b'T' | b't' | b' ',
        h0,
        h1,
        b':',
        n0,
        n1,
        b':',
        s0,
        s1,
        rest @ ..,
    ] = text.as_bytes()
    else {
        return None;
    };
    let year = digits(&[*y0, *y1, *y2, *y3])?;
    let month = digits(&[*m0, *m1])?;
    let day = digits(&[*d0, *d1])?;
    let hour = digits(&[*h0, *h1])?;
    let minute = digits(&[*n0, *n1])?;
    let second = digits(&[*s0, *s1])?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if civil_from_days(days) != (year, month, day) {
        return None;
    }
    let (nanos, offset) = parse_suffix(rest)?;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset;
    let instant = if seconds >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))?
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))?
    };
    instant.checked_add(Duration::from_nanos(nanos))
}

fn parse_suffix(rest: &[u8]) -> Option<(u64, i64)> {
    let (nanos, zone) = if let Some(fraction) = rest.strip_prefix(b".") {
        let len = fraction
            .iter()
            .take_while(|digit| digit.is_ascii_digit())
            .count();
        let precision = len.min(9);
        let nanos = digits(&fraction[..precision])? as u64 * 10_u64.pow(9 - precision as u32);
        (nanos, &fraction[len..])
    } else {
        (0, rest)
    };
    let offset = match zone {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), h0, h1, b':', m0, m1] => {
            let hour = digits(&[*h0, *h1])?;
            let minute = digits(&[*m0, *m1])?;
            if hour > 23 || minute > 59 {
                return None;
            }
            (hour * 3600 + minute * 60) * if *sign == b'+' { 1 } else { -1 }
        }
        _ => return None,
    };
    Some((nanos, offset))
}

fn digits(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(
        bytes
            .iter()
            .fold(0, |value, &byte| value * 10 + i64::from(byte - b'0')),
    )
}

// Gregorian conversion by Howard Hinnant, public domain (date_algorithms.html).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * march_month + 2) / 5 + 1;
    let month = if march_month < 10 {
        march_month + 3
    } else {
        march_month - 9
    };
    (year + i64::from(month <= 2), month, day)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let march_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * march_month + 2) / 5 + day - 1;
    era * 146_097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_timestamps_round_trip_across_boundaries() {
        for (text, seconds, nanos) in [
            ("1970-01-01T00:00:00+00:00", 0, 0),
            ("2024-02-29T00:00:00.123+00:00", 1_709_164_800, 123_000_000),
            (
                "2024-02-29T00:00:00.123456+00:00",
                1_709_164_800,
                123_456_000,
            ),
            (
                "2025-01-01T00:00:00.123456789+00:00",
                1_735_689_600,
                123_456_789,
            ),
        ] {
            let epoch = Duration::new(seconds, nanos);
            assert_eq!(parse_rfc3339(text), Some(UNIX_EPOCH + epoch));
            assert_eq!(format_utc(epoch), text);
        }
        assert_eq!(parse_rfc3339("1970-01-01T01:30:00+01:30"), Some(UNIX_EPOCH));
        assert_eq!(
            parse_rfc3339("1969-12-31T23:59:59.5Z"),
            Some(UNIX_EPOCH - Duration::from_millis(500))
        );
        for invalid in [
            "",
            "2025-02-29T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "2024-04-31T00:00:00Z",
            "1970-01-01T00:00:00.Z",
            "1970-01-01T00:00:00+24:00",
            "會議ttttt",
        ] {
            assert_eq!(parse_rfc3339(invalid), None, "{invalid}");
        }
    }
}
