//! The weekly heating schedule in Home Assistant: readable and editable.
//!
//! Each **zone** has a weekly schedule at the controller (the rooms in it share that one
//! schedule), and so has **each room outside a zone**. Each of them is a "schedule owner" and
//! gets, the zone on the house's device with `<P>` = `<zone name> zone` (`Living zone`), a room on
//! its own device `<DEVICE_NAME> <room>` with no `<P>` (the device's name comes first):
//!
//! | Name | Kind | Meaning |
//! |---|---|---|
//! | `<P> weekdays` | text (config) | the at-home periods of Monday to Friday when all five days are the same, else `varies by day`; setting it writes all five days in one request |
//! | `<P> weekend` | text (config) | the same for Saturday and Sunday |
//! | `<P> Monday` ... `<P> Sunday` | text (config) | the at-home periods of that day; setting it writes that one day |
//! | `<P> schedule` | sensor | what the schedule says now and until when, in words |
//!
//! The controller takes writes for the living zone only: a text set for another zone is refused.
//!
//! # Topics and ids
//!
//! Unique ids are `danfoss_link_<suffix>`, object ids `danfoss_<suffix>`. For a zone the suffix
//! is `<zone>_zone_<group>` (`living_zone_weekdays`, `living_zone_monday`, `living_zone_schedule`,
//! where `<zone>` is the slug of the zone's name) and the topics are `danfoss/_system/<suffix>`
//! (commands: the same with `/set`; the sensor's attributes:
//! `danfoss/_system/living_zone_schedule_attributes`). For a room the suffix is `<room>_<group>` /
//! `<room>_schedule`, the state and command topics `danfoss/<room>/schedule_<group>` (`.../set`),
//! the sensor's `danfoss/<room>/schedule` and `.../schedule_attributes`.
//!
//! # What a day looks like
//!
//! Only the at-home periods are written, as `HH:MM-HH:MM` joined with `, `, in order:
//! `06:00-08:00, 16:00-22:00`. Everything else in the day is Away. The end of the day is `24:00`.
//! A day with no at-home period is `away`; a whole day at home is `00:00-24:00`. A day that holds a
//! state other than at home / away, or that is not a proper day, is `not readable` (a write to it is
//! still allowed: it replaces the whole day). A group (weekdays, weekend) shows the common value
//! when its days are all the same, else `varies by day`.
//!
//! # What may be typed
//!
//! Spelled loosely, shown tidily: periods are separated by `,`, `;` or the word `and`; the two
//! ends of a period by `-`, `–`, `—` or `to`; spaces anywhere; a time is `5`, `05`, `5:00`, `05:00`,
//! `05.00` or `0500` (`24:00`, `24` only as an end; three digits like `530` are refused as
//! ambiguous). `away`, `none` and `-` mean no at-home period,
//! `home` and `all day` mean `00:00-24:00`. Refused (nothing is sent, "Last command" says
//! `refused` and why): an empty text, anything unreadable (the bridge's own `varies by day` and
//! `not readable` too), a time that is not on a quarter hour, a period that ends at or before its
//! start, overlapping periods and more than three at-home periods in a day. Periods that touch
//! (`05:00-08:00, 08:00-10:00`) are one.
//!
//! The rest of the rules (the quarter hours of the controller's grid, a day from 00:00 to 24:00
//! with no gap, only the states a room may have) are the client's own and are applied to the day
//! that is built, in the one write path ([`super::controls`]). Only the days that are set are
//! sent.
//!
//! # The sensor `<P> schedule`
//!
//! State: `At home until 22:00`, `Away until 16:00`, `Away until tomorrow 06:00`, `At home until
//! Sat 22:00` (`next Sat` when that is the same weekday a week on), `At home all week` or `Away all
//! week` (no change in the next seven days), `not readable`. Attributes: `now` (`at home` or
//! `away`), `today` (today's day in the text above) and `until` (ISO 8601, UTC, of the next
//! change; absent when there is none). It describes the schedule only: it does not look at Manual,
//! a pause or a vacation.
//!
//! **Which clock.** The controller decides which period it is in by *its own* clock, which can be
//! minutes off the real time. So "now" is the controller's clock: its `systemTime` as last read
//! (it carries the zone as well, so no time zone is guessed here), moved on by the time that has
//! passed since that read on the program's own monotonic clock. The offset to the real time
//! ([`danfoss_link::model::ClockOffset`]) is used only for the one thing that is a real moment,
//! the `until` attribute (so it agrees with the `House mode ends` sensor, which is real time as
//! well); the words are the controller's times, as the schedule entities show them.
//!
//! # Availability
//!
//! As for the other controls: the bridge status topic and a topic of the read each depends on:
//! `danfoss/_system/online/zone_schedule` (the living zone's schedule; another zone's is
//! `zone_schedule_<zone>`; read every hour and kept for three hours) or
//! `.../online/schedule_<room>` (the room's), and for the sensor `.../online/zone_schedule_now`
//! (`zone_schedule_now_<zone>`) or `.../online/schedule_now_<room>`, which also needs the
//! controller's clock to have been read lately. A schedule that has not been read is unavailable
//! and shows no value.

use danfoss_link::control::Write;
use danfoss_link::model::{
    DaySchedule, LocalDateTime, Period, PeriodState, TimeSpan, Timestamp, WeekSchedule, Weekday,
    ZoneMark,
};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::bridge::Snapshot;
use super::controls::Wanted;
use super::house::{HouseView, SLOW_STALE_AFTER, utc_text};
use super::ids::{Naming, RoomIds, slug};
use super::live_controls::{self, Inputs, LIVING};
use super::live_house::{Item, Look, PLAIN, Place, config, is_fresh};

/// What a person is told to write.
pub const EXAMPLE: &str = "06:00-08:00, 16:00-22:00";

/// The most at-home periods one day may have.
pub const MAX_PERIODS: usize = 3;

/// What a group shows when its days are not all the same.
pub const VARIES: &str = "varies by day";
/// What a day shows when it is not one the entities can say.
pub const NOT_READABLE: &str = "not readable";

const MINUTES_PER_DAY: u32 = 24 * 60;
const SECONDS_PER_DAY: i64 = 86_400;

// ---------------------------------------------------------------------------------- the groups

/// A set of days that one entity writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// Monday to Friday, in one request.
    Weekdays,
    /// Saturday and Sunday.
    Weekend,
    Day(Weekday),
}

impl Group {
    /// The nine entities of an owner, in the order they are declared.
    pub const ALL: [Group; 9] = [
        Group::Weekdays,
        Group::Weekend,
        Group::Day(Weekday::Monday),
        Group::Day(Weekday::Tuesday),
        Group::Day(Weekday::Wednesday),
        Group::Day(Weekday::Thursday),
        Group::Day(Weekday::Friday),
        Group::Day(Weekday::Saturday),
        Group::Day(Weekday::Sunday),
    ];

