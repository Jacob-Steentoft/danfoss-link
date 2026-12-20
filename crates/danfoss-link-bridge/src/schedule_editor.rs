//! A schedule editor made of dropdowns, so that nobody has to type a time.
//!
//! The dashboard shows the week as an overview (the text entities of [`super::schedule_entities`],
//! which stay as they are and remain the way to set a day by text) and offers this editor:
//! choose the days, choose from/to times in quarter hours, press Save.
//!
//! # Entities, for each schedule owner
//!
//! With the same owners, name prefix `<P>` (`Living zone`; none for a room), device and
//! availability as the text entities (they depend on the same read: unavailable until the
//! owner's schedule has been read, and when it is stale):
//!
//! | Name | Kind | Meaning |
//! |---|---|---|
//! | `<P> editor days` | select (config) | `Weekdays`, `Weekend`, `Monday`, ... `Sunday`; `Weekdays` after a start |
//! | `<P> editor from 1`, `... to 1`, `... from 2`, `... to 2`, `... from 3`, `... to 3` | select (config) | the at-home periods of the draft; `-` is a slot that is not used. `from` runs `-`, `00:00` to `23:45`, `to` runs `-`, `00:15` to `24:00` |
//! | `<P> editor save` | button (config) | writes the draft |
//! | `<P> editor draft` | sensor | the draft as the day text (`06:00-08:00, 16:00-22:00`, `away`, `00:00-24:00`) or `not valid`; attributes `days`, `valid`, `changed`, `problem` (only when not valid) |
//!
//! Unique ids are `danfoss_link_<base>_editor_<what>` (`<base>` is `<zone>_zone`, such as
//! `living_zone`, or the room's slug), topics `danfoss/_system/living_zone_editor_<what>` for a
//! zone and `danfoss/<room>/editor_<what>` for a room (commands: the same with `/set`; the draft
//! sensor's attributes: `..._editor_draft_attributes`).
//!
//! # The draft
//!
//! Kept in memory (a restart forgets it and loads from the controller). Choosing a
//! time changes the draft only; nothing is sent. It is published at once.
//!
//! - **Loading.** When the days change, and at the first read, the slots are filled from the
//!   controller's schedule of the day (for a group: of its first day; `changed` is then true when
//!   the days differ). A day that is not readable, has a time off the quarter hour or has more than
//!   three at-home periods gets `-` in every slot and a draft that is `not valid`, with a sentence
//!   that says so.
//! - **Not clobbering.** While the person has changed a slot since the last load (the draft is
//!   "dirty"), a new reading of the controller does not touch the slots. A clean draft is loaded
//!   again when the controller's schedule for the days changes. Changing the days always loads.
//! - **Valid** is every used slot having a start and an end, the end after the start, no overlap
//!   (touching periods are one), in any order. All slots `-` is valid: `away`.
//! - **Save** hands the draft text to the very same code as a text typed into the owner's text
//!   entity for those days ([`super::live_controls::command`]): one request for a group, every
//!   check, the queue, the read-back, the same "Last command". A draft that is not valid sends
//!   nothing and "Last command" is `refused` with the sentence. Once the controller shows what was
//!   saved the draft is clean again.

use std::collections::BTreeMap;

use danfoss_link::model::{WeekSchedule, Weekday};
use serde_json::json;

use super::ids::Naming;
use super::live_controls::{self, Inputs};
use super::live_house::{Item, Look, PLAIN, config};
use super::schedule_entities::{
    Group, OwnerInfo, OwnerKey, day_periods, format_periods, short_day_name,
};

/// The most at-home periods the editor has room for.
pub const SLOTS: usize = 3;

/// What an editor control is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorControl {
    Days,
    /// `from N` (N from 1).
    From(usize),
    /// `to N`.
    To(usize),
    Save,
}

