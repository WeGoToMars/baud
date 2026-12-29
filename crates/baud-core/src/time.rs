//! RFC 3339 timestamps as the servers write them, without a date library.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// An RFC 3339 timestamp (`2026-12-02T17:08:47.987145-06:00`, `…Z`), also with the offset's
/// colon left out, as Cloud Director writes it (`-0600`).
pub fn parse_rfc3339(s: &str) -> Option<SystemTime> {
    let s = s.trim();
    if !s.is_ascii() {
        return None;
    }
    let (head, rest) = s.split_at_checked(19)?;
    let b = head.as_bytes();
    let n = |at: usize, len: usize| number(&head[at..at + len]);
    let separators = [(4, b'-'), (7, b'-'), (13, b':'), (16, b':')];
    if separators.iter().any(|&(at, c)| b[at] != c) || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let (year, month, day) = (n(0, 4)?, n(5, 2)?, n(8, 2)?);
    let (hour, minute, second) = (n(11, 2)?, n(14, 2)?, n(17, 2)?);
    let (fraction, zone) = match rest.strip_prefix('.') {
        Some(r) => r.split_at(r.find(|c: char| !c.is_ascii_digit()).filter(|&i| i > 0)?),
        None => ("", rest),
    };
    let offset = match zone {
        "Z" | "z" => 0,
        _ => {
            let sign = match zone.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let hm = &zone[1..];
            let (h, m) = match hm.len() {
                5 if hm.as_bytes()[2] == b':' => (&hm[..2], &hm[3..]),
                4 => hm.split_at(2),
                _ => return None,
            };
            let (h, m) = (number(h)?, number(m)?);
            (h < 24 && m < 60).then_some(sign * (h * 3600 + m * 60))?
        }
    };
    let leap = month == 2 && year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    // A second of 60 is a leap second.
    if !(1..=12).contains(&month)
        || !(1..=last[month as usize - 1] + i64::from(leap)).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let secs =
        days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset;
    let nanos = fraction
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(9)
        .fold(0, |n, c| n * 10 + u64::from(c - b'0'));
    let whole = Duration::from_secs(secs.unsigned_abs());
    let t = if secs < 0 {
        UNIX_EPOCH.checked_sub(whole)
    } else {
        UNIX_EPOCH.checked_add(whole)
    };
    t?.checked_add(Duration::from_nanos(nanos))
}

/// `t` in UTC, to the second: `2026-12-02T23:08:47Z`. Times before 1970 read as 1970.
pub fn rfc3339_utc(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, sod) = (secs / 86_400, secs % 86_400);
    // Days to a proleptic Gregorian date, from Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = era * 400 + yoe + u64::from(month <= 2);
    let day = doy - (153 * mp + 2) / 5 + 1;
    let (h, m, s) = (sod / 3600, sod % 3600 / 60, sod % 60);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Hinnant's `days_from_civil`: days from 1970-01-01 to a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// A run of ASCII digits.
fn number(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_servers_write() {
        // Cloud Director: no colon in the offset.
        let vcd = parse_rfc3339("2026-12-02T15:34:49.239-0600").unwrap();
        assert_eq!(vcd, UNIX_EPOCH + Duration::new(1_796_247_289, 239_000_000));
        // vSphere: RFC 3339, any number of fraction digits, or none.
        let vim = parse_rfc3339(" 2026-12-02T15:34:49.239-06:00\n").unwrap();
        assert_eq!(vim, vcd);
        let utc = parse_rfc3339("2026-12-03T04:48:58.333508768Z").unwrap();
        assert_eq!(
            utc.duration_since(UNIX_EPOCH).unwrap().subsec_nanos() / 100,
            3_335_087,
            "to the 100 ns Windows keeps"
        );
        assert_eq!(
            parse_rfc3339("2026-12-02T21:34:49Z").unwrap(),
            vcd - Duration::from_millis(239)
        );
        assert_eq!(
            parse_rfc3339("2026-12-03T03:04:49.239+05:30").unwrap(),
            vcd,
            "a half-hour zone"
        );
        assert_eq!(
            parse_rfc3339("2024-02-29T00:00:00Z"),
            Some(UNIX_EPOCH + Duration::from_secs(1_709_164_800))
        );
        assert_eq!(
            parse_rfc3339("1969-12-31T23:59:59.5Z"),
            UNIX_EPOCH.checked_sub(Duration::from_millis(500))
        );
    }

    #[test]
    fn rejects_what_is_not_a_timestamp() {
        for bad in [
            "",
            "2026-12-02",
            "2026-12-02T15:34:49",
            "2026-12-02T15:34:49.Z",
            "2026-12-02T15:34:49+6",
            "2026-12-02T15:34:49+06:0",
            "2026-13-02T15:34:49Z",
            "2026-02-29T15:34:49Z",
            "2026-04-31T15:34:49Z",
            "2026-12-02T24:00:00Z",
            "2026/12/02T15:34:49Z",
            "2026-12-02T15:34:49Zjunk",
            "+026-12-02T15:34:49Z",
            "２026-12-02T15:34:49Z",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad:?}");
        }
    }
}