    /// Lower case, for topics and ids.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Weekdays => "weekdays",
            Self::Weekend => "weekend",
            Self::Day(day) => day.key(),
        }
    }

    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "weekdays" => Some(Self::Weekdays),
            "weekend" => Some(Self::Weekend),
            other => Weekday::from_key(other)
                .filter(|day| day.key() == other)
                .map(Self::Day),
        }
    }

    /// How it is written in a name and in a sentence: `weekdays`, `weekend`, `Monday`.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Weekdays | Self::Weekend => self.key().to_owned(),
            Self::Day(day) => capital(day.key()),
        }
    }

    /// The days, Monday first.
    #[must_use]
    pub fn days(self) -> Vec<Weekday> {
        match self {
            Self::Weekdays => Weekday::ALL[..5].to_vec(),
            Self::Weekend => Weekday::ALL[5..].to_vec(),
            Self::Day(day) => vec![day],
        }
    }
}

fn capital(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// `Monday` (long) or `Mon`, for the words of a sentence.
#[must_use]
pub fn short_day_name(day: Weekday, long: bool) -> String {
    if long {
        capital(day.key())
    } else {
        short_day(day).to_owned()
    }
}

/// `Mon`, `Tue`, ...
fn short_day(day: Weekday) -> &'static str {
    match day {
        Weekday::Monday => "Mon",
        Weekday::Tuesday => "Tue",
        Weekday::Wednesday => "Wed",
        Weekday::Thursday => "Thu",
        Weekday::Friday => "Fri",
        Weekday::Saturday => "Sat",
        Weekday::Sunday => "Sun",
    }
}

// ---------------------------------------------------------------------------------- the owners

/// Whose schedule: a zone's (by the slug of its name, `living`), or a room's (by the slug of its
/// name).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum OwnerKey {
    Zone(String),
    Room(String),
}

/// What a command topic names: one day or group of one owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleTarget {
    pub owner: OwnerKey,
    pub group: Group,
}

impl OwnerKey {
    /// The living zone's key.
    #[must_use]
    pub fn living_zone() -> Self {
        Self::Zone(LIVING.to_owned())
    }

    /// The part of an object id before the group: `living_zone` or the room's slug.
    pub(super) fn suffix_base(&self) -> String {
        match self {
            Self::Zone(zone) => format!("{zone}_zone"),
            Self::Room(slug) => slug.clone(),
        }
    }

    /// `danfoss/_system/living_zone_monday`, `danfoss/<room>/schedule_monday`.
    #[must_use]
    pub fn group_topic(&self, naming: &Naming, group: Group) -> String {
        match self {
            Self::Zone(_) => {
                naming.system_topic(&format!("{}_{}", self.suffix_base(), group.key()))
            }
            Self::Room(slug) => naming.room_topic(slug, &format!("schedule_{}", group.key())),
        }
    }

    fn sensor_topic(&self, naming: &Naming) -> String {
        match self {
            Self::Zone(_) => naming.system_topic(&format!("{}_schedule", self.suffix_base())),
            Self::Room(slug) => naming.room_topic(slug, "schedule"),
        }
    }

    fn attributes_topic(&self, naming: &Naming) -> String {
        format!("{}_attributes", self.sensor_topic(naming))
    }

    /// The object id of a group's entity (with `danfoss_`).
    #[must_use]
    pub fn group_object_id(&self, group: Group) -> String {
        format!("danfoss_{}_{}", self.suffix_base(), group.key())
    }

    /// The object id of the sensor.
    #[must_use]
    pub fn sensor_object_id(&self) -> String {
        format!("danfoss_{}_schedule", self.suffix_base())
    }

    pub(super) fn online(&self) -> String {
        match self {
            Self::Zone(zone) if zone == LIVING => "zone_schedule".to_owned(),
            Self::Zone(zone) => format!("zone_schedule_{zone}"),
            Self::Room(slug) => format!("schedule_{slug}"),
        }
    }

    fn online_now(&self) -> String {
        match self {
            Self::Zone(zone) if zone == LIVING => "zone_schedule_now".to_owned(),
            Self::Zone(zone) => format!("zone_schedule_now_{zone}"),
            Self::Room(slug) => format!("schedule_now_{slug}"),
        }
    }

    /// The object ids (with `danfoss_`) that show these days: the groups that hold one of them,
    /// the days themselves and the sensor.
    #[must_use]
    pub fn object_ids_for(&self, days: &[Weekday]) -> Vec<String> {
        let mut out = Vec::new();
        for group in Group::ALL {
            let touched = group.days().iter().any(|d| days.contains(d));
            if touched {
                out.push(self.group_object_id(group));
            }
        }
        out.push(self.sensor_object_id());
        out
    }
}

/// `danfoss/_system/<second>/set` (the first part is `_system`) or `danfoss/<first>/<second>/set`:
/// a schedule command?
#[must_use]
pub fn parse_topic(first: &str, second: &str) -> Option<ScheduleTarget> {
    if first == "_system" {
        let at = second.rfind("_zone_")?;
        let (zone, group) = (&second[..at], &second[at + "_zone_".len()..]);
        if zone.is_empty() {
            return None;
        }
        return Some(ScheduleTarget {
            owner: OwnerKey::Zone(zone.to_owned()),
            group: Group::from_key(group)?,
        });
    }
    let group = Group::from_key(second.strip_prefix("schedule_")?)?;
    Some(ScheduleTarget {
        owner: OwnerKey::Room(first.to_owned()),
        group,
    })
}

// ------------------------------------------------------------------------------ days as text

/// At-home periods of a day in minutes from midnight: sorted, apart from each other, each with
/// `start < end <= 1440`.
type Periods = Vec<(u32, u32)>;

