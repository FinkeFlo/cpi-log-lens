//! Dates and times the way the API reads and writes them (the conventions of Python's `datetime`, which the API
//! was first written with).
//!
//! Log timestamps are stored as timezone-naive CPI timestamps. A date or datetime without an offset in a request is
//! UTC; an offset is converted to UTC. Everything here is naive UTC.

use regex::Regex;
use std::sync::LazyLock;
use time::{Date, Duration, Month, OffsetDateTime, PrimitiveDateTime, Time};

pub type Stamp = PrimitiveDateTime;

const ISO_MESSAGE: &str = "datetime must use ISO YYYY-MM-DD[THH:MM[:SS[.ffffff]][Z|±HH:MM]]";

// Literals: a typo fails every test that reads a date.
#[allow(clippy::expect_used)]
static BARE_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$").expect("a valid pattern"));
#[allow(clippy::expect_used)]
static DATETIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([0-9]{4})-([0-9]{2})-([0-9]{2})[T ]([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:\.([0-9]{1,6}))?)?(Z|[+-][0-9]{2}:[0-9]{2})?$",
    )
    .expect("a valid pattern")
});

/// What `from_stored` reads: seconds are there, the offset is `Z`, `±HH`, `±HHMM` or `±HH:MM`.
#[allow(clippy::expect_used)]
static STORED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9]{4})-([0-9]{2})-([0-9]{2})[T ]([0-9]{2}):([0-9]{2}):([0-9]{2})(?:\.([0-9]{1,9}))?(Z|[+-][0-9]{2}(?::?[0-9]{2})?)?$")
        .expect("a valid pattern")
});

fn date(year: &str, month: &str, day: &str) -> Option<Date> {
    let month = Month::try_from(month.parse::<u8>().ok()?).ok()?;
    Date::from_calendar_date(year.parse().ok()?, month, day.parse().ok()?).ok()
}

/// A `YYYY-MM-DD` date.
fn bare(value: &str) -> Option<Date> {
    BARE_DATE.is_match(value).then(|| date(&value[0..4], &value[5..7], &value[8..10])).flatten()
}

/// A date or datetime as the API takes it, converted to naive UTC. `None` when it is not one.
fn parse(value: &str) -> Option<(Stamp, bool)> {
    if let Some(day) = bare(value) {
        return Some((PrimitiveDateTime::new(day, Time::MIDNIGHT), true));
    }
    let c = DATETIME.captures(value)?;
    let at = |i: usize| c.get(i).map_or("", |m| m.as_str());
    let micros = {
        let digits = at(7);
        format!("{digits:0<6}").parse::<u32>().ok()?
    };
    let time =
        Time::from_hms_micro(at(4).parse().ok()?, at(5).parse().ok()?, at(6).parse().unwrap_or(0), micros).ok()?;
    let local = PrimitiveDateTime::new(date(at(1), at(2), at(3))?, time);
    let seconds = match at(8) {
        "" => return Some((local, false)),
        "Z" => 0,
        text => {
            let sign = if text.starts_with('-') { -1 } else { 1 };
            let (hours, minutes): (i64, i64) = (text[1..3].parse().ok()?, text[4..6].parse().ok()?);
            // Python accepts offsets strictly between -24 h and +24 h.
            if hours > 23 || minutes > 59 {
                return None;
            }
            sign * (hours * 3600 + minutes * 60)
        }
    };
    // Python's datetime has the years 1 to 9999 only.
    let utc = local.checked_sub(Duration::seconds(seconds)).filter(|utc| (1..=9999).contains(&utc.year()))?;
    Some((utc, false))
}

/// Keeps bare dates and writes the others as `YYYY-MM-DD HH:MM:SS[.ffffff]` in UTC.
pub fn normalize_bound(value: &str) -> Result<String, &'static str> {
    match parse(value) {
        Some((_, true)) => Ok(value.to_owned()),
        Some((stamp, false)) => Ok(iso_space(stamp)),
        None => Err(ISO_MESSAGE),
    }
}

