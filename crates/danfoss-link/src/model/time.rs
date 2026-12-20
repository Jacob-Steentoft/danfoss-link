//! The controller's time formats, and its clock.
//!
//! * [`TimeSpan`]: `hh:mm:ss` or `d.hh:mm:ss` (a .NET time span), used for `uptime` and for
//!   `startTimeFromMidnight` / `endTimeFromMidnight` (the end of a day is `1.00:00:00`).
//! * [`Timestamp`]: `yyyy-MM-ddTHH:mm:ss`, with or without a `Z` or an offset: `systemTime`
//!   (`2026-11-04T16:49:02+01:00`), `createdDate` of an alarm (local, no zone) and the times of a
//!   house mode. The text is kept as it came.
//! * [`ClockOffset`]: how far the controller's clock is from the real time. The library never
//!   reads a clock: the caller passes "now".
//!
//! No time crate is used: these are a few lines of calendar arithmetic (days since 1970).

use super::Weekday;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

const DAY_SECONDS: i64 = 86_400;
/// 0000-01-01T00:00:00 and 9999-12-31T23:59:59 as seconds since the epoch.
const MIN_SECONDS: i64 = -62_167_219_200;
const MAX_SECONDS: i64 = 253_402_300_799;

// ---------------------------------------------------------------------------------- TimeSpan

/// A length of time or a time of day: whole seconds. Parsed from `hh:mm:ss`, `hh:mm` or
/// `d.hh:mm:ss`; a fraction of a second is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TimeSpan {
    seconds: u32,
}

impl TimeSpan {
    /// 00:00:00.
    pub const ZERO: TimeSpan = TimeSpan { seconds: 0 };
    /// 24 hours: how the controller writes the end of a day (`1.00:00:00`).
    pub const DAY: TimeSpan = TimeSpan { seconds: 86_400 };

    /// A span of this many seconds.
    pub const fn from_seconds(seconds: u32) -> Self {
        Self { seconds }
    }

    /// A span of hours, minutes and seconds (minutes and seconds may exceed 59).
    pub const fn from_hms(hours: u32, minutes: u32, seconds: u32) -> Self {
        // Saturating: a silly argument gives a huge span, never an overflow panic.
        Self {
            seconds: hours
                .saturating_mul(3600)
                .saturating_add(minutes.saturating_mul(60))
                .saturating_add(seconds),
        }
    }

    /// The whole span in seconds.
    pub const fn as_seconds(self) -> u32 {
        self.seconds
    }

    /// Whole days in it.
    pub const fn days(self) -> u32 {
        self.seconds / 86_400
    }

    /// Parse `[d.]hh:mm[:ss[.fraction]]`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let bad = || format!("{text:?} is not a time span like 06:30:00 or 1.00:00:00");
        let t = text.trim();
        let (days, rest) = match t.split_once('.') {
            // "d.hh:mm:ss" has the dot before the first colon; "hh:mm:ss.fff" after.
            Some((d, rest)) if !d.contains(':') => (digits(d).ok_or_else(bad)?, rest),
            _ => (0, t),
        };
        let (clock, _fraction) = match rest.split_once('.') {
            Some((c, f)) if digits(f).is_some() => (c, Some(f)),
            Some(_) => return Err(bad()),
            None => (rest, None),
        };
        let mut parts = clock.split(':');
        let hours = digits(parts.next().ok_or_else(bad)?).ok_or_else(bad)?;
        let minutes = digits(parts.next().ok_or_else(bad)?).ok_or_else(bad)?;
        let seconds = match parts.next() {
            Some(s) => digits(s).ok_or_else(bad)?,
            None => 0,
        };
        if parts.next().is_some() || hours > 23 || minutes > 59 || seconds > 59 || days > 3650 {
            return Err(bad());
        }
        Ok(Self {
            seconds: days * 86_400 + hours * 3600 + minutes * 60 + seconds,
        })
    }
}