fn hhmm(minutes: u32) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// `away`, or `06:00-08:00, 16:00-22:00`.
#[must_use]
pub fn format_periods(periods: &[(u32, u32)]) -> String {
    if periods.is_empty() {
        return "away".to_owned();
    }
    periods
        .iter()
        .map(|(start, end)| format!("{}-{}", hhmm(*start), hhmm(*end)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The at-home periods of a day as the controller has it, or `None` when the day is not one that
/// can be said in them (a state other than at home or away, a gap, a period off the whole minute,
/// not a proper day). Neighbouring at-home periods are one.
#[must_use]
pub fn day_periods(day: &DaySchedule) -> Option<Periods> {
    if !day.validate(&PeriodState::room_states()).is_empty() {
        return None;
    }
    let mut out: Periods = Vec::new();
    for period in &day.periods {
        let (start, end) = (period.start.as_seconds(), period.end.as_seconds());
        if start % 60 != 0 || end % 60 != 0 {
            return None;
        }
        if period.state == PeriodState::AtHome {
            let (start, end) = (start / 60, end / 60);
            match out.last_mut() {
                Some(last) if last.1 == start => last.1 = end,
                _ => out.push((start, end)),
            }
        }
    }
    Some(out)
}

/// What a day shows.
#[must_use]
pub fn day_text(day: &DaySchedule) -> String {
    day_periods(day).map_or_else(|| NOT_READABLE.to_owned(), |p| format_periods(&p))
}

/// What a group shows: the common value of its days, else `varies by day`.
#[must_use]
pub fn group_state(week: &WeekSchedule, group: Group) -> String {
    let texts: Vec<String> = group
        .days()
        .into_iter()
        .map(|day| day_text(week.day(day)))
        .collect();
    match texts.split_first() {
        Some((first, rest)) if rest.iter().all(|t| t == first) => first.clone(),
        _ => VARIES.to_owned(),
    }
}

/// A whole day for these at-home periods: Away in every gap, from 00:00 to 24:00.
#[must_use]
pub fn build_day(periods: &[(u32, u32)]) -> DaySchedule {
    let span = |minutes: u32| TimeSpan::from_seconds(minutes * 60);
    let mut out = Vec::new();
    let mut cursor = 0;
    for (start, end) in periods {
        if *start > cursor {
            out.push(Period::new(span(cursor), span(*start), PeriodState::Away));
        }
        out.push(Period::new(span(*start), span(*end), PeriodState::AtHome));
        cursor = *end;
    }
    if cursor < MINUTES_PER_DAY {
        out.push(Period::new(
            span(cursor),
            span(MINUTES_PER_DAY),
            PeriodState::Away,
        ));
    }
    DaySchedule::from_periods(out)
}

// -------------------------------------------------------------------------- text to a day

/// At most this much of what somebody typed is repeated in a sentence.
fn quoted(part: &str) -> String {
    let mut text: String = part.chars().take(30).collect();
    if part.chars().count() > 30 {
        text.push_str("...");
    }
    format!("`{text}`")
}

fn refuse(problem: &str) -> String {
    format!("{problem} Write the at-home periods like {EXAMPLE}, or `away` for none.")
}

/// A time: `5`, `05` (hours), `5:00`, `05:00`, `5.00`, `05.00` (the dot as Danish clocks write
/// it) or `0500`; `24` and `24:00` only as an end. On a quarter hour. Minutes from midnight. A
/// three-digit time (`530`) is not accepted: `100-200` could mean 1:00-2:00 or 10:00-20:00.
fn parse_time(token: &str, is_end: bool) -> Result<u32, String> {
    let not_a_time = || {
        format!(
            "{} is not a time: write hours and minutes like 5:00, 05:00 or 0500.",
            quoted(token)
        )
    };
    if !token.is_ascii() {
        return Err(not_a_time());
    }
    let digits = |text: &str, longest: usize| {
        (!text.is_empty() && text.len() <= longest && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<u32>().ok())
            .flatten()
    };
    let (hours, minutes) = if let Some((h, m)) = token.split_once([':', '.']) {
        // The minutes are always two digits: `5:3` is not `5:30`.
        (digits(h, 2), (m.len() == 2).then(|| digits(m, 2)).flatten())
    } else {
        match token.len() {
            1 | 2 => (digits(token, 2), Some(0)),
            4 => (digits(&token[..2], 2), digits(&token[2..], 2)),
            _ => (None, None),
        }
    };
    let (Some(hours), Some(minutes)) = (hours, minutes) else {
        return Err(not_a_time());
    };
    if hours > 24 || minutes > 59 || (hours == 24 && minutes != 0) {
        return Err(not_a_time());
    }
    if hours == 24 && !is_end {
        return Err(format!(
            "{} can only be the end of a period, not its start.",
            quoted(token)
        ));
    }
    if minutes % 15 != 0 {
        return Err(format!(
            "{} is not on a quarter hour: the heating takes :00, :15, :30 and :45.",
            quoted(token)
        ));
    }
    Ok(hours * 60 + minutes)
}

fn parse_period(piece: &str) -> Result<(u32, u32), String> {
    let spaced = piece.replace(['–', '—'], "-").replace('-', " - ");
    let tokens: Vec<&str> = spaced.split_whitespace().collect();
    let separators: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| **t == "-" || **t == "to")
        .map(|(i, _)| i)
        .collect();
    let [at] = separators[..] else {
        return Err(format!(
            "{} is not a period: write a start and an end like 05:00-08:00.",
            quoted(piece)
        ));
    };
    let (before, after) = (&tokens[..at], &tokens[at + 1..]);
    let ([start], [end]) = (before, after) else {
        return Err(format!(
            "{} is not a period: write a start and an end like 05:00-08:00.",
            quoted(piece)
        ));
    };
    let start_minutes = parse_time(start, false)?;
    let end_minutes = parse_time(end, true)?;
    if end_minutes <= start_minutes {
        return Err(format!("{} ends at or before it starts.", quoted(piece)));
    }
    Ok((start_minutes, end_minutes))
}

/// The periods of a text: sorted, touching ones made one. `Err` is a sentence for a person.
///
/// # Errors
///
/// An empty text, a part that cannot be read, a time off the quarter hour, a period that ends at
/// or before its start, periods that overlap, more than [`MAX_PERIODS`] of them.
pub fn parse_day(text: &str) -> Result<Periods, String> {
    let lower = text.trim().to_lowercase();
    let words = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.is_empty() {
        return Err(refuse(
            "The text is empty: write `away` for a day with no at-home period.",
        ));
    }
    match words.as_str() {
        "away" | "none" | "-" => return Ok(Vec::new()),
        "home" | "all day" => return Ok(vec![(0, MINUTES_PER_DAY)]),
        _ => {}
    }
    // The pieces: split at `,`, `;` and the word `and`.
    let mut pieces: Vec<String> = Vec::new();
    for part in lower.split([',', ';']) {
        let mut current: Vec<&str> = Vec::new();
        for token in part.split_whitespace() {
            if token == "and" {
                if !current.is_empty() {
                    pieces.push(current.join(" "));
                    current.clear();
                }
            } else {
                current.push(token);
            }
        }
        if !current.is_empty() {
            pieces.push(current.join(" "));
        }
    }
    if pieces.is_empty() {
        return Err(refuse(&format!("{} holds no period.", quoted(text.trim()))));
    }
    let mut periods = Vec::new();
    for piece in &pieces {
        periods.push((parse_period(piece).map_err(|why| refuse(&why))?, piece));
    }
    periods.sort_by_key(|((start, _), _)| *start);
    let mut merged: Vec<((u32, u32), String)> = Vec::new();
    for ((start, end), piece) in periods {
        match merged.last_mut() {
            Some(((_, last_end), last_piece)) if start < *last_end => {
                return Err(refuse(&format!(
                    "{} and {} overlap.",
                    quoted(last_piece),
                    quoted(piece)
                )));
            }
            Some(((_, last_end), _)) if start == *last_end => *last_end = end,
            _ => merged.push(((start, end), piece.clone())),
        }
    }
    if merged.len() > MAX_PERIODS {
        return Err(refuse(&format!(
            "A day can have at most {MAX_PERIODS} at-home periods and this has {}.",
            merged.len()
        )));
    }
    Ok(merged.into_iter().map(|(period, _)| period).collect())
}

// ------------------------------------------------------------------------------ the command

/// "set the living zone's Monday to at home 06:00-08:00, 16:00-22:00" (the words of the log and
/// of "Last command"; `owner` is `the living zone` or the room's name).
#[must_use]
pub fn describe(owner: &str, group: Group, periods: &[(u32, u32)]) -> String {
    let what = if periods.is_empty() {
        "away all day".to_owned()
    } else {
        format!("at home {}", format_periods(periods))
    };
    format!("set {owner}'s {} to {what}", group.label())
}

/// The request for a text written to a group of days of an owner. `room` is the room's id and
/// name for a room. `Err` is a sentence for a person.
///
/// # Errors
///
/// What [`parse_day`] refuses.
pub fn wanted(
    owner: &OwnerKey,
    room: Option<(i64, &str)>,
    group: Group,
    payload: &str,
) -> Result<Wanted, String> {
    let periods = parse_day(payload)?;
    let day = build_day(&periods);
    let days = group.days();
    // Only the days that are set carry a day; the others are never sent (the client's check and
    // its request look at these days only).
    let mut schedule = WeekSchedule::default();
    for d in &days {
        schedule.set_day(*d, day.clone());
    }
    let (owner_words, write) = match (owner, room) {
        (OwnerKey::Zone(zone), None) if zone == LIVING => (
            "the living zone".to_owned(),
            Write::ZoneSchedule { schedule, days },
        ),
        (OwnerKey::Room(slug_of_owner), Some((id, name))) if &slug(name) == slug_of_owner => (
            name.to_owned(),
            Write::RoomSchedule {
                room: id,
                schedule,
                days,
            },
        ),
        // Anything else (another zone, an owner and a room that do not match) is never sent.
        _ => {
            return Err(
                "The schedule to change is not clear (the owner and the room do not match), so \
                 nothing was sent."
                    .to_owned(),
            );
        }
    };
    Ok(Wanted::Named {
        what: describe(&owner_words, group, &periods),
        write,
    })
}

// ------------------------------------------------------------------------------ the sensor

/// What the sensor says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleNow {
    /// The sentence.
    pub state: String,
    /// `at home` or `away`; `None` when the schedule cannot be used.
    pub now: Option<&'static str>,
    /// Seconds from the start of today (on the controller's clock) to the next change, if there
    /// is one in the next seven days.
    pub until: Option<i64>,
    /// Today's day as text.
    pub today: String,
}

/// What the schedule says at `second_of_day` of `weekday` (the controller's clock).
#[must_use]
#[allow(clippy::cast_possible_wrap)]
pub fn schedule_now(week: &WeekSchedule, weekday: Weekday, second_of_day: i64) -> ScheduleNow {
    let today = day_text(week.day(weekday));
    let not_readable = ScheduleNow {
        state: NOT_READABLE.to_owned(),
        now: None,
        until: None,
        today: today.clone(),
    };
    let Some(days) = Weekday::ALL
        .into_iter()
        .map(|d| day_periods(week.day(d)))
        .collect::<Option<Vec<_>>>()
    else {
        return not_readable;
    };
    // The at-home stretches of today and the next seven days, in seconds from the start of
    // today; stretches that meet across midnight are one.
    let mut stretches: Vec<(i64, i64)> = Vec::new();
    for k in 0..8_usize {
        for (start, end) in &days[(weekday.index() + k) % 7] {
            let offset = k as i64 * SECONDS_PER_DAY;
            let (start, end) = (
                offset + i64::from(*start) * 60,
                offset + i64::from(*end) * 60,
            );
            match stretches.last_mut() {
                Some(last) if last.1 == start => last.1 = end,
                _ => stretches.push((start, end)),
            }
        }
    }
    let horizon = second_of_day + 7 * SECONDS_PER_DAY;
    let current = stretches
        .iter()
        .find(|(start, end)| *start <= second_of_day && second_of_day < *end);
    let (at_home, change) = match current {
        Some((_, end)) => (true, Some(*end)),
        None => (
            false,
            stretches
                .iter()
                .map(|(start, _)| *start)
                .find(|start| *start > second_of_day),
        ),
    };
    let change = change.filter(|at| *at < horizon);
    let who = if at_home { "At home" } else { "Away" };
    let state = match change {
        None => format!("{who} all week"),
        Some(at) => {
            let (k, within) = (
                at.div_euclid(SECONDS_PER_DAY),
                at.rem_euclid(SECONDS_PER_DAY),
            );
            let clock = hhmm(u32::try_from(within / 60).unwrap_or(0));
            let when = match k {
                0 => clock,
                1 => format!("tomorrow {clock}"),
                _ => {
                    let day = Weekday::ALL[(weekday.index() + usize::try_from(k).unwrap_or(0)) % 7];
                    if k >= 7 {
                        format!("next {} {clock}", short_day(day))
                    } else {
                        format!("{} {clock}", short_day(day))
                    }
                }
            };
            format!("{who} until {when}")
        }
    };
    ScheduleNow {
        state,
        now: Some(if at_home { "at home" } else { "away" }),
        until: change,
        today,
    }
}

/// The controller's clock now, from its last `systemTime` and the time since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerClock {
    /// The date and time on the controller's clock, read as if it were UTC.
    local: i64,
    /// What to take off `local` to get the real moment (seconds since 1970, UTC): the controller's
    /// zone and how far fast it is.
    to_real: i64,
}