impl EditorControl {
    /// The name in topics and ids: `editor_days`, `editor_from_1`, `editor_save`.
    #[must_use]
    pub fn name(self) -> String {
        match self {
            Self::Days => "editor_days".to_owned(),
            Self::From(n) => format!("editor_from_{n}"),
            Self::To(n) => format!("editor_to_{n}"),
            Self::Save => "editor_save".to_owned(),
        }
    }

    fn all() -> Vec<Self> {
        let mut all = vec![Self::Days];
        for n in 1..=SLOTS {
            all.push(Self::From(n));
            all.push(Self::To(n));
        }
        all.push(Self::Save);
        all
    }

    /// The name of the entity after the owner's: `editor days`, `editor from 1`.
    fn label(self) -> String {
        self.name().replace('_', " ")
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::all().into_iter().find(|c| c.name() == name)
    }
}

/// What a command topic of the editor names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorTarget {
    pub owner: OwnerKey,
    pub what: EditorControl,
}

/// `danfoss/_system/living_zone_editor_<what>/set` or `danfoss/<room>/editor_<what>/set`.
#[must_use]
pub fn parse_topic(first: &str, second: &str) -> Option<EditorTarget> {
    if first == "_system" {
        let at = second.rfind("_zone_")?;
        let zone = &second[..at];
        if zone.is_empty() {
            return None;
        }
        return Some(EditorTarget {
            owner: OwnerKey::Zone(zone.to_owned()),
            what: EditorControl::from_name(&second[at + "_zone_".len()..])?,
        });
    }
    Some(EditorTarget {
        owner: OwnerKey::Room(first.to_owned()),
        what: EditorControl::from_name(second)?,
    })
}

fn topic_of(naming: &Naming, owner: &OwnerKey, name: &str) -> String {
    match owner {
        OwnerKey::Zone(_) => naming.system_topic(&format!("{}_{name}", owner.suffix_base())),
        OwnerKey::Room(slug) => naming.room_topic(slug, name),
    }
}

// ------------------------------------------------------------------------------ the options

/// `-`, `00:00` ... `23:45` for a start, `-`, `00:15` ... `24:00` for an end.
#[must_use]
pub fn time_options(is_end: bool) -> Vec<String> {
    let mut options = vec!["-".to_owned()];
    let range = if is_end { 1..=96 } else { 0..=95 };
    options.extend(range.map(|quarter| time_text(quarter * 15)));
    options
}

fn time_text(minutes: u32) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// What the dropdown shows for a slot.
fn slot_text(slot: Option<u32>) -> String {
    slot.map_or_else(|| "-".to_owned(), time_text)
}

/// The options of the days select.
#[must_use]
pub fn days_options() -> Vec<String> {
    Group::ALL.iter().map(|g| days_text(*g)).collect()
}

/// `Weekdays`, `Weekend`, `Monday`...
fn days_text(group: Group) -> String {
    let label = group.label();
    let mut chars = label.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// The days of an option of the days select.
#[must_use]
pub fn parse_days(option: &str) -> Option<Group> {
    Group::ALL.into_iter().find(|g| days_text(*g) == option)
}

/// A slot's option: `Some(None)` for `-`, `Some(Some(minutes))`; `None` for anything that is not
/// an option.
#[must_use]
pub fn parse_slot(option: &str, is_end: bool) -> Option<Option<u32>> {
    if option == "-" {
        return Some(None);
    }
    time_options(is_end)
        .iter()
        .position(|o| o == option)
        .and_then(|at| u32::try_from(at).ok())
        .map(|at| {
            let quarters = if is_end { at } else { at - 1 };
            Some(quarters * 15)
        })
        .filter(|_| option != "-")
}

// ------------------------------------------------------------------------------ the draft

/// What a draft says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    /// The day text, when the draft is valid.
    pub text: Option<String>,
    /// Why not, in a sentence.
    pub problem: Option<String>,
    /// The periods when valid.
    pub periods: Vec<(u32, u32)>,
}