/// 1 or 2 digits (or more for days), nothing else.
fn digits(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 6 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

impl fmt::Display for TimeSpan {
    /// `hh:mm:ss`, or `d.hh:mm:ss` from 24 hours up (the controller's own spelling).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (d, rem) = (self.seconds / 86_400, self.seconds % 86_400);
        let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
        if d > 0 {
            write!(f, "{d}.{h:02}:{m:02}:{s:02}")
        } else {
            write!(f, "{h:02}:{m:02}:{s:02}")
        }
    }
}

// ------------------------------------------------------------------------------ LocalDateTime

/// A date and a time of day with no zone: what is written in a timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalDateTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl LocalDateTime {
    /// Seconds from 1970-01-01 00:00:00 to this date and time *as if it were UTC*.
    pub fn seconds_since_epoch_as_utc(&self) -> i64 {
        days_from_civil(self.year, self.month, self.day) * DAY_SECONDS
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    /// The date and time this many seconds after 1970-01-01 00:00:00 (read as a plain clock).
    /// Anything outside the years 0000 to 9999 (the four digits a timestamp has room for) is
    /// held at the nearest end, so a silly number never gives a wrapped year or a panic.
    pub fn from_seconds_since_epoch(seconds: i64) -> Self {
        let seconds = seconds.clamp(MIN_SECONDS, MAX_SECONDS);
        let days = seconds.div_euclid(DAY_SECONDS);
        let rem = seconds.rem_euclid(DAY_SECONDS);
        let (year, month, day) = civil_from_days(days);
        Self {
            year,
            month,
            day,
            hour: (rem / 3600) as u8,
            minute: (rem % 3600 / 60) as u8,
            second: (rem % 60) as u8,
        }
    }

    /// The day of the week of the date.
    pub fn weekday(&self) -> Weekday {
        // 1970-01-01 was a Thursday.
        let days = days_from_civil(self.year, self.month, self.day);
        Weekday::ALL[(days + 3).rem_euclid(7) as usize]
    }

    /// The time of day as a span since midnight.
    pub fn time_of_day(&self) -> TimeSpan {
        TimeSpan::from_hms(
            u32::from(self.hour),
            u32::from(self.minute),
            u32::from(self.second),
        )
    }
}

impl fmt::Display for LocalDateTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// Days from 1970-01-01 to a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i32, m: u8, d: u8) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day count from 1970-01-01.
fn civil_from_days(z: i64) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    ((y + i64::from(m <= 2)) as i32, m, d)
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

// -------------------------------------------------------------------------------- Timestamp

/// What a timestamp says about its zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneMark {
    /// Nothing after the seconds (`createdDate`, local mode times).
    None,
    /// A `Z`.
    Utc,
    /// An offset such as `+01:00`, in seconds east of UTC.
    Offset(i32),
}

/// A date and time as the controller writes it: the text as it came, the parts, and the zone
/// mark if there was one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timestamp {
    /// Exactly what the controller sent.
    pub text: String,
    /// The date and time as written (not converted).
    pub local: LocalDateTime,
    /// The `Z` or offset after it, if any.
    pub zone: ZoneMark,
}