impl ControllerClock {
    /// For a `systemTime` as the controller wrote it, `age` seconds after it was read, with the
    /// controller `fast_by` seconds ahead of the real time.
    #[must_use]
    pub fn new(system_time: &str, age: i64, fast_by: i64) -> Option<Self> {
        let stamp = Timestamp::parse(system_time).ok()?;
        let zone = match stamp.zone {
            ZoneMark::Offset(seconds) => i64::from(seconds),
            ZoneMark::Utc | ZoneMark::None => 0,
        };
        Some(Self {
            local: stamp.local.seconds_since_epoch_as_utc() + age.max(0),
            to_real: zone + fast_by,
        })
    }

    /// The weekday and the second of the day.
    #[must_use]
    pub fn weekday_and_second(self) -> (Weekday, i64) {
        (
            LocalDateTime::from_seconds_since_epoch(self.local).weekday(),
            self.local.rem_euclid(SECONDS_PER_DAY),
        )
    }

    /// The real moment (seconds since 1970) of `seconds` after the start of today.
    #[must_use]
    pub fn real_unix(self, seconds_after_midnight: i64) -> i64 {
        let midnight = self.local - self.local.rem_euclid(SECONDS_PER_DAY);
        midnight + seconds_after_midnight - self.to_real
    }
}