/// One owner's editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    pub days: Group,
    /// from 1, to 1, from 2, to 2, from 3, to 3 (`None`: `-`).
    pub slots: [Option<u32>; SLOTS * 2],
    /// A slot was changed since the last load.
    pub dirty: bool,
    /// Why what was loaded cannot be an editable draft.
    load_problem: Option<String>,
    /// What the controller had for each of the days when this was loaded.
    seen: Vec<String>,
    /// The periods that were handed to the write path by Save, and for which days: when the
    /// controller shows them the draft is clean.
    saved: Option<(Group, Vec<(u32, u32)>)>,
}

fn day_name(day: Weekday) -> String {
    short_day_name(day, true)
}

fn texts_of(week: &WeekSchedule, group: Group) -> Vec<String> {
    group
        .days()
        .into_iter()
        .map(|d| super::schedule_entities::day_text(week.day(d)))
        .collect()
}

impl Editor {
    /// A new one, loaded from the controller's schedule.
    #[must_use]
    pub fn loaded(days: Group, week: &WeekSchedule) -> Self {
        let mut editor = Self {
            days,
            slots: [None; SLOTS * 2],
            dirty: false,
            load_problem: None,
            seen: Vec::new(),
            saved: None,
        };
        editor.load(week);
        editor
    }

    /// Fills the slots from the controller (the first day of the group).
    fn load(&mut self, week: &WeekSchedule) {
        self.dirty = false;
        self.saved = None;
        self.slots = [None; SLOTS * 2];
        self.load_problem = None;
        self.seen = texts_of(week, self.days);
        let first = self.days.days()[0];
        match day_periods(week.day(first)) {
            None => {
                self.load_problem = Some(format!(
                    "{} is not readable, so it cannot be changed here. Set it with its text, or \
                     pick other days.",
                    day_name(first)
                ));
            }
            Some(periods) if periods.len() > SLOTS => {
                self.load_problem = Some(format!(
                    "{} has {} at-home periods and the editor has room for {SLOTS}. Set it with \
                     its text, or pick other days.",
                    day_name(first),
                    periods.len()
                ));
            }
            Some(periods) if periods.iter().any(|(s, e)| s % 15 != 0 || e % 15 != 0) => {
                self.load_problem = Some(format!(
                    "{} has a time that is not on a quarter hour, so it cannot be changed here. \
                     Set it with its text, or pick other days.",
                    day_name(first)
                ));
            }
            Some(periods) => {
                for (n, (start, end)) in periods.iter().enumerate() {
                    self.slots[2 * n] = Some(*start);
                    self.slots[2 * n + 1] = Some(*end);
                }
            }
        }
    }

    /// The draft: valid, or why not.
    #[must_use]
    pub fn draft(&self) -> Draft {
        let invalid = |why: String| Draft {
            text: None,
            problem: Some(why),
            periods: Vec::new(),
        };
        if let Some(why) = &self.load_problem {
            return invalid(why.clone());
        }
        let mut used: Vec<(usize, u32, u32)> = Vec::new();
        for n in 0..SLOTS {
            match (self.slots[2 * n], self.slots[2 * n + 1]) {
                (None, None) => {}
                (Some(start), Some(end)) => {
                    if end < start {
                        return invalid(format!("Period {} ends before it starts.", n + 1));
                    }
                    if end == start {
                        return invalid(format!(
                            "Period {} is empty: it ends when it starts.",
                            n + 1
                        ));
                    }
                    used.push((n + 1, start, end));
                }
                _ => {
                    return invalid(format!("Period {} needs both a start and an end.", n + 1));
                }
            }
        }
        // Overlap: any two, named by their numbers.
        for (a, first) in used.iter().enumerate() {
            for second in &used[a + 1..] {
                if first.1 < second.2 && second.1 < first.2 {
                    return invalid(format!("Periods {} and {} overlap.", first.0, second.0));
                }
            }
        }
        used.sort_by_key(|(_, start, _)| *start);
        let mut periods: Vec<(u32, u32)> = Vec::new();
        for (_, start, end) in used {
            match periods.last_mut() {
                Some(last) if last.1 == start => last.1 = end,
                _ => periods.push((start, end)),
            }
        }
        Draft {
            text: Some(format_periods(&periods)),
            problem: None,
            periods,
        }
    }

