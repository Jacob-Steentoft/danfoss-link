//! Weekly schedules: periods of the day with a state, as rooms, zones and the system have them.
//!
//! A period is `{startTimeFromMidnight, endTimeFromMidnight, state}`; a day is a list of them
//! that covers 00:00 to 24:00 (the end of the day is written `1.00:00:00`); a week has the seven
//! lower-case day names as keys. Periods hold no temperature: `AtHome` means the room's
//! `atHomeSetpoint`, `Away` its `awaySetpoint`.

use super::enums::{PeriodState, Weekday};
use super::time::{LocalDateTime, TimeSpan};
use super::util;
use serde_json::Value;
use std::fmt;

/// One period of a day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Period {
    /// From (inclusive).
    pub start: TimeSpan,
    /// To (exclusive); `1.00:00:00` for the end of the day.
    pub end: TimeSpan,
    pub state: PeriodState,
}

impl Period {
    pub fn new(start: TimeSpan, end: TimeSpan, state: PeriodState) -> Self {
        Self { start, end, state }
    }

    /// The period as the controller writes it:
    /// `{"startTimeFromMidnight": "06:00:00", "endTimeFromMidnight": "1.00:00:00", "state": "AtHome"}`.
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "startTimeFromMidnight": self.start.to_string(),
            "endTimeFromMidnight": self.end.to_string(),
            "state": self.state.as_str(),
        })
    }

    /// Read one period; the reason if it is not one (a missing or bad time, no state).
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = util::object(v, "a schedule period")?;
        let time = |key: &str| -> Result<TimeSpan, String> {
            match o.get(key) {
                Some(Value::String(s)) => TimeSpan::parse(s),
                Some(other) => Err(format!("{key} is {}", util::kind(other))),
                None => Err(format!("{key} is missing")),
            }
        };
        Ok(Self {
            start: time("startTimeFromMidnight")?,
            end: time("endTimeFromMidnight")?,
            state: util::enum_of(o, "state").ok_or("state is missing")?,
        })
    }
}

/// What is wrong with a day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DayProblem {
    /// The day is not in the schedule, or has no periods.
    Empty,
    /// A period that could not be read at all (the reason); it is missing from the day.
    Unreadable(String),
    /// The first period does not start at 00:00.
    DoesNotStartAtMidnight(TimeSpan),
    /// The last period does not end at 24:00.
    DoesNotEndAtMidnight(TimeSpan),
    /// A period ends at or before its start.
    EmptyPeriod { start: TimeSpan, end: TimeSpan },
    /// This period starts after the one before it ended.
    Gap { from: TimeSpan, to: TimeSpan },
    /// This period starts before the one before it ended (or periods are out of order).
    Overlap { from: TimeSpan, to: TimeSpan },
    /// A period has a state the caller did not allow.
    StateNotAllowed(PeriodState),
    /// A period ends after 24:00 (`1.00:00:00`), or starts at or after it.
    PastMidnight(TimeSpan),
}

impl fmt::Display for DayProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "no periods"),
            Self::Unreadable(why) => write!(f, "a period could not be read: {why}"),
            Self::DoesNotStartAtMidnight(t) => {
                write!(f, "the first period starts at {t}, not 00:00:00")
            }
            Self::DoesNotEndAtMidnight(t) => {
                write!(f, "the last period ends at {t}, not 1.00:00:00")
            }
            Self::EmptyPeriod { start, end } => {
                write!(f, "a period from {start} to {end} is empty")
            }
            Self::Gap { from, to } => write!(f, "nothing is scheduled from {from} to {to}"),
            Self::Overlap { from, to } => {
                write!(f, "periods overlap or are out of order ({from} and {to})")
            }
            Self::StateNotAllowed(s) => write!(f, "the state {s} is not allowed here"),
            Self::PastMidnight(t) => write!(f, "a period reaches {t}, past the end of the day"),
        }
    }
}

/// The periods of one day.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DaySchedule {
    pub periods: Vec<Period>,
    /// Periods that could not be read, with the reason (they are not in `periods`).
    pub unreadable: Vec<String>,
}

impl DaySchedule {
    /// A day made of these periods (in the order given).
    pub fn from_periods(periods: Vec<Period>) -> Self {
        Self {
            periods,
            unreadable: Vec::new(),
        }
    }