/// The clock of the controller from what was last read of it. `None` when it was not read
/// lately (as the other fast things) or its time cannot be read.
#[must_use]
pub fn controller_clock(
    view: &HouseView,
    now: Instant,
    fast: std::time::Duration,
) -> Option<ControllerClock> {
    let system = view.system.as_ref().filter(|s| !s.is_stale(now, fast))?;
    let text = system.value.controller_time.as_deref()?;
    let age = i64::try_from(system.age(now).as_secs()).unwrap_or(0);
    let fast_by = system.value.clock_offset.map_or(0, |o| o.seconds());
    ControllerClock::new(text, age, fast_by)
}

/// The state and the attributes of the sensor.
#[must_use]
pub fn sensor_payloads(week: &WeekSchedule, clock: ControllerClock) -> (String, String) {
    let (weekday, second) = clock.weekday_and_second();
    let now = schedule_now(week, weekday, second);
    let mut attributes = serde_json::Map::new();
    if let Some(words) = now.now {
        attributes.insert("now".into(), json!(words));
    }
    attributes.insert("today".into(), json!(now.today));
    if let Some(until) = now.until {
        attributes.insert("until".into(), json!(utc_text(clock.real_unix(until))));
    }
    (now.state, Value::Object(attributes).to_string())
}

// ------------------------------------------------------------------------------ the entities

/// Who has a schedule of their own, with what is known of it.
pub struct OwnerInfo<'a> {
    pub key: OwnerKey,
    /// `Living zone`, the room's name.
    pub name: String,
    /// The room's id and name at the controller; `None` for the zone.
    pub room: Option<(i64, String)>,
    /// The schedule as last read, if it has been.
    pub week: Option<&'a WeekSchedule>,
    /// It was read lately enough to be shown as it is.
    pub fresh: bool,
}

impl OwnerInfo<'_> {
    /// The zone's entities are the house's, a room's are the room's.
    #[must_use]
    pub fn place(&self, naming: &Naming) -> Place {
        match &self.key {
            OwnerKey::Zone(_) => Place::House,
            OwnerKey::Room(slug) => Place::Room(RoomIds {
                name: self.name.clone(),
                slug: slug.clone(),
                prefix: naming.prefix().to_owned(),
            }),
        }
    }

    /// `Living zone monday` for a zone; `monday` for a room, whose device has the room's name.
    #[must_use]
    pub fn entity_name(&self, what: &str) -> String {
        match self.key {
            OwnerKey::Zone(_) => format!("{} {what}", self.name),
            OwnerKey::Room(_) => what.to_owned(),
        }
    }
}

/// The zones and every room outside a zone, with their schedules.
#[must_use]
pub fn owner_infos<'a>(
    view: &'a HouseView,
    snapshot: &'a Snapshot,
    now: Instant,
) -> Vec<OwnerInfo<'a>> {
    let mut owners: Vec<OwnerInfo<'a>> = view
        .zone_list()
        .iter()
        .map(|zone| OwnerInfo {
            key: OwnerKey::Zone(slug(&zone.name)),
            name: format!("{} zone", zone.name),
            room: None,
            week: zone.schedule.as_ref(),
            fresh: is_fresh(view.zones.as_ref(), now, SLOW_STALE_AFTER),
        })
        .collect();
    for room in &snapshot.rooms {
        if view.zone_of(room).is_none() {
            owners.push(OwnerInfo {
                key: OwnerKey::Room(slug(&room.name)),
                name: room.name.clone(),
                room: Some((room.id, room.name.clone())),
                week: view
                    .rooms
                    .get(&room.id)
                    .and_then(|r| r.value.schedule.as_ref()),
                fresh: is_fresh(view.rooms.get(&room.id), now, SLOW_STALE_AFTER),
            });
        }
    }
    owners
}