impl Timestamp {
    /// Parse `yyyy-MM-ddTHH:mm:ss[.fraction][Z|+hh:mm|-hh:mm]`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let bad = || format!("{text:?} is not a time like 2026-11-04T16:49:02+01:00");
        let b = text.as_bytes();
        if b.len() < 19
            || b[4] != b'-'
            || b[7] != b'-'
            || b[10] != b'T'
            || b[13] != b':'
            || b[16] != b':'
        {
            return Err(bad());
        }
        let num = |range: std::ops::Range<usize>| -> Result<u32, String> {
            let s = &text[range];
            if s.bytes().all(|c| c.is_ascii_digit()) {
                s.parse().map_err(|_| bad())
            } else {
                Err(bad())
            }
        };
        // `get` keeps a non-ASCII character in the first 19 bytes from panicking in `num`.
        if !text.is_char_boundary(19) {
            return Err(bad());
        }
        let local = LocalDateTime {
            year: num(0..4)? as i32,
            month: num(5..7)? as u8,
            day: num(8..10)? as u8,
            hour: num(11..13)? as u8,
            minute: num(14..16)? as u8,
            second: num(17..19)? as u8,
        };
        if !(1..=12).contains(&local.month)
            || local.day < 1
            || local.day > days_in_month(local.year, local.month)
            || local.hour > 23
            || local.minute > 59
            || local.second > 59
        {
            return Err(bad());
        }
        let mut rest = &text[19..];
        if let Some(frac) = rest.strip_prefix('.') {
            let n = frac.bytes().take_while(u8::is_ascii_digit).count();
            if n == 0 {
                return Err(bad());
            }
            rest = &frac[n..];
        }
        let zone = match rest {
            "" => ZoneMark::None,
            "Z" => ZoneMark::Utc,
            r if r.len() == 6
                && (r.starts_with('+') || r.starts_with('-'))
                && r.as_bytes()[3] == b':'
                && r[1..3].bytes().all(|c| c.is_ascii_digit())
                && r[4..6].bytes().all(|c| c.is_ascii_digit()) =>
            {
                let (h, m) = (
                    r[1..3].parse::<i32>().unwrap_or(99),
                    r[4..6].parse::<i32>().unwrap_or(99),
                );
                if h > 23 || m > 59 {
                    return Err(bad());
                }
                let secs = h * 3600 + m * 60;
                ZoneMark::Offset(if r.starts_with('-') { -secs } else { secs })
            }
            _ => return Err(bad()),
        };
        Ok(Self {
            text: text.to_owned(),
            local,
            zone,
        })
    }

    /// The time as seconds since 1970-01-01 UTC. A timestamp with no zone is read as UTC (as the
    /// reference does).
    pub fn unix_seconds(&self) -> i64 {
        let offset = match self.zone {
            ZoneMark::Offset(s) => i64::from(s),
            _ => 0,
        };
        self.local.seconds_since_epoch_as_utc() - offset
    }

    /// A timestamp for this many seconds since the epoch, written with this offset (seconds east of
    /// UTC; 0 gives `Z`). Used by stand-ins and tests.
    pub fn from_unix_seconds(unix: i64, offset_seconds: i32) -> Self {
        let local = LocalDateTime::from_seconds_since_epoch(unix + i64::from(offset_seconds));
        let (zone, suffix) = if offset_seconds == 0 {
            (ZoneMark::Utc, "Z".to_owned())
        } else {
            let a = offset_seconds.unsigned_abs();
            let sign = if offset_seconds < 0 { '-' } else { '+' };
            (
                ZoneMark::Offset(offset_seconds),
                format!("{sign}{:02}:{:02}", a / 3600, a % 3600 / 60),
            )
        };
        Self {
            text: format!("{local}{suffix}"),
            local,
            zone,
        }
    }

    /// `true` if the controller means "no date": the app treats anything outside 1970 to 2099
    /// as none (`2099-12-31T23:59:59` is the controller's "no end").
    pub fn is_no_date(&self) -> bool {
        self.local.year < 1970 || self.local.year >= 2099
    }

    /// The day of the week of the written date.
    pub fn weekday(&self) -> Weekday {
        self.local.weekday()
    }

    /// The written time of day.
    pub fn time_of_day(&self) -> TimeSpan {
        self.local.time_of_day()
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

// ------------------------------------------------------------------------------ summer time

/// The first moment after `from_unix`, and not after `to_unix`, at which the European Union's
/// summer time starts or ends (01:00 UTC on the last Sunday of March and of October), or `None`.
///
/// A controller that writes its times as local time with a fixed `+01:00` may or may not
/// change that offset in the spring. A planned time is converted with
/// the offset *now* (the reference does the same, `cc_time.py:55`), so a time after the change
/// would be an hour off if the controller does change it. The caller refuses such a time rather
/// than guess. The rule is the EU's; a controller elsewhere (another rule, or none) is refused
/// across these dates too.
pub fn eu_summer_time_change_between(from_unix: i64, to_unix: i64) -> Option<i64> {
    if to_unix <= from_unix {
        return None;
    }
    let year_of = |unix: i64| LocalDateTime::from_seconds_since_epoch(unix).year;
    let (first, last) = (year_of(from_unix), year_of(to_unix));
    if last.saturating_sub(first) > 50 {
        // Far beyond any plan; do not loop for ever on a silly number.
        return Some(from_unix.saturating_add(1));
    }
    for year in first..=last {
        for month in [3u8, 10] {
            let dim = days_in_month(year, month);
            let days = days_from_civil(year, month, dim);
            // Monday = 0 ... Sunday = 6; 1970-01-01 (day 0) was a Thursday.
            let weekday = (days + 3).rem_euclid(7);
            let last_sunday = days - (weekday + 1) % 7;
            let moment = last_sunday * DAY_SECONDS + 3600;
            if moment > from_unix && moment <= to_unix {
                return Some(moment);
            }
        }
    }
    None
}

// -------------------------------------------------------------------------------- ClockOffset

/// How far the controller's clock is from the real time, in seconds. **Positive: the
/// controller is fast.** (For example 18 minutes fast.)
///
/// The times in house modes run on the controller's clock, so a pause "until 22:12" sent without
/// correcting for this ends early. Measured from `systemTime` and a "now" the caller supplies,
/// to the second (the controller's clock has no fraction and `now` is cut to whole seconds, so
/// it is exact to about a second, plus the time the answer took to arrive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockOffset {
    seconds: i64,
}