    /// The day as a JSON list of periods.
    pub fn to_json(&self) -> Value {
        Value::Array(self.periods.iter().map(Period::to_json).collect())
    }

    /// Read a list of periods. Anything that is not a list gives an empty day with a note.
    pub fn from_json(v: &Value) -> Self {
        let mut day = Self::default();
        match v {
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    match Period::from_json(item) {
                        Ok(p) => day.periods.push(p),
                        Err(why) => day.unreadable.push(format!("period {i}: {why}")),
                    }
                }
            }
            Value::Null => {}
            other => day
                .unreadable
                .push(format!("the day is {}, not a list", util::kind(other))),
        }
        day
    }

    /// The state asked for at this time of day (`00:00:00` up to, not including, 24:00);
    /// `None` if no period covers it.
    pub fn state_at(&self, time_of_day: TimeSpan) -> Option<&PeriodState> {
        self.periods
            .iter()
            .find(|p| p.start <= time_of_day && time_of_day < p.end)
            .map(|p| &p.state)
    }

    /// Is it a proper day? Ordered, contiguous, from 00:00 to 24:00, every period non-empty,
    /// every state one of `allowed`. An empty list means valid. A period that could not be read
    /// is reported too.
    pub fn validate(&self, allowed: &[PeriodState]) -> Vec<DayProblem> {
        let mut problems: Vec<DayProblem> = self
            .unreadable
            .iter()
            .map(|why| DayProblem::Unreadable(why.clone()))
            .collect();
        let (Some(first), Some(last)) = (self.periods.first(), self.periods.last()) else {
            problems.push(DayProblem::Empty);
            return problems;
        };
        if first.start != TimeSpan::ZERO {
            problems.push(DayProblem::DoesNotStartAtMidnight(first.start));
        }
        if last.end != TimeSpan::DAY {
            problems.push(DayProblem::DoesNotEndAtMidnight(last.end));
        }
        for p in &self.periods {
            if p.end <= p.start {
                problems.push(DayProblem::EmptyPeriod {
                    start: p.start,
                    end: p.end,
                });
            }
            if p.end > TimeSpan::DAY || p.start >= TimeSpan::DAY {
                problems.push(DayProblem::PastMidnight(p.end.max(p.start)));
            }
            if !allowed.contains(&p.state) {
                problems.push(DayProblem::StateNotAllowed(p.state.clone()));
            }
        }
        for pair in self.periods.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if b.start > a.end {
                problems.push(DayProblem::Gap {
                    from: a.end,
                    to: b.start,
                });
            } else if b.start < a.end {
                problems.push(DayProblem::Overlap {
                    from: b.start,
                    to: a.end,
                });
            }
        }
        problems
    }
}

impl PeriodState {
    /// The states a room's schedule may use (what the controller's own schema allows for a write).
    pub fn room_states() -> [PeriodState; 2] {
        [PeriodState::AtHome, PeriodState::Away]
    }

    /// The states the system's schedule may use.
    pub fn system_states() -> [PeriodState; 3] {
        [PeriodState::AtHome, PeriodState::Away, PeriodState::Asleep]
    }
}

/// Seven days.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WeekSchedule {
    days: [DaySchedule; 7],
    /// Keys of the schedule that are not a day of the week (kept, not used).
    pub ignored_keys: Vec<String>,
}