/// A value of `normalize_bound` as a datetime; a bare date is the start of that day, or with `end_of_day` its last
/// microsecond.
pub fn to_datetime(value: &str, end_of_day: bool) -> Option<Stamp> {
    let (stamp, is_bare) = parse(value)?;
    Some(if is_bare && end_of_day { stamp.replace_time(Time::MAX) } else { stamp })
}

/// Rejects an inverted range; a bare `date_to` keeps its meaning of the end of that day.
pub fn check_range(date_from: Option<&str>, date_to: Option<&str>) -> Result<(), &'static str> {
    let (Some(from), Some(to)) = (date_from, date_to) else { return Ok(()) };
    let (Some(start), Some(end)) = (to_datetime(from, false), to_datetime(to, true)) else { return Ok(()) };
    if start > end { Err("date_from must be earlier than or equal to date_to") } else { Ok(()) }
}

fn clock(stamp: Stamp, separator: char) -> String {
    let (d, t) = (stamp.date(), stamp.time());
    let mut text = format!(
        "{:04}-{:02}-{:02}{separator}{:02}:{:02}:{:02}",
        d.year(),
        u8::from(d.month()),
        d.day(),
        t.hour(),
        t.minute(),
        t.second()
    );
    if t.microsecond() != 0 {
        text.push_str(&format!(".{:06}", t.microsecond()));
    }
    text
}

/// `YYYY-MM-DD HH:MM:SS`, with `.ffffff` when there are microseconds (Python's `isoformat(sep=" ")`).
pub fn iso_space(stamp: Stamp) -> String {
    clock(stamp, ' ')
}

/// `YYYY-MM-DDTHH:MM:SS`, with `.ffffff` when there are microseconds (Python's `isoformat()`, the JSON of a datetime).
pub fn iso_t(stamp: Stamp) -> String {
    clock(stamp, 'T')
}

/// A time stored as text by the database (`CURRENT_TIMESTAMP` cast to text, like `2026-01-15 09:00:00.123+01`, or one
/// of ours), as UTC. No offset is UTC. `None` when it is not a time.
pub fn from_stored(text: &str) -> Option<Stamp> {
    let c = STORED.captures(text)?;
    let at = |i: usize| c.get(i).map_or("", |m| m.as_str());
    let micros = format!("{:0<6}", &at(7)[..at(7).len().min(6)]).parse::<u32>().ok()?;
    let time = Time::from_hms_micro(at(4).parse().ok()?, at(5).parse().ok()?, at(6).parse().ok()?, micros).ok()?;
    let local = PrimitiveDateTime::new(date(at(1), at(2), at(3))?, time);
    let offset = at(8);
    let seconds = match offset {
        "" | "Z" => 0,
        _ => {
            let digits = offset[1..].replace(':', "");
            let (hours, minutes): (i64, i64) =
                (digits[..2].parse().ok()?, digits.get(2..4).map_or(Some(0), |m| m.parse().ok())?);
            if hours > 23 || minutes > 59 {
                return None;
            }
            (if offset.starts_with('-') { -1 } else { 1 }) * (hours * 3600 + minutes * 60)
        }
    };
    local.checked_sub(Duration::seconds(seconds)).filter(|utc| (1..=9999).contains(&utc.year()))
}

/// A UTC time as the API shows an aware datetime: `YYYY-MM-DDTHH:MM:SS[.ffffff]+00:00` (Python's `isoformat()`).
pub fn iso_utc(stamp: Stamp) -> String {
    format!("{}+00:00", iso_t(stamp))
}

/// A stamp from microseconds since the Unix epoch (how DuckDB stores a TIMESTAMP).
pub fn from_micros(micros: i64) -> Option<Stamp> {
    let utc = OffsetDateTime::from_unix_timestamp_nanos(i128::from(micros) * 1000).ok()?;
    Some(PrimitiveDateTime::new(utc.date(), utc.time()))
}

/// The current time as a stamp.
pub fn now() -> Stamp {
    let utc = OffsetDateTime::now_utc();
    PrimitiveDateTime::new(utc.date(), utc.time())
}

pub fn hours(count: i64) -> Duration {
    Duration::hours(count)
}

/// Text searches without a range look at the last 24 hours.
pub const TEXT_SEARCH_DEFAULT_HOURS: i64 = 24;