impl ClockOffset {
    /// The reference ignores a difference above one hour (a wrong or stale clock, not drift).
    pub const MAX_PLAUSIBLE_SECONDS: i64 = 3600;

    /// An offset of this many seconds (positive: controller fast).
    pub const fn from_seconds(seconds: i64) -> Self {
        Self { seconds }
    }

    /// From two readings of the same moment, as seconds since the epoch.
    pub fn from_unix(controller_now: i64, real_now: i64) -> Self {
        Self {
            seconds: controller_now.saturating_sub(real_now),
        }
    }

    /// Measure it: `system_time` is the controller's `systemTime`, `now` the real time at which
    /// it was read. `None` if `now` is before 1970. A `systemTime` without a zone is read as UTC.
    pub fn measure(system_time: &Timestamp, now: SystemTime) -> Option<Self> {
        let real = i64::try_from(now.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
        Some(Self::from_unix(system_time.unix_seconds(), real))
    }

    /// Seconds the controller is ahead (negative: behind).
    pub const fn seconds(self) -> i64 {
        self.seconds
    }

    /// Is the controller ahead?
    pub const fn is_fast(self) -> bool {
        self.seconds > 0
    }

    /// Is it within an hour (a believable drift)?
    pub const fn is_plausible(self) -> bool {
        self.seconds.unsigned_abs() <= Self::MAX_PLAUSIBLE_SECONDS as u64
    }

    /// Rounded to whole minutes, as the reference does (`cc_time.py:36`). A tie (exactly 30 s)
    /// goes away from zero here; Python's `round` goes to the even minute, so the two differ by a
    /// minute on an offset of exactly 30 s, 1 min 30 s, ... which does not matter for a heating plan.
    pub fn rounded_to_minutes(self) -> Self {
        let half = if self.seconds >= 0 { 30 } else { -30 };
        Self {
            seconds: self.seconds.saturating_add(half) / 60 * 60,
        }
    }

    /// A time on the controller's clock, as the real time it happens at (seconds since epoch).
    pub const fn to_real_unix(self, controller_unix: i64) -> i64 {
        controller_unix.saturating_sub(self.seconds)
    }

    /// A real time, as the time the controller's clock shows then (seconds since epoch).
    pub const fn to_controller_unix(self, real_unix: i64) -> i64 {
        real_unix.saturating_add(self.seconds)
    }
}

impl fmt::Display for ClockOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.seconds.unsigned_abs();
        let (m, sec) = (s / 60, s % 60);
        let how = if self.seconds > 0 {
            "fast"
        } else if self.seconds < 0 {
            "slow"
        } else {
            "right"
        };
        write!(f, "{m} min {sec} s {how}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn time_spans() {
        assert_eq!(TimeSpan::parse("06:30:00").unwrap().as_seconds(), 23_400);
        let day = TimeSpan::parse("1.00:00:00").unwrap();
        assert_eq!(day, TimeSpan::DAY);
        assert_eq!(day.days(), 1);
        assert_eq!(day.to_string(), "1.00:00:00");
        assert_eq!(
            TimeSpan::parse("1.08:20:45").unwrap().as_seconds(),
            86_400 + 30_045
        );
        assert_eq!(TimeSpan::parse("22:30").unwrap().to_string(), "22:30:00");
        assert_eq!(TimeSpan::parse("00:00:07.5").unwrap().as_seconds(), 7);
        assert_eq!(
            TimeSpan::parse("12.01:02:03.25").unwrap().to_string(),
            "12.01:02:03"
        );
        for bad in [
            "",
            "6",
            "aa:bb",
            "24:00:00",
            "12:60:00",
            "12:00:60",
            "-1:00:00",
            "1:2:3:4",
            "1.",
            ".5",
            "1.00:00:00.x",
            "1 .00:00:00",
        ] {
            assert!(TimeSpan::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn timestamps_and_zones() {
        let t = Timestamp::parse("2026-11-04T16:49:02+01:00").unwrap();
        assert_eq!(t.zone, ZoneMark::Offset(3600));
        assert_eq!(t.local.hour, 16);
        assert_eq!(t.text, "2026-11-04T16:49:02+01:00");
        // 15:49:02 UTC
        let u = Timestamp::parse("2026-11-04T15:49:02Z").unwrap();
        assert_eq!(u.zone, ZoneMark::Utc);
        assert_eq!(t.unix_seconds(), u.unix_seconds());
        assert_eq!(u.unix_seconds(), 1_793_807_342);
        let created = Timestamp::parse("2026-10-28T03:58:07").unwrap();
        assert_eq!(created.zone, ZoneMark::None);
        assert_eq!(
            Timestamp::parse("2026-11-04T09:00:00-05:30").unwrap().zone,
            ZoneMark::Offset(-19_800)
        );
        assert_eq!(
            Timestamp::parse("2026-11-04T09:00:00.123Z").unwrap().zone,
            ZoneMark::Utc
        );
        for bad in [
            "",
            "2026-11-04",
            "2026-13-16T00:00:00",
            "2026-02-30T00:00:00",
            "2026-11-04T24:00:00",
            "2026-11-04T16:49:02+0100",
            "2026-11-04T16:49:02X",
            "2026-11-04 16:49:02",
            "2026-11-04T16:49:0é",
            "2026-11-04T16:49:02.",
        ] {
            assert!(Timestamp::parse(bad).is_err(), "{bad:?}");
        }
        assert!(Timestamp::parse("2024-02-29T00:00:00").is_ok());
        assert!(Timestamp::parse("2026-02-29T00:00:00").is_err());
    }

    #[test]
    fn calendar_arithmetic() {
        // A Wednesday, a Thursday (1970-01-01) and a Tuesday (2000-02-29).
        assert_eq!(
            Timestamp::parse("2026-11-04T00:00:00").unwrap().weekday(),
            Weekday::Wednesday
        );
        assert_eq!(
            Timestamp::parse("1970-01-01T00:00:00").unwrap().weekday(),
            Weekday::Thursday
        );
        assert_eq!(
            Timestamp::parse("2000-02-29T12:00:00").unwrap().weekday(),
            Weekday::Tuesday
        );
        assert_eq!(
            Timestamp::parse("1970-01-01T00:00:00Z")
                .unwrap()
                .unix_seconds(),
            0
        );
        for unix in [0i64, 86_399, 951_782_400, 1_793_807_342, -86_400] {
            let t = Timestamp::from_unix_seconds(unix, 3600);
            assert_eq!(t.unix_seconds(), unix);
            assert_eq!(Timestamp::parse(&t.text).unwrap(), t);
        }
        assert_eq!(
            Timestamp::from_unix_seconds(0, 0).text,
            "1970-01-01T00:00:00Z"
        );
        assert_eq!(
            Timestamp::from_unix_seconds(0, -5400).text,
            "1969-12-31T22:30:00-01:30"
        );
        assert!(
            Timestamp::parse("2099-12-31T23:59:59")
                .unwrap()
                .is_no_date()
        );
        assert!(
            Timestamp::parse("1969-12-31T23:59:59")
                .unwrap()
                .is_no_date()
        );
        assert!(
            !Timestamp::parse("2026-11-04T16:49:02")
                .unwrap()
                .is_no_date()
        );
    }

    #[test]
    fn a_clock_ten_minutes_fast() {
        // A `systemTime` of 16:49:02+01:00 while the real time is
        // 15:39:02 UTC.
        let system_time = Timestamp::parse("2026-11-04T16:49:02+01:00").unwrap();
        let now = UNIX_EPOCH
            + Duration::from_secs(
                Timestamp::parse("2026-11-04T15:39:02Z")
                    .unwrap()
                    .unix_seconds() as u64,
            );
        let offset = ClockOffset::measure(&system_time, now).unwrap();
        assert_eq!(offset.seconds(), 10 * 60);
        assert!(offset.is_fast());
        assert!(offset.is_plausible());
        assert_eq!(offset.to_string(), "10 min 0 s fast");
        assert_eq!(offset.rounded_to_minutes().seconds(), 10 * 60);
        assert_eq!(
            ClockOffset::from_seconds(10 * 60 + 45)
                .rounded_to_minutes()
                .seconds(),
            11 * 60
        );
        // A pause "until 22:12 on the controller's clock" is really 22:02:00.
        let end = Timestamp::parse("2026-11-04T22:12:00Z")
            .unwrap()
            .unix_seconds();
        assert_eq!(offset.to_real_unix(end), end - 600);
        assert_eq!(offset.to_controller_unix(offset.to_real_unix(end)), end);
        // Slow, and off by a day (not plausible).
        assert_eq!(
            ClockOffset::from_unix(100, 160).to_string(),
            "1 min 0 s slow"
        );
        assert!(!ClockOffset::from_seconds(86_400).is_plausible());
        // A time before 1970 cannot be a "now".
        assert_eq!(
            ClockOffset::measure(&system_time, UNIX_EPOCH - Duration::from_secs(1)),
            None
        );
        // A systemTime with no zone is read as UTC.
        let naive = Timestamp::parse("2026-11-04T15:49:02").unwrap();
        assert_eq!(ClockOffset::measure(&naive, now).unwrap().seconds(), 600);
    }

    #[test]
    fn calendar_edges_leap_years_month_ends_and_odd_offsets() {
        // Every day boundary of a leap year and a century year round-trips through seconds.
        for (y, m, d, unix) in [
            (2024, 2, 29, 1_709_164_800i64),
            (2024, 3, 1, 1_709_251_200),
            (2000, 2, 29, 951_782_400),
            (2000, 12, 31, 978_220_800),
            (2100, 2, 28, 4_107_456_000),
            (2100, 3, 1, 4_107_542_400),
            (1970, 1, 1, 0),
            (1969, 12, 31, -86_400),
            (1900, 3, 1, -2_203_891_200),
        ] {
            let t = Timestamp::parse(&format!("{y:04}-{m:02}-{d:02}T00:00:00Z")).unwrap();
            assert_eq!(t.unix_seconds(), unix, "{y}-{m}-{d}");
            assert_eq!(Timestamp::from_unix_seconds(unix, 0).text, t.text);
        }
        assert!(
            Timestamp::parse("2100-02-29T00:00:00").is_err(),
            "2100 is no leap year"
        );
        assert!(Timestamp::parse("2000-02-29T00:00:00").is_ok());
        assert!(Timestamp::parse("2026-04-31T00:00:00").is_err());
        assert!(Timestamp::parse("2026-12-31T23:59:59").is_ok());
        // Every second of one day and the rollover to the next month, year and leap day.
        for unix in (0..2 * 86_400)
            .step_by(997)
            .map(|s| 1_709_164_800 - 86_400 + s as i64)
        {
            let t = Timestamp::from_unix_seconds(unix, 0);
            assert_eq!(Timestamp::parse(&t.text).unwrap().unix_seconds(), unix);
        }
        assert_eq!(
            Timestamp::from_unix_seconds(1_709_164_799, 0).text,
            "2024-02-28T23:59:59Z"
        );
        // Offsets: -03:30, +05:45, +14:00, Z; the same instant in each.
        let utc = Timestamp::parse("2026-11-04T12:00:00Z")
            .unwrap()
            .unix_seconds();
        for (text, offset) in [
            ("2026-11-04T08:30:00-03:30", -12_600),
            ("2026-11-04T17:45:00+05:45", 20_700),
            ("2026-11-05T02:00:00+14:00", 50_400),
        ] {
            let t = Timestamp::parse(text).unwrap();
            assert_eq!(t.zone, ZoneMark::Offset(offset), "{text}");
            assert_eq!(t.unix_seconds(), utc, "{text}");
            assert_eq!(Timestamp::from_unix_seconds(utc, offset).text, text);
        }
        for bad in [
            "2026-11-04T12:00:00+24:00",
            "2026-11-04T12:00:00+01:60",
            "2026-11-04T12:00:00+1:00",
        ] {
            assert!(Timestamp::parse(bad).is_err(), "{bad}");
        }
        // A day span can be written back and read, and 24 hours is the end of a day, not 24:00:00.
        assert_eq!(TimeSpan::from_hms(24, 0, 0), TimeSpan::DAY);
        assert_eq!(TimeSpan::from_hms(24, 0, 0).to_string(), "1.00:00:00");
        assert!(TimeSpan::parse("24:00:00").is_err());
        assert_eq!(
            TimeSpan::from_hms(u32::MAX, u32::MAX, u32::MAX).as_seconds(),
            u32::MAX
        );
    }

    #[test]
    fn silly_numbers_never_panic_or_wrap() {
        // The extremes of what a timestamp can hold, and far beyond.
        for unix in [i64::MIN, i64::MAX, -62_167_219_201, 253_402_300_800] {
            let t = Timestamp::from_unix_seconds(unix, 0);
            assert!(Timestamp::parse(&t.text).is_ok(), "{unix}: {}", t.text);
        }
        assert_eq!(
            Timestamp::from_unix_seconds(i64::MAX, 0).text,
            "9999-12-31T23:59:59Z"
        );
        assert_eq!(
            Timestamp::from_unix_seconds(i64::MIN, 0).text,
            "0000-01-01T00:00:00Z"
        );
        // The most negative offset must not overflow in `abs`.
        let _ = Timestamp::from_unix_seconds(0, i32::MIN);
        let _ = Timestamp::from_unix_seconds(0, i32::MAX);
        let huge = ClockOffset::from_seconds(i64::MAX);
        let _ = (
            huge.to_real_unix(i64::MIN),
            huge.to_controller_unix(i64::MAX),
        );
        let _ = ClockOffset::from_seconds(i64::MIN).to_string();
        assert!(!ClockOffset::from_seconds(i64::MIN).is_plausible());
        let _ = ClockOffset::from_unix(i64::MIN, i64::MAX);
        let _ = ClockOffset::from_seconds(i64::MAX).rounded_to_minutes();
    }

    #[test]
    fn european_summer_time_changes_are_found() {
        let utc = |t: &str| Timestamp::parse(t).unwrap().unix_seconds();
        // 2027: summer time starts on Sunday 28 March at 01:00 UTC, ends on Sunday 31 October.
        let start = utc("2027-03-28T01:00:00Z");
        let end = utc("2027-10-31T01:00:00Z");
        let now = utc("2026-11-04T15:39:02Z");
        assert_eq!(
            eu_summer_time_change_between(now, utc("2027-06-01T00:00:00Z")),
            Some(start)
        );
        assert_eq!(
            eu_summer_time_change_between(now, utc("2027-03-28T00:59:59Z")),
            None
        );
        assert_eq!(eu_summer_time_change_between(now, start), Some(start));
        assert_eq!(
            eu_summer_time_change_between(start, utc("2027-10-30T00:00:00Z")),
            None,
            "the change itself is not after itself"
        );
        assert_eq!(
            eu_summer_time_change_between(start, utc("2027-12-01T00:00:00Z")),
            Some(end)
        );
        // Across new year and across midnight: nothing changes in winter.
        assert_eq!(
            eu_summer_time_change_between(utc("2026-12-31T23:00:00Z"), utc("2027-01-01T01:00:00Z")),
            None
        );
        // 2026 itself: the October change is past, the March one is in 2027; 2028 starts on 26 March.
        assert_eq!(
            eu_summer_time_change_between(utc("2028-01-01T00:00:00Z"), utc("2028-04-01T00:00:00Z")),
            Some(utc("2028-03-26T01:00:00Z"))
        );
        // Backwards or equal, and silly numbers, do not loop or panic.
        assert_eq!(eu_summer_time_change_between(10, 10), None);
        assert_eq!(eu_summer_time_change_between(10, 5), None);
        assert!(eu_summer_time_change_between(0, i64::MAX).is_some());
        assert!(eu_summer_time_change_between(i64::MIN, i64::MAX).is_some());
    }

    #[test]
    fn negative_offsets_round_and_convert_the_other_way() {
        // A slow clock: the controller shows 15:37:00 when it is really 15:39:02 (2 min 2 s slow).
        let slow = ClockOffset::from_seconds(-122);
        assert!(!slow.is_fast() && slow.is_plausible());
        assert_eq!(slow.to_string(), "2 min 2 s slow");
        assert_eq!(slow.rounded_to_minutes().seconds(), -120);
        assert_eq!(
            ClockOffset::from_seconds(-150)
                .rounded_to_minutes()
                .seconds(),
            -180
        );
        assert_eq!(
            ClockOffset::from_seconds(150)
                .rounded_to_minutes()
                .seconds(),
            180
        );
        assert_eq!(
            ClockOffset::from_seconds(29).rounded_to_minutes().seconds(),
            0
        );
        assert_eq!(
            ClockOffset::from_seconds(-29)
                .rounded_to_minutes()
                .seconds(),
            0
        );
        assert_eq!(slow.to_controller_unix(1000), 878);
        assert_eq!(slow.to_real_unix(878), 1000);
        assert!(ClockOffset::from_seconds(3600).is_plausible());
        assert!(!ClockOffset::from_seconds(3601).is_plausible());
        assert!(!ClockOffset::from_seconds(-3601).is_plausible());
    }

    #[test]
    fn odd_text_never_panics() {
        // A multi-byte character at every position of a good timestamp and span, in place of one
        // character and as an insertion: an error or a value, never a panic.
        for good in [
            "2026-11-04T16:49:02+01:00",
            "2026-11-04T16:49:02.5Z",
            "1.08:20:45",
        ] {
            let chars: Vec<char> = good.chars().collect();
            for i in 0..=chars.len() {
                for odd in ['\u{e9}', '\u{65e5}', '\u{1f600}', '\u{0}'] {
                    let mut inserted = chars.clone();
                    inserted.insert(i, odd);
                    let _ = Timestamp::parse(&inserted.iter().collect::<String>());
                    let _ = TimeSpan::parse(&inserted.iter().collect::<String>());
                    if i < chars.len() {
                        let mut replaced = chars.clone();
                        replaced[i] = odd;
                        let _ = Timestamp::parse(&replaced.iter().collect::<String>());
                        let _ = TimeSpan::parse(&replaced.iter().collect::<String>());
                    }
                }
            }
            for cut in 0..good.len() {
                let _ = Timestamp::parse(&good[..cut]);
                let _ = TimeSpan::parse(&good[..cut]);
            }
        }
        assert!(
            TimeSpan::parse("1\u{660}:00:00").is_err(),
            "an Arabic-Indic digit is not a digit"
        );
        assert!(TimeSpan::parse("99999999999999999999.00:00:00").is_err());
        assert!(TimeSpan::parse("4000.00:00:00").is_err());
    }
}