    /// Does the draft differ from what the controller has for the days? (A draft that is not
    /// valid is something to look at: true.)
    #[must_use]
    pub fn changed(&self, week: &WeekSchedule) -> bool {
        let draft = self.draft();
        if draft.text.is_none() {
            return true;
        }
        self.days
            .days()
            .into_iter()
            .any(|d| day_periods(week.day(d)).as_ref() != Some(&draft.periods))
    }

    /// The days the draft is for.
    #[must_use]
    pub fn group(&self) -> Group {
        self.days
    }

    /// Remembers what Save handed over.
    pub fn remember_save(&mut self, periods: Vec<(u32, u32)>) {
        self.saved = Some((self.days, periods));
    }
}

/// The editors of all owners.
#[derive(Debug, Default)]
pub struct Editors {
    by_owner: BTreeMap<OwnerKey, Editor>,
}

impl Editors {
    #[must_use]
    pub fn get(&self, owner: &OwnerKey) -> Option<&Editor> {
        self.by_owner.get(owner)
    }

    /// Looks at what the controller has: a new owner gets an editor (`Weekdays`, loaded), a clean
    /// editor is loaded again when the controller's schedule for its days changed, a dirty one
    /// is left alone (unless what was saved is what the controller shows now).
    pub fn sync(&mut self, owners: &[OwnerInfo<'_>]) {
        for owner in owners {
            let Some(week) = owner.week else { continue };
            match self.by_owner.get_mut(&owner.key) {
                None => {
                    self.by_owner
                        .insert(owner.key.clone(), Editor::loaded(Group::Weekdays, week));
                }
                Some(editor) => {
                    let saved_is_shown = editor.dirty
                        && editor.saved.as_ref().is_some_and(|(group, periods)| {
                            *group == editor.days
                                && editor
                                    .days
                                    .days()
                                    .into_iter()
                                    .all(|d| day_periods(week.day(d)).as_ref() == Some(periods))
                        });
                    if saved_is_shown
                        || (!editor.dirty && texts_of(week, editor.days) != editor.seen)
                    {
                        editor.load(week);
                    }
                }
            }
        }
    }

    /// The days select was changed: load them (the draft of the others is dropped).
    pub fn select_days(&mut self, owner: &OwnerKey, days: Group, week: &WeekSchedule) {
        self.by_owner
            .insert(owner.clone(), Editor::loaded(days, week));
    }

    /// A slot was changed. `false` when there is no editor.
    pub fn set_slot(&mut self, owner: &OwnerKey, slot: usize, value: Option<u32>) -> bool {
        let Some(editor) = self.by_owner.get_mut(owner) else {
            return false;
        };
        editor.slots[slot] = value;
        editor.dirty = true;
        editor.load_problem = None;
        editor.saved = None;
        true
    }

    pub fn get_mut(&mut self, owner: &OwnerKey) -> Option<&mut Editor> {
        self.by_owner.get_mut(owner)
    }
}

// ------------------------------------------------------------------------------ the entities

/// The editor's entities of one owner, added to `items` (called for each owner by
/// [`super::schedule_entities::add`], which publishes the availability topics).
pub fn add(items: &mut Vec<Item>, i: &Inputs<'_>, owner: &OwnerInfo<'_>) {
    let own = i.naming.online_topic(&owner.key.online());
    let base = owner.key.suffix_base().to_owned();
    let editor = owner.week.and(i.editors.get(&owner.key));
    for what in EditorControl::all() {
        let name = owner.entity_name(&what.label());
        let suffix = format!("{base}_{}", what.name());
        let topic = topic_of(i.naming, &owner.key, &what.name());
        let command = format!("{topic}/set");
        let (component, config, state) = match what {
            EditorControl::Save => (
                "button",
                live_controls::control_config(
                    &suffix,
                    &name,
                    None,
                    &command,
                    &own,
                    i.naming,
                    &PLAIN,
                    &[],
                    true,
                ),
                None,
            ),
            EditorControl::Days => (
                "select",
                live_controls::control_config(
                    &suffix,
                    &name,
                    Some(&topic),
                    &command,
                    &own,
                    i.naming,
                    &PLAIN,
                    &[("options", json!(days_options()))],
                    true,
                ),
                editor.map(|e| days_text(e.days)),
            ),
            EditorControl::From(n) | EditorControl::To(n) => {
                let is_end = matches!(what, EditorControl::To(_));
                let slot = 2 * (n - 1) + usize::from(is_end);
                (
                    "select",
                    live_controls::control_config(
                        &suffix,
                        &name,
                        Some(&topic),
                        &command,
                        &own,
                        i.naming,
                        &PLAIN,
                        &[("options", json!(time_options(is_end)))],
                        true,
                    ),
                    editor.map(|e| slot_text(e.slots[slot])),
                )
            }
        };
        items.push(Item {
            component,
            object_id: format!("danfoss_{suffix}"),
            place: owner.place(i.naming),
            config,
            states: state.map(|s| (topic, s)).into_iter().collect(),
        });
    }
    // The draft.
    let topic = topic_of(i.naming, &owner.key, "editor_draft");
    let attributes = format!("{topic}_attributes");
    let suffix = format!("{base}_editor_draft");
    let mut states = Vec::new();
    if let (Some(editor), Some(week)) = (editor, owner.week) {
        let draft = editor.draft();
        let mut json = serde_json::Map::new();
        json.insert("days".into(), json!(days_text(editor.days)));
        json.insert("valid".into(), json!(draft.text.is_some()));
        json.insert("changed".into(), json!(editor.changed(week)));
        if let Some(problem) = &draft.problem {
            json.insert("problem".into(), json!(problem));
        }
        // The attributes first, then the state.
        states.push((
            attributes.clone(),
            serde_json::Value::Object(json).to_string(),
        ));
        states.push((
            topic.clone(),
            draft.text.unwrap_or_else(|| "not valid".to_owned()),
        ));
    }
    items.push(Item {
        component: "sensor",
        object_id: format!("danfoss_{suffix}"),
        place: owner.place(i.naming),
        config: config(
            &owner.entity_name("editor draft"),
            &suffix,
            &topic,
            &own,
            i.naming,
            &Look {
                attributes: Some(attributes),
                ..PLAIN
            },
            false,
        ),
        states,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule_entities::build_day;
    use danfoss_link::model::{DaySchedule, Period, PeriodState, TimeSpan};

    fn week_of(days: [&[(u32, u32)]; 7]) -> WeekSchedule {
        WeekSchedule::from_days(days.map(build_day))
    }

    const NORMAL: &[(u32, u32)] = &[(360, 480), (960, 1320)];

    fn normal_week() -> WeekSchedule {
        week_of([
            NORMAL,
            NORMAL,
            NORMAL,
            NORMAL,
            NORMAL,
            &[(420, 1320)],
            &[(420, 1320)],
        ])
    }

    fn slots(editor: &Editor) -> Vec<String> {
        editor.slots.iter().map(|s| slot_text(*s)).collect()
    }

    #[test]
    fn the_options_are_the_quarter_hours() {
        let from = time_options(false);
        let to = time_options(true);
        assert_eq!((from.len(), to.len()), (97, 97));
        assert_eq!(&from[..3], ["-", "00:00", "00:15"]);
        assert_eq!(from.last().unwrap(), "23:45");
        assert_eq!(&to[..3], ["-", "00:15", "00:30"]);
        assert_eq!(to.last().unwrap(), "24:00");
        for option in &from[1..] {
            let minutes = parse_slot(option, false).unwrap().unwrap();
            assert_eq!(&time_text(minutes), option);
        }
        for option in &to[1..] {
            let minutes = parse_slot(option, true).unwrap().unwrap();
            assert_eq!(&time_text(minutes), option);
        }
        assert_eq!(parse_slot("-", false), Some(None));
        assert_eq!(parse_slot("-", true), Some(None));
        for bad in ["", "24:00", "5:00", "05:10", "later", "00:00 "] {
            assert_eq!(parse_slot(bad, false), None, "{bad:?}");
        }
        assert_eq!(parse_slot("00:00", true), None);
        assert_eq!(
            days_options(),
            [
                "Weekdays",
                "Weekend",
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
                "Sunday"
            ]
        );
        for option in days_options() {
            assert_eq!(days_text(parse_days(&option).unwrap()), option);
        }
        assert_eq!(parse_days("weekdays"), None);
    }

    #[test]
    fn a_day_is_loaded_into_the_slots_and_a_group_that_agrees_is_unchanged() {
        let week = normal_week();
        let editor = Editor::loaded(Group::Day(Weekday::Monday), &week);
        assert_eq!(
            slots(&editor),
            ["06:00", "08:00", "16:00", "22:00", "-", "-"]
        );
        assert_eq!(
            editor.draft().text.as_deref(),
            Some("06:00-08:00, 16:00-22:00")
        );
        assert!(!editor.changed(&week));
        assert!(!editor.dirty);
        let editor = Editor::loaded(Group::Weekdays, &week);
        assert_eq!(
            editor.draft().text.as_deref(),
            Some("06:00-08:00, 16:00-22:00")
        );
        assert!(!editor.changed(&week));
        let editor = Editor::loaded(Group::Weekend, &week);
        assert_eq!(slots(&editor), ["07:00", "22:00", "-", "-", "-", "-"]);
    }

    #[test]
    fn a_group_that_differs_loads_its_first_day_and_is_changed() {
        let mut week = normal_week();
        week.set_day(Weekday::Wednesday, build_day(&[(0, 120)]));
        let editor = Editor::loaded(Group::Weekdays, &week);
        assert_eq!(
            slots(&editor),
            ["06:00", "08:00", "16:00", "22:00", "-", "-"]
        );
        assert!(editor.changed(&week), "saving it would change Wednesday");
        assert!(!editor.dirty);
        // A group whose first day is the odd one.
        week.set_day(Weekday::Monday, build_day(&[(0, 120)]));
        let editor = Editor::loaded(Group::Weekdays, &week);
        assert_eq!(slots(&editor), ["00:00", "02:00", "-", "-", "-", "-"]);
        assert!(editor.changed(&week));
    }

    #[test]
    fn a_day_with_no_period_and_a_day_at_home_all_day() {
        let week = week_of([&[], &[(0, 1440)], &[], &[], &[], &[], &[]]);
        let away = Editor::loaded(Group::Day(Weekday::Monday), &week);
        assert_eq!(slots(&away), ["-"; 6]);
        assert_eq!(away.draft().text.as_deref(), Some("away"));
        assert!(!away.changed(&week));
        let home = Editor::loaded(Group::Day(Weekday::Tuesday), &week);
        assert_eq!(slots(&home), ["00:00", "24:00", "-", "-", "-", "-"]);
        assert_eq!(home.draft().text.as_deref(), Some("00:00-24:00"));
        assert!(!home.changed(&week));
    }

    #[test]
    fn a_day_that_cannot_be_edited_says_so() {
        let mut week = normal_week();
        week.set_day(
            Weekday::Monday,
            DaySchedule::from_periods(vec![Period::new(
                TimeSpan::ZERO,
                TimeSpan::DAY,
                PeriodState::Asleep,
            )]),
        );
        week.set_day(
            Weekday::Tuesday,
            build_day(&[(60, 120), (180, 240), (300, 360), (420, 480)]),
        );
        week.set_day(Weekday::Wednesday, build_day(&[(310, 480)]));
        for (day, mentions) in [
            (Weekday::Monday, "Monday is not readable"),
            (Weekday::Tuesday, "Tuesday has 4 at-home periods"),
            (
                Weekday::Wednesday,
                "Wednesday has a time that is not on a quarter hour",
            ),
        ] {
            let editor = Editor::loaded(Group::Day(day), &week);
            assert_eq!(slots(&editor), ["-"; 6]);
            let draft = editor.draft();
            assert_eq!(draft.text, None);
            assert!(draft.problem.unwrap().contains(mentions), "{day}");
            assert!(editor.changed(&week));
        }
    }

    fn with_slots(slots: [Option<u32>; 6]) -> Editor {
        let mut editor = Editor::loaded(Group::Day(Weekday::Monday), &normal_week());
        editor.slots = slots;
        editor
    }

    #[test]
    fn every_problem_is_a_sentence_that_names_the_slot() {
        let s = Some;
        let problem = |slots| with_slots(slots).draft().problem.unwrap();
        assert_eq!(
            problem([s(300), None, None, None, None, None]),
            "Period 1 needs both a start and an end."
        );
        assert_eq!(
            problem([s(300), s(480), None, s(600), None, None]),
            "Period 2 needs both a start and an end."
        );
        assert_eq!(
            problem([None, None, None, None, None, s(600)]),
            "Period 3 needs both a start and an end."
        );
        assert_eq!(
            problem([s(480), s(300), None, None, None, None]),
            "Period 1 ends before it starts."
        );
        assert_eq!(
            problem([s(300), s(480), s(600), s(480), None, None]),
            "Period 2 ends before it starts."
        );
        assert_eq!(
            problem([s(300), s(300), None, None, None, None]),
            "Period 1 is empty: it ends when it starts."
        );
        assert_eq!(
            problem([s(300), s(480), s(420), s(600), None, None]),
            "Periods 1 and 2 overlap."
        );
        assert_eq!(
            problem([s(300), s(480), None, None, s(60), s(360)]),
            "Periods 1 and 3 overlap."
        );
        // A period inside another.
        assert_eq!(
            problem([s(300), s(900), s(420), s(480), None, None]),
            "Periods 1 and 2 overlap."
        );
    }

    #[test]
    fn a_valid_draft_is_in_any_order_and_touching_periods_are_one() {
        let s = Some;
        let text = |slots| with_slots(slots).draft().text;
        assert_eq!(
            text([s(960), s(1320), s(360), s(480), None, None]).as_deref(),
            Some("06:00-08:00, 16:00-22:00")
        );
        assert_eq!(
            text([s(480), s(600), s(300), s(480), None, None]).as_deref(),
            Some("05:00-10:00")
        );
        assert_eq!(
            text([s(1200), s(1440), None, None, s(0), s(60)]).as_deref(),
            Some("00:00-01:00, 20:00-24:00")
        );
        assert_eq!(text([None; 6]).as_deref(), Some("away"));
        // Changed or not, against Monday's 06:00-08:00, 16:00-22:00.
        let week = normal_week();
        assert!(!with_slots([s(960), s(1320), s(360), s(480), None, None]).changed(&week));
        assert!(with_slots([s(300), s(480), None, None, None, None]).changed(&week));
        assert!(with_slots([s(300), None, None, None, None, None]).changed(&week));
    }

    #[test]
    fn a_new_reading_does_not_overwrite_a_dirty_draft_but_reloads_a_clean_one() {
        let owner = OwnerKey::living_zone();
        let week = normal_week();
        let info = |week| OwnerInfo {
            key: OwnerKey::living_zone(),
            name: "Living zone".to_owned(),
            room: None,
            week: Some(week),
            fresh: true,
        };
        let mut editors = Editors::default();
        editors.sync(&[info(&week)]);
        assert_eq!(editors.get(&owner).unwrap().days, Group::Weekdays);
        // A clean draft follows the controller.
        let mut changed = normal_week();
        for day in &Weekday::ALL[..5] {
            changed.set_day(*day, build_day(&[(360, 420)]));
        }
        editors.sync(&[info(&changed)]);
        assert_eq!(
            slots(editors.get(&owner).unwrap()),
            ["06:00", "07:00", "-", "-", "-", "-"]
        );
        // A dirty one does not.
        assert!(editors.set_slot(&owner, 0, Some(0)));
        assert!(editors.get(&owner).unwrap().dirty);
        editors.sync(&[info(&week)]);
        let again = normal_week();
        editors.sync(&[info(&again)]);
        assert_eq!(
            slots(editors.get(&owner).unwrap()),
            ["00:00", "07:00", "-", "-", "-", "-"]
        );
        // Changing the days drops it.
        editors.select_days(&owner, Group::Day(Weekday::Saturday), &week);
        let editor = editors.get(&owner).unwrap();
        assert_eq!(editor.days, Group::Day(Weekday::Saturday));
        assert_eq!(slots(editor), ["07:00", "22:00", "-", "-", "-", "-"]);
        assert!(!editor.dirty);
        // No schedule read yet: no editor, and a slot cannot be set.
        let mut none = Editors::default();
        none.sync(&[OwnerInfo {
            week: None,
            ..info(&week)
        }]);
        assert!(none.get(&owner).is_none());
        assert!(!none.set_slot(&owner, 0, None));
    }

    #[test]
    fn once_the_controller_shows_what_was_saved_the_draft_is_clean_again() {
        let owner = OwnerKey::living_zone();
        let week = normal_week();
        let info = |week| OwnerInfo {
            key: OwnerKey::living_zone(),
            name: "Living zone".to_owned(),
            room: None,
            week: Some(week),
            fresh: true,
        };
        let mut editors = Editors::default();
        editors.sync(&[info(&week)]);
        editors.set_slot(&owner, 4, Some(0));
        editors.set_slot(&owner, 5, Some(60));
        let editor = editors.get_mut(&owner).unwrap();
        let periods = editor.draft().periods;
        assert_eq!(periods, [(0, 60), (360, 480), (960, 1320)]);
        editor.remember_save(periods.clone());
        // Not shown yet: still the person's draft.
        editors.sync(&[info(&week)]);
        assert!(editors.get(&owner).unwrap().dirty);
        let mut saved = normal_week();
        for day in &Weekday::ALL[..5] {
            saved.set_day(*day, build_day(&periods));
        }
        editors.sync(&[info(&saved)]);
        let editor = editors.get(&owner).unwrap();
        assert!(!editor.dirty);
        // In order, as the controller has it.
        assert_eq!(
            slots(editor),
            ["00:00", "01:00", "06:00", "08:00", "16:00", "22:00"]
        );
        assert!(!editor.changed(&saved));
    }

    #[test]
    fn the_topics_of_the_editor() {
        assert_eq!(
            parse_topic("_system", "living_zone_editor_days"),
            Some(EditorTarget {
                owner: OwnerKey::living_zone(),
                what: EditorControl::Days
            })
        );
        assert_eq!(
            parse_topic("bathroom_1", "editor_to_3"),
            Some(EditorTarget {
                owner: OwnerKey::Room("bathroom_1".into()),
                what: EditorControl::To(3)
            })
        );
        assert_eq!(
            parse_topic("bathroom_1", "editor_save"),
            Some(EditorTarget {
                owner: OwnerKey::Room("bathroom_1".into()),
                what: EditorControl::Save
            })
        );
        for (first, second) in [
            ("_system", "editor_days"),
            ("_system", "living_zone_editor_from_4"),
            ("_system", "living_zone_editor_draft"),
            ("living_room", "editor_from_0"),
            ("living_room", "schedule_monday"),
        ] {
            assert_eq!(parse_topic(first, second), None, "{first}/{second}");
        }
    }
}