/// Bounds a text search to 24 hours unless the caller supplies both bounds (`effective_date_bounds`).
pub fn effective_date_bounds(
    grep: Option<&str>,
    date_from: Option<&str>,
    date_to: Option<&str>,
    now: Stamp,
) -> (Option<String>, Option<String>) {
    let keep = (date_from.map(str::to_owned), date_to.map(str::to_owned));
    if grep.is_none_or(str::is_empty) || (date_from.is_some() && date_to.is_some()) {
        return keep;
    }
    let now = now.replace_microsecond(0).unwrap_or(now);
    let (start, end) = if let Some(to) = date_to {
        let Some((mut end, is_bare)) = parse(to) else { return keep };
        if is_bare {
            end = end.replace_time(Time::from_hms(23, 59, 59).unwrap_or(Time::MIDNIGHT));
        }
        (end - hours(TEXT_SEARCH_DEFAULT_HOURS), end)
    } else {
        let start = match date_from {
            Some(from) => match parse(from) {
                Some((start, _)) => start,
                None => return keep,
            },
            None => now - hours(TEXT_SEARCH_DEFAULT_HOURS),
        };
        (start, now)
    };
    (Some(iso_space(start)), Some(date_to.map_or_else(|| iso_space(end), str::to_owned)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(text: &str) -> Stamp {
        parse(text).unwrap().0
    }

    #[test]
    fn dates_and_datetimes_are_normalized_to_utc() {
        for (input, expected) in [
            ("2026-01-15", "2026-01-15"),
            ("2026-01-15T08:00:00", "2026-01-15 08:00:00"),
            ("2026-01-15 08:00", "2026-01-15 08:00:00"),
            ("2026-01-15T08:00:00.5", "2026-01-15 08:00:00.500000"),
            ("2026-01-15T08:00:00.123456", "2026-01-15 08:00:00.123456"),
            ("2026-01-15T08:00:00Z", "2026-01-15 08:00:00"),
            ("2026-01-15T10:10:00+02:00", "2026-01-15 08:10:00"),
            ("2026-01-15T00:30:00+01:00", "2026-01-14 23:30:00"),
            ("2026-01-15T23:30:00-02:30", "2026-01-16 02:00:00"),
        ] {
            assert_eq!(normalize_bound(input).unwrap(), expected, "{input}");
        }
    }

    #[test]
    fn what_is_no_date_is_refused() {
        for input in [
            "yesterday",
            "2026-13-01",
            "2026-02-30",
            "2026-01-15T25:00:00",
            "2026-01-15T08:61:00",
            "2026-01-15T08:00:60",
            "15.01.2026",
            "2026-01-15T08",
            "2026-01-15T08:00:00+24:00",
            "2026-01-15T08:00:00+01:60",
            "2026-01-15T08:00:00.1234567",
            "2026-01-15T08:00:00 +01:00",
            "",
            "２０２６-01-15",
        ] {
            assert!(normalize_bound(input).is_err(), "{input:?}");
        }
        assert_eq!(
            normalize_bound("x").unwrap_err(),
            "datetime must use ISO YYYY-MM-DD[THH:MM[:SS[.ffffff]][Z|±HH:MM]]"
        );
        assert!(normalize_bound("0001-01-01T00:00:00+05:00").is_err(), "outside the supported range");
    }

    #[test]
    fn a_bare_date_is_a_day() {
        assert_eq!(iso_space(to_datetime("2026-01-15", false).unwrap()), "2026-01-15 00:00:00");
        assert_eq!(iso_space(to_datetime("2026-01-15", true).unwrap()), "2026-01-15 23:59:59.999999");
        assert_eq!(iso_space(to_datetime("2026-01-15 08:00:00", true).unwrap()), "2026-01-15 08:00:00");
        assert_eq!(to_datetime("nope", false), None);
    }

    #[test]
    fn an_inverted_range_is_refused() {
        assert_eq!(
            check_range(Some("2026-01-16"), Some("2026-01-15")),
            Err("date_from must be earlier than or equal to date_to")
        );
        assert!(check_range(Some("2026-01-15"), Some("2026-01-15")).is_ok(), "a bare date_to is the end of the day");
        assert!(check_range(Some("2026-01-15 08:00:00"), Some("2026-01-15 08:00:00")).is_ok());
        assert!(check_range(Some("2026-01-15 08:00:01"), Some("2026-01-15 08:00:00")).is_err());
        assert!(check_range(None, Some("2026-01-15")).is_ok());
        assert!(check_range(Some("x"), Some("y")).is_ok(), "a malformed bound is reported by its own field");
    }

    #[test]
    fn stamps_are_written_like_pythons_isoformat() {
        assert_eq!(iso_t(stamp("2026-01-15 08:00:00")), "2026-01-15T08:00:00");
        assert_eq!(iso_t(stamp("2026-01-15 08:00:00.25")), "2026-01-15T08:00:00.250000");
        assert_eq!(iso_space(stamp("2026-01-15 08:00:00.000001")), "2026-01-15 08:00:00.000001");
        assert_eq!(iso_t(from_micros(1_768_464_000_123_456).unwrap()), "2026-01-15T08:00:00.123456");
        assert_eq!(iso_t(from_micros(0).unwrap()), "1970-01-01T00:00:00");
    }

    #[test]
    fn stored_times_are_read_with_any_offset() {
        let utc = |text: &str| from_stored(text).map(iso_space);
        let some = |text: &str| Some(text.to_owned());
        assert_eq!(utc("2026-01-15 11:50:00+00"), some("2026-01-15 11:50:00"));
        assert_eq!(utc("2026-01-15 13:50:00+02"), some("2026-01-15 11:50:00"));
        assert_eq!(utc("2026-01-15 11:50:00"), some("2026-01-15 11:50:00"), "no offset: UTC");
        assert_eq!(utc("2026-01-15 09:00:00.123456+01"), some("2026-01-15 08:00:00.123456"));
        assert_eq!(utc("2026-01-15 09:00:00.5-05:30"), some("2026-01-15 14:30:00.500000"));
        assert_eq!(utc("2026-01-15T11:50:00Z"), some("2026-01-15 11:50:00"));
        assert_eq!(utc("2026-01-15T11:50:00.123+0100"), some("2026-01-15 10:50:00.123000"));
        for bad in
            ["", "yesterday", "2026-01-15", "2026-13-15 00:00:00", "2026-01-15 25:00:00", "2026-01-15 00:00:00+99"]
        {
            assert_eq!(from_stored(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn an_aware_time_is_written_like_pythons_isoformat() {
        assert_eq!(iso_utc(stamp("2026-01-15 08:00:00")), "2026-01-15T08:00:00+00:00");
        assert_eq!(iso_utc(stamp("2026-01-15 08:00:00.25")), "2026-01-15T08:00:00.250000+00:00");
    }

    #[test]
    fn a_text_search_without_a_range_covers_the_last_day() {
        let now = stamp("2026-01-15 12:00:00.7");
        let bounds = |grep, from, to| effective_date_bounds(grep, from, to, now);
        let some = |text: &str| Some(text.to_owned());
        assert_eq!(bounds(None, None, None), (None, None), "no text search: nothing is cut off");
        assert_eq!(bounds(Some(""), None, None), (None, None));
        assert_eq!(bounds(Some("x"), None, None), (some("2026-01-14 12:00:00"), some("2026-01-15 12:00:00")));
        assert_eq!(
            bounds(Some("x"), Some("2026-01-01"), None),
            (some("2026-01-01 00:00:00"), some("2026-01-15 12:00:00"))
        );
        assert_eq!(
            bounds(Some("x"), None, Some("2026-01-16 12:00:00")),
            (some("2026-01-15 12:00:00"), some("2026-01-16 12:00:00"))
        );
        assert_eq!(bounds(Some("x"), None, Some("2026-01-18")), (some("2026-01-17 23:59:59"), some("2026-01-18")));
        let both = (Some("2026-01-01"), Some("2026-01-02"));
        assert_eq!(
            bounds(Some("x"), both.0, both.1),
            (some("2026-01-01"), some("2026-01-02")),
            "both bounds: the caller decides"
        );
        assert_eq!(bounds(Some("x"), Some("2026-01-01 08:00:00.5"), None).0, some("2026-01-01 08:00:00.500000"));
    }
}