/// The entities of the weekly schedules, added to `items`.
pub fn add(items: &mut Vec<Item>, i: &Inputs<'_>, online: &mut dyn FnMut(&str, bool)) {
    let clock = controller_clock(i.view, i.now, i.fast);
    for info in owner_infos(i.view, i.snapshot, i.now) {
        let (week, fresh) = (info.week, info.fresh);
        let owner = &info;
        let known = fresh && week.is_some();
        online(&owner.key.online(), known);
        online(&owner.key.online_now(), known && clock.is_some());
        let own = i.naming.online_topic(&owner.key.online());
        for group in Group::ALL {
            let topic = owner.key.group_topic(i.naming, group);
            let suffix = format!("{}_{}", owner.key.suffix_base(), group.key());
            items.push(Item {
                component: "text",
                object_id: format!("danfoss_{suffix}"),
                place: owner.place(i.naming),
                config: live_controls::control_config(
                    &suffix,
                    &owner.entity_name(&group.label()),
                    Some(&topic),
                    &format!("{topic}/set"),
                    &own,
                    i.naming,
                    &PLAIN,
                    &[("mode", json!("text")), ("max", json!(100))],
                    true,
                ),
                states: week
                    .map(|w| (topic.clone(), group_state(w, group)))
                    .into_iter()
                    .collect(),
            });
        }
        let topic = owner.key.sensor_topic(i.naming);
        let attributes = owner.key.attributes_topic(i.naming);
        let suffix = format!("{}_schedule", owner.key.suffix_base());
        let mut states = Vec::new();
        if let (Some(week), Some(clock)) = (week, clock) {
            let (state, attributes_json) = sensor_payloads(week, clock);
            // The attributes first, then the state.
            states.push((attributes.clone(), attributes_json));
            states.push((topic.clone(), state));
        }
        items.push(Item {
            component: "sensor",
            object_id: format!("danfoss_{suffix}"),
            place: owner.place(i.naming),
            config: config(
                &owner.entity_name("schedule"),
                &suffix,
                &topic,
                &i.naming.online_topic(&owner.key.online_now()),
                i.naming,
                &Look {
                    attributes: Some(attributes),
                    ..PLAIN
                },
                false,
            ),
            states,
        });
        super::schedule_editor::add(items, i, &info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(text: &str) -> String {
        format_periods(&parse_day(text).unwrap_or_else(|why| panic!("{text:?}: {why}")))
    }

    fn why(text: &str) -> String {
        parse_day(text).expect_err(text)
    }

    #[test]
    fn every_accepted_spelling_is_shown_the_same_way() {
        let tidy = "06:00-08:00, 16:00-22:00";
        for text in [
            "06:00-08:00, 16:00-22:00",
            "6-8, 16-22",
            "6:00 - 8:00 ; 16:00 - 22:00",
            "0600-0800 and 1600-2200",
            "06.00 to 08.00, 16.00 to 22.00",
            "6:00–8:00, 16:00—22:00",
            "  06:00-08:00 ,16:00-22:00  ",
            "16:00-22:00, 06:00-08:00",
            "6 TO 8 AND 16 To 22",
            "6-8,16-22,",
            "0530-8 and 8-9",
        ] {
            let got = ok(text);
            if text.starts_with("0530") {
                assert_eq!(got, "05:30-09:00");
            } else {
                assert_eq!(got, tidy, "{text}");
            }
        }
        assert_eq!(ok("5.30-6.45"), "05:30-06:45");
        assert_eq!(ok("16-24"), "16:00-24:00");
        assert_eq!(ok("16:00-24:00"), "16:00-24:00");
        assert_eq!(ok("0-24"), "00:00-24:00");
        assert_eq!(ok("00:00-24"), "00:00-24:00");
        for away in ["away", "AWAY", "none", "None", "-", "  Away "] {
            assert_eq!(ok(away), "away", "{away}");
        }
        for home in ["home", "Home", "all day", "ALL   DAY"] {
            assert_eq!(ok(home), "00:00-24:00", "{home}");
        }
        // Touching periods are one.
        assert_eq!(ok("05:00-08:00, 08:00-10:00"), "05:00-10:00");
        assert_eq!(ok("8-10, 5-8"), "05:00-10:00");
        assert_eq!(ok("1-2, 3-4, 5-6"), "01:00-02:00, 03:00-04:00, 05:00-06:00");
    }

    #[test]
    fn every_refusal_names_the_part_and_shows_an_example() {
        for (text, mentions) in [
            ("", "empty"),
            ("   ", "empty"),
            (",", "holds no period"),
            ("later", "`later`"),
            ("5", "`5`"),
            ("5-", "`5-`"),
            ("5-8-9", "`5-8-9`"),
            ("varies by day", "`varies by day`"),
            ("not readable", "`not readable`"),
            ("5:10-8", "`5:10` is not on a quarter hour"),
            ("5-8:20", "`8:20` is not on a quarter hour"),
            ("5:60-8", "`5:60` is not a time"),
            ("25-26", "`25` is not a time"),
            ("24:30-24", "`24:30` is not a time"),
            ("24-24", "`24` can only be the end"),
            ("530-8", "`530` is not a time"),
            ("100-200", "`100` is not a time"),
            ("5:3-8", "`5:3` is not a time"),
            ("5-8:5", "`8:5` is not a time"),
            ("8-5", "`8-5` ends at or before it starts"),
            ("8-8", "`8-8` ends at or before it starts"),
            ("5-8, 7-10", "overlap"),
            ("5-10, 6-7", "overlap"),
            ("1-2, 3-4, 5-6, 7-8", "at most 3"),
            ("0530pm-8", "`0530pm` is not a time"),
        ] {
            let sentence = why(text);
            assert!(sentence.contains(mentions), "{text:?}: {sentence}");
            if text.trim().is_empty() {
                assert!(sentence.contains("`away`"), "{sentence}");
            }
            assert!(sentence.contains(EXAMPLE), "{text:?}: {sentence}");
        }
    }

    #[test]
    fn a_text_of_any_kind_never_panics() {
        for text in [
            "5-8,;;,16-22",
            "æøå-8",
            "５-8",
            "5–",
            "–",
            "to",
            "and",
            "5 to to 8",
            "1230-1300x",
            "-5-8",
            "5--8",
            "99999999999-1",
            "5:",
            ":30-6",
            "5:30:00-6",
            "ÅÅÅÅ-ÅÅ",
        ] {
            let _ = parse_day(text);
        }
    }

    #[test]
    fn a_day_is_built_whole_and_read_back_the_same() {
        for text in [
            "away",
            "00:00-24:00",
            "06:00-08:00, 16:00-22:00",
            "00:00-02:00, 16:00-24:00",
            "05:00-05:15",
        ] {
            let periods = parse_day(text).unwrap();
            let day = build_day(&periods);
            // A whole proper day, 00:00 to 24:00, with nothing but at home and away.
            assert!(
                day.validate(&PeriodState::room_states()).is_empty(),
                "{text}"
            );
            assert_eq!(day.periods.first().unwrap().start, TimeSpan::ZERO);
            assert_eq!(day.periods.last().unwrap().end, TimeSpan::DAY);
            assert_eq!(day_periods(&day), Some(periods.clone()));
            assert_eq!(day_text(&day), format_periods(&periods));
        }
        let day = build_day(&parse_day("06:00-08:00, 16:00-22:00").unwrap());
        let states: Vec<_> = day
            .periods
            .iter()
            .map(|p| (p.start.to_string(), p.end.to_string(), p.state.as_str()))
            .collect();
        assert_eq!(
            states,
            [
                ("00:00:00".to_owned(), "06:00:00".to_owned(), "Away"),
                ("06:00:00".to_owned(), "08:00:00".to_owned(), "AtHome"),
                ("08:00:00".to_owned(), "16:00:00".to_owned(), "Away"),
                ("16:00:00".to_owned(), "22:00:00".to_owned(), "AtHome"),
                ("22:00:00".to_owned(), "1.00:00:00".to_owned(), "Away"),
            ]
        );
    }

    /// At home 06:00-08:00 and 16:00-22:00 on weekdays, 07:00-22:00 at the weekend.
    fn a_week() -> WeekSchedule {
        let weekday: &[(u32, u32)] = &[(360, 480), (960, 1320)];
        let weekend: &[(u32, u32)] = &[(420, 1320)];
        WeekSchedule::from_days(
            [
                weekday, weekday, weekday, weekday, weekday, weekend, weekend,
            ]
            .map(build_day),
        )
    }

    #[test]
    fn a_week_is_shown_and_written_back_as_it_is() {
        let week = a_week();
        for day in &Weekday::ALL[..5] {
            assert_eq!(day_text(week.day(*day)), "06:00-08:00, 16:00-22:00");
        }
        for day in &Weekday::ALL[5..] {
            assert_eq!(day_text(week.day(*day)), "07:00-22:00");
        }
        assert_eq!(
            group_state(&week, Group::Weekdays),
            "06:00-08:00, 16:00-22:00"
        );
        assert_eq!(group_state(&week, Group::Weekend), "07:00-22:00");
        assert_eq!(
            group_state(&week, Group::Day(Weekday::Sunday)),
            "07:00-22:00"
        );
        // Round trip: what is shown, typed back, builds the very periods the controller has.
        for day in Weekday::ALL {
            let periods = parse_day(&day_text(week.day(day))).unwrap();
            assert_eq!(build_day(&periods).periods, week.day(day).periods, "{day}");
        }
    }

    #[test]
    fn a_group_is_the_common_value_or_varies_by_day() {
        let mut week = a_week();
        week.set_day(Weekday::Wednesday, build_day(&[(0, 1440)]));
        assert_eq!(group_state(&week, Group::Weekdays), VARIES);
        assert_eq!(group_state(&week, Group::Weekend), "07:00-22:00");
        assert_eq!(
            group_state(&week, Group::Day(Weekday::Wednesday)),
            "00:00-24:00"
        );
        assert_eq!(
            group_state(&week, Group::Day(Weekday::Tuesday)),
            "06:00-08:00, 16:00-22:00"
        );
        // A day that is not one of the two states, or not whole, is not readable.
        let asleep = DaySchedule::from_periods(vec![Period::new(
            TimeSpan::ZERO,
            TimeSpan::DAY,
            PeriodState::Asleep,
        )]);
        let gap = DaySchedule::from_periods(vec![Period::new(
            TimeSpan::from_seconds(3600),
            TimeSpan::DAY,
            PeriodState::Away,
        )]);
        let off_minute = DaySchedule::from_periods(vec![
            Period::new(
                TimeSpan::ZERO,
                TimeSpan::from_seconds(30),
                PeriodState::Away,
            ),
            Period::new(
                TimeSpan::from_seconds(30),
                TimeSpan::DAY,
                PeriodState::AtHome,
            ),
        ]);
        for bad in [asleep, gap, off_minute, DaySchedule::default()] {
            assert_eq!(day_text(&bad), NOT_READABLE);
            week.set_day(Weekday::Saturday, bad.clone());
            week.set_day(Weekday::Sunday, bad);
            assert_eq!(group_state(&week, Group::Weekend), NOT_READABLE);
        }
        week.set_day(Weekday::Sunday, build_day(&[]));
        assert_eq!(group_state(&week, Group::Weekend), VARIES);
        // Two neighbouring at-home periods at the controller read as one.
        let two = DaySchedule::from_periods(vec![
            Period::new(
                TimeSpan::ZERO,
                TimeSpan::from_seconds(3600),
                PeriodState::AtHome,
            ),
            Period::new(
                TimeSpan::from_seconds(3600),
                TimeSpan::DAY,
                PeriodState::AtHome,
            ),
        ]);
        assert_eq!(day_text(&two), "00:00-24:00");
    }

    #[test]
    fn the_groups_and_their_topics() {
        assert_eq!(Group::Weekdays.days().len(), 5);
        assert_eq!(Group::Weekend.days(), [Weekday::Saturday, Weekday::Sunday]);
        assert_eq!(Group::Day(Weekday::Monday).label(), "Monday");
        assert_eq!(Group::Weekend.label(), "weekend");
        for group in Group::ALL {
            assert_eq!(Group::from_key(group.key()), Some(group));
        }
        assert_eq!(Group::from_key("Monday"), None);
        assert_eq!(Group::from_key("mode"), None);
        let zone = OwnerKey::living_zone();
        assert_eq!(
            zone.group_topic(&Naming::default(), Group::Weekdays),
            "danfoss/_system/living_zone_weekdays"
        );
        let room = OwnerKey::Room("bathroom_1".into());
        assert_eq!(
            room.group_topic(&Naming::default(), Group::Day(Weekday::Friday)),
            "danfoss/bathroom_1/schedule_friday"
        );
        assert_eq!(
            parse_topic("_system", "living_zone_weekend"),
            Some(ScheduleTarget {
                owner: OwnerKey::living_zone(),
                group: Group::Weekend
            })
        );
        assert_eq!(
            parse_topic("bathroom_1", "schedule_monday"),
            Some(ScheduleTarget {
                owner: room,
                group: Group::Day(Weekday::Monday)
            })
        );
        for (first, second) in [
            ("_system", "living_zone_mode"),
            ("_system", "living_zone_schedule"),
            ("_system", "monday"),
            ("living_room", "schedule"),
            ("living_room", "at_home"),
            ("living_room", "schedule_mode"),
        ] {
            assert_eq!(parse_topic(first, second), None, "{first}/{second}");
        }
    }

    fn zone_week() -> WeekSchedule {
        a_week()
    }

    /// The sensor on the controller's clock `weekday` at `hh:mm:ss`.
    fn at(week: &WeekSchedule, weekday: Weekday, hh: i64, mm: i64, ss: i64) -> ScheduleNow {
        schedule_now(week, weekday, hh * 3600 + mm * 60 + ss)
    }

    #[test]
    fn the_sentence_at_the_edges_of_every_period() {
        let week = zone_week();
        let say = |day, hh, mm, ss| at(&week, day, hh, mm, ss).state;
        use Weekday::*;
        // Wednesday: away until 06:00, at home 06:00-08:00 and 16:00-22:00.
        assert_eq!(say(Wednesday, 0, 0, 0), "Away until 06:00");
        assert_eq!(say(Wednesday, 5, 59, 59), "Away until 06:00");
        assert_eq!(say(Wednesday, 6, 0, 0), "At home until 08:00");
        assert_eq!(say(Wednesday, 7, 59, 59), "At home until 08:00");
        assert_eq!(say(Wednesday, 8, 0, 0), "Away until 16:00");
        assert_eq!(say(Wednesday, 15, 59, 59), "Away until 16:00");
        assert_eq!(say(Wednesday, 16, 0, 0), "At home until 22:00");
        assert_eq!(say(Wednesday, 21, 59, 59), "At home until 22:00");
        // After 22:00 the next change is tomorrow.
        assert_eq!(say(Wednesday, 22, 0, 0), "Away until tomorrow 06:00");
        assert_eq!(say(Wednesday, 23, 59, 59), "Away until tomorrow 06:00");
        // Friday night: the next change is Saturday, still "tomorrow"; Saturday's is a day
        // with one long period; Sunday night goes into Monday.
        assert_eq!(say(Friday, 23, 0, 0), "Away until tomorrow 07:00");
        assert_eq!(say(Saturday, 6, 59, 59), "Away until 07:00");
        assert_eq!(say(Saturday, 7, 0, 0), "At home until 22:00");
        assert_eq!(say(Saturday, 22, 0, 0), "Away until tomorrow 07:00");
        assert_eq!(say(Sunday, 22, 0, 0), "Away until tomorrow 06:00");
        let now = at(&week, Wednesday, 16, 49, 2);
        assert_eq!(now.now, Some("at home"));
        assert_eq!(now.today, "06:00-08:00, 16:00-22:00");
        assert_eq!(now.until, Some(22 * 3600));
        let night = at(&week, Wednesday, 23, 0, 0);
        assert_eq!(night.now, Some("away"));
        assert_eq!(night.until, Some(86_400 + 6 * 3600));
    }

    #[test]
    fn a_change_later_in_the_week_is_named_by_its_weekday_and_all_week_is_said() {
        use Weekday::*;
        // Away on Thursday and Friday: at home only Monday to Wednesday and the weekend.
        let mut week = zone_week();
        week.set_day(Thursday, build_day(&[]));
        week.set_day(Friday, build_day(&[]));
        // Wednesday 23:00: the next at-home period is Saturday 07:00, two days on.
        let s = at(&week, Wednesday, 23, 0, 0);
        assert_eq!(s.state, "Away until Sat 07:00");
        assert_eq!(s.until, Some(3 * 86_400 + 7 * 3600));
        // At home on Saturday until Saturday 22:00 even from the morning.
        assert_eq!(at(&week, Saturday, 7, 0, 0).state, "At home until 22:00");
        // Thursday afternoon: the next change is Saturday.
        assert_eq!(at(&week, Thursday, 12, 0, 0).state, "Away until Sat 07:00");
        // Midnight across: at home to the end of a day that goes on after midnight is one stretch.
        let mut night = zone_week();
        night.set_day(Monday, build_day(&[(22 * 60, 1440)]));
        night.set_day(Tuesday, build_day(&[(0, 120)]));
        assert_eq!(
            at(&night, Monday, 23, 0, 0).state,
            "At home until tomorrow 02:00"
        );
        assert_eq!(at(&night, Tuesday, 1, 0, 0).state, "At home until 02:00");
        // A stretch that ends at midnight and no more ends at "tomorrow 00:00".
        night.set_day(Tuesday, build_day(&[]));
        assert_eq!(
            at(&night, Monday, 23, 0, 0).state,
            "At home until tomorrow 00:00"
        );
        // The same weekday a week on is not mistaken for today.
        let mut once = WeekSchedule::from_days(std::array::from_fn(|_| build_day(&[])));
        once.set_day(Wednesday, build_day(&[(5 * 60, 6 * 60)]));
        assert_eq!(
            at(&once, Wednesday, 7, 0, 0).state,
            "Away until next Wed 05:00"
        );
        assert_eq!(at(&once, Wednesday, 1, 0, 0).state, "Away until 05:00");
        assert_eq!(
            at(&once, Tuesday, 12, 0, 0).state,
            "Away until tomorrow 05:00"
        );
        assert_eq!(at(&once, Thursday, 12, 0, 0).state, "Away until Wed 05:00");
        // No change in seven days.
        let never = WeekSchedule::from_days(std::array::from_fn(|_| build_day(&[])));
        let always = WeekSchedule::from_days(std::array::from_fn(|_| build_day(&[(0, 1440)])));
        let s = at(&never, Monday, 12, 0, 0);
        assert_eq!(
            (s.state.as_str(), s.until, s.now),
            ("Away all week", None, Some("away"))
        );
        let s = at(&always, Sunday, 23, 59, 59);
        assert_eq!(
            (s.state.as_str(), s.until, s.now),
            ("At home all week", None, Some("at home"))
        );
        assert_eq!(s.today, "00:00-24:00");
    }

    #[test]
    fn a_schedule_that_cannot_be_used_is_not_readable() {
        let mut week = zone_week();
        week.set_day(
            Weekday::Friday,
            DaySchedule::from_periods(vec![Period::new(
                TimeSpan::ZERO,
                TimeSpan::DAY,
                PeriodState::Asleep,
            )]),
        );
        let s = at(&week, Weekday::Monday, 12, 0, 0);
        assert_eq!(s.state, NOT_READABLE);
        assert_eq!((s.now, s.until), (None, None));
        assert_eq!(s.today, "06:00-08:00, 16:00-22:00");
        assert_eq!(at(&week, Weekday::Friday, 12, 0, 0).today, NOT_READABLE);
    }

    #[test]
    fn the_controllers_clock_decides_not_the_real_one() {
        // 16:49:02 at +01:00, ten minutes fast, read 5 s ago.
        let clock = ControllerClock::new("2027-03-10T16:49:02+01:00", 5, 600).unwrap();
        assert_eq!(
            clock.weekday_and_second(),
            (Weekday::Wednesday, 16 * 3600 + 49 * 60 + 7)
        );
        // 22:00 on that clock is 21:00 UTC minus the 10 min it is fast.
        assert_eq!(utc_text(clock.real_unix(22 * 3600)), "2027-03-10T20:50:00Z");
        // Across midnight and into the next weekday.
        let late = ControllerClock::new("2027-03-10T23:59:50+01:00", 15, 0).unwrap();
        assert_eq!(late.weekday_and_second(), (Weekday::Thursday, 5));
        assert_eq!(
            utc_text(late.real_unix(86_400 + 5 * 3600)),
            "2027-03-12T04:00:00Z"
        );
        // A time with no zone is read as it is; one that is not a time is nothing.
        assert!(ControllerClock::new("2027-03-10T16:49:02", 0, 0).is_some());
        assert!(ControllerClock::new("sometime", 0, 0).is_none());
    }

    #[test]
    fn the_words_of_the_log_say_who_and_what() {
        assert_eq!(
            describe(
                "the living zone",
                Group::Day(Weekday::Monday),
                &[(360, 480), (960, 1320)]
            ),
            "set the living zone's Monday to at home 06:00-08:00, 16:00-22:00"
        );
        assert_eq!(
            describe("the living zone", Group::Weekdays, &[]),
            "set the living zone's weekdays to away all day"
        );
        assert_eq!(
            describe("Bathroom 1", Group::Weekend, &[(0, 1440)]),
            "set Bathroom 1's weekend to at home 00:00-24:00"
        );
    }

    #[test]
    fn a_request_has_only_the_days_that_are_set() {
        let Wanted::Named { what, write } = wanted(
            &OwnerKey::living_zone(),
            None,
            Group::Day(Weekday::Monday),
            "6-8",
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(what, "set the living zone's Monday to at home 06:00-08:00");
        let Write::ZoneSchedule { schedule, days } = write else {
            panic!()
        };
        assert_eq!(days, [Weekday::Monday]);
        assert_eq!(
            schedule.days_json(&days),
            json!({"monday": build_day(&[(360, 480)]).to_json()})
        );
        let Wanted::Named { write, .. } = wanted(
            &OwnerKey::Room("bathroom_1".into()),
            Some((8, "Bathroom 1")),
            Group::Weekdays,
            "away",
        )
        .unwrap() else {
            panic!()
        };
        let Write::RoomSchedule { room, days, .. } = write else {
            panic!()
        };
        assert_eq!((room, days), (8, Weekday::ALL[..5].to_vec()));
        assert!(wanted(&OwnerKey::living_zone(), None, Group::Weekend, "x").is_err());
        // An owner and a room that do not fit are refused, never turned into the zone.
        for (owner, room) in [
            (OwnerKey::living_zone(), Some((8, "Bathroom 1"))),
            (OwnerKey::Room("bathroom_1".into()), None),
            (OwnerKey::Room("bathroom_2".into()), Some((8, "Bathroom 1"))),
        ] {
            let why = wanted(&owner, room, Group::Weekend, "5-8").unwrap_err();
            assert!(why.contains("nothing was sent"), "{why}");
        }
    }
}