impl WeekSchedule {
    /// Read `{monday: [...], ...}`. A missing day is an empty day (and fails `validate`).
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = util::object(v, "a weekly schedule")?;
        let mut week = Self::default();
        for (key, value) in o {
            match Weekday::from_key(key) {
                Some(day) => week.days[day.index()] = DaySchedule::from_json(value),
                None => week.ignored_keys.push(key.clone()),
            }
        }
        Ok(week)
    }

    /// A week from its seven days, Monday first.
    pub fn from_days(days: [DaySchedule; 7]) -> Self {
        Self {
            days,
            ignored_keys: Vec::new(),
        }
    }

    /// Replace one day.
    pub fn set_day(&mut self, day: Weekday, schedule: DaySchedule) {
        self.days[day.index()] = schedule;
    }

    /// `{"monday": [...], ...}` with just these days (in week order, each once).
    pub fn days_json(&self, days: &[Weekday]) -> Value {
        let mut o = serde_json::Map::new();
        for d in Weekday::ALL {
            if days.contains(&d) {
                o.insert(d.key().to_owned(), self.day(d).to_json());
            }
        }
        Value::Object(o)
    }

    /// Do the two weeks ask for the same thing on these days?
    pub fn same_on(&self, other: &WeekSchedule, days: &[Weekday]) -> bool {
        days.iter()
            .all(|d| self.day(*d).periods == other.day(*d).periods)
    }

    /// One day.
    pub fn day(&self, day: Weekday) -> &DaySchedule {
        &self.days[day.index()]
    }

    /// The state asked for at a time on a day.
    pub fn state_at(&self, day: Weekday, time_of_day: TimeSpan) -> Option<&PeriodState> {
        self.day(day).state_at(time_of_day)
    }

    /// The state asked for at a written date and time (the weekday is worked out from the date).
    pub fn state_at_local(&self, when: &LocalDateTime) -> Option<&PeriodState> {
        self.state_at(when.weekday(), when.time_of_day())
    }

    /// Every problem of every day (day by day, Monday first). Empty: a good schedule.
    pub fn validate(&self, allowed: &[PeriodState]) -> Vec<(Weekday, DayProblem)> {
        Weekday::ALL
            .into_iter()
            .flat_map(|d| {
                self.day(d)
                    .validate(allowed)
                    .into_iter()
                    .map(move |p| (d, p))
            })
            .collect()
    }

    /// Is every day proper?
    pub fn is_valid(&self, allowed: &[PeriodState]) -> bool {
        self.validate(allowed).is_empty()
    }

    /// Do the two weeks ask for the same thing every day? (Unreadable notes and ignored keys are
    /// not compared.)
    pub fn same_periods(&self, other: &WeekSchedule) -> bool {
        self.days
            .iter()
            .zip(&other.days)
            .all(|(a, b)| a.periods == b.periods)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn day(v: Value) -> DaySchedule {
        DaySchedule::from_json(&v)
    }

    fn p(a: &str, b: &str, s: &str) -> Value {
        json!({"startTimeFromMidnight": a, "endTimeFromMidnight": b, "state": s})
    }

    fn t(s: &str) -> TimeSpan {
        TimeSpan::parse(s).unwrap()
    }

    #[test]
    fn a_proper_day_validates_and_answers_state_at() {
        let d = day(json!([
            p("00:00:00", "05:00:00", "Away"),
            p("05:00:00", "08:00:00", "AtHome"),
            p("08:00:00", "1.00:00:00", "Away")
        ]));
        assert!(d.validate(&PeriodState::room_states()).is_empty());
        assert_eq!(d.state_at(t("00:00:00")), Some(&PeriodState::Away));
        assert_eq!(d.state_at(t("04:59:59")), Some(&PeriodState::Away));
        assert_eq!(d.state_at(t("05:00:00")), Some(&PeriodState::AtHome));
        assert_eq!(d.state_at(t("07:59:59")), Some(&PeriodState::AtHome));
        assert_eq!(d.state_at(t("23:59:59")), Some(&PeriodState::Away));
        // 24:00 is the next day's 00:00, not this day.
        assert_eq!(d.state_at(TimeSpan::DAY), None);
    }

    #[test]
    fn every_kind_of_fault_is_found() {
        let allowed = PeriodState::room_states();
        assert_eq!(day(json!([])).validate(&allowed), vec![DayProblem::Empty]);
        assert_eq!(day(Value::Null).validate(&allowed), vec![DayProblem::Empty]);
        let late = day(json!([p("01:00:00", "23:00:00", "Away")]));
        assert_eq!(
            late.validate(&allowed),
            vec![
                DayProblem::DoesNotStartAtMidnight(t("01:00:00")),
                DayProblem::DoesNotEndAtMidnight(t("23:00:00")),
            ]
        );
        let gap = day(json!([
            p("00:00:00", "06:00:00", "Away"),
            p("07:00:00", "1.00:00:00", "AtHome")
        ]));
        assert_eq!(
            gap.validate(&allowed),
            vec![DayProblem::Gap {
                from: t("06:00:00"),
                to: t("07:00:00")
            }]
        );
        let overlap = day(json!([
            p("00:00:00", "08:00:00", "Away"),
            p("07:00:00", "1.00:00:00", "AtHome")
        ]));
        assert_eq!(
            overlap.validate(&allowed),
            vec![DayProblem::Overlap {
                from: t("07:00:00"),
                to: t("08:00:00")
            }]
        );
        let empty = day(json!([
            p("00:00:00", "00:00:00", "Away"),
            p("00:00:00", "1.00:00:00", "Away")
        ]));
        assert_eq!(
            empty.validate(&allowed),
            vec![DayProblem::EmptyPeriod {
                start: TimeSpan::ZERO,
                end: TimeSpan::ZERO
            }]
        );
        // Asleep is fine for the system, not for a room; an unknown state is never allowed.
        let asleep = day(json!([p("00:00:00", "1.00:00:00", "Asleep")]));
        assert!(!asleep.validate(&allowed).is_empty());
        assert!(asleep.validate(&PeriodState::system_states()).is_empty());
        let odd = day(json!([p("00:00:00", "1.00:00:00", "Party")]));
        assert_eq!(
            odd.validate(&PeriodState::system_states()),
            vec![DayProblem::StateNotAllowed(PeriodState::Other(
                "Party".into()
            ))]
        );
        // A period that cannot be read is dropped from the day but reported.
        let broken = day(json!([p("00:00:00", "1.00:00:00", "Away"), {"state": "AtHome"}, "x"]));
        assert_eq!(broken.periods.len(), 1);
        assert_eq!(broken.unreadable.len(), 2);
        assert_eq!(broken.validate(&allowed).len(), 2);
        assert!(DayProblem::Empty.to_string().contains("no periods"));
        // Past 24:00 is its own fault, also in the middle of a day.
        let past = day(json!([
            p("00:00:00", "1.01:00:00", "Away"),
            p("1.01:00:00", "1.00:00:00", "Away")
        ]));
        assert!(
            past.validate(&allowed)
                .iter()
                .any(|x| matches!(x, DayProblem::PastMidnight(_)))
        );
    }

    #[test]
    fn weeks_days_and_equality() {
        let d = json!([p("00:00:00", "1.00:00:00", "Away")]);
        let mut o = serde_json::Map::new();
        for day in Weekday::ALL {
            o.insert(day.key().into(), d.clone());
        }
        let week = WeekSchedule::from_json(&Value::Object(o.clone())).unwrap();
        assert!(week.is_valid(&PeriodState::room_states()));
        assert_eq!(
            week.state_at(Weekday::Sunday, t("12:00")),
            Some(&PeriodState::Away)
        );
        // A Wednesday, 16:49:02
        let when = super::super::Timestamp::parse("2026-11-04T16:49:02").unwrap();
        assert_eq!(week.state_at_local(&when.local), Some(&PeriodState::Away));
        o.remove("friday");
        o.insert("holiday".into(), d.clone());
        let partial = WeekSchedule::from_json(&Value::Object(o)).unwrap();
        assert_eq!(partial.ignored_keys, vec!["holiday".to_owned()]);
        let problems = partial.validate(&PeriodState::room_states());
        assert_eq!(problems, vec![(Weekday::Friday, DayProblem::Empty)]);
        assert!(!partial.same_periods(&week));
        assert!(week.same_periods(&week.clone()));
        assert!(WeekSchedule::from_json(&json!([1])).is_err());
    }

    #[test]
    fn schedules_write_back_as_they_were_read() {
        let d = json!([
            p("00:00:00", "06:00:00", "Away"),
            p("06:00:00", "1.00:00:00", "AtHome")
        ]);
        let read = DaySchedule::from_json(&d);
        assert_eq!(read.to_json(), d);
        let mut week = WeekSchedule::default();
        for day in Weekday::ALL {
            week.set_day(day, read.clone());
        }
        assert_eq!(
            week.days_json(&[Weekday::Sunday, Weekday::Monday]),
            json!({"monday": d, "sunday": d})
        );
        assert!(week.same_on(&week.clone(), &Weekday::ALL));
        let mut other = week.clone();
        other.set_day(Weekday::Friday, DaySchedule::default());
        assert!(other.same_on(&week, &[Weekday::Monday]));
        assert!(!other.same_on(&week, &[Weekday::Friday]));
    }
}
