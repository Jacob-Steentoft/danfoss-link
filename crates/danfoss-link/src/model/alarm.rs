//! Alarms (`/api/alarms`): batteries, dead devices, sensor faults, the ventilation unit.
//!
//! This is the only way to learn about batteries and radio: the controller reports no battery
//! level or signal strength per thermostat.

use super::alarm_texts::readable;
use super::enums::AlarmLevel;
use super::room::RoomDetail;
use super::time::Timestamp;
use super::util;
use serde_json::Value;

/// The device an alarm is about (`node`). Seen on firmware 4.2.1797: `"RS-007"` (a room
/// thermostat) and `"HRV-005|Ventilation unit"` (the ventilation unit, with its name). The
/// reference also shows `"FT-016|Towel rail"` (a floor thermostat).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlarmNode {
    /// The text exactly as the controller sent it.
    pub text: String,
    /// The kind (`RS`, `HRV`, `FT`), if the text has the form `KIND-NUMBER`.
    pub kind: Option<String>,
    /// The number after the dash (`012` is 12), if the text has that form.
    pub number: Option<u32>,
    /// The name after `|`, if there is one.
    pub name: Option<String>,
}

impl AlarmNode {
    /// Split `KIND-NUMBER|name`; text of another form keeps `text` and the parts that fit.
    pub fn parse(text: &str) -> Self {
        let (head, name) = match text.split_once('|') {
            Some((h, n)) => (h, Some(n.trim().to_owned()).filter(|n| !n.is_empty())),
            None => (text, None),
        };
        let (kind, number) = match head.rsplit_once('-') {
            Some((k, n))
                if !k.is_empty()
                    && k.bytes().all(|b| b.is_ascii_alphanumeric())
                    && !n.is_empty()
                    && n.bytes().all(|b| b.is_ascii_digit()) =>
            {
                (Some(k.to_owned()), n.parse().ok())
            }
            _ => (None, None),
        };
        Self {
            text: text.to_owned(),
            kind,
            number,
            name,
        }
    }
}

/// The room an alarm names: the reference says a number, a numeric text, or (on some firmware)
/// the room's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlarmRoom {
    /// A room id (a number, or text that is a whole number).
    Id(i64),
    /// A room name (seen on firmware 4.2.1797: `"Bathroom 1"`).
    Name(String),
}

impl AlarmRoom {
    fn from_json(v: &Value) -> Option<Self> {
        match v {
            Value::Number(n) => n.as_i64().map(Self::Id),
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) => Some(
                s.trim()
                    .parse::<i64>()
                    .map_or_else(|_| Self::Name(s.clone()), Self::Id),
            ),
            _ => None,
        }
    }
}

/// One alarm.
#[derive(Debug, Clone, PartialEq)]
pub struct Alarm {
    pub id: i64,
    /// When it was raised, in the controller's local time (no zone).
    pub created: Option<Timestamp>,
    pub level: Option<AlarmLevel>,
    pub node: Option<AlarmNode>,
    pub room: Option<AlarmRoom>,
    /// The id of the Android string for the title (`IDS_UA1_..._ALERT`).
    pub title_text_id: Option<String>,
    pub description_text_id: Option<String>,
    /// Only some alarms have one.
    pub help_text_id: Option<String>,
    pub is_read: Option<bool>,
    /// The alarm's JSON exactly as the controller sent it.
    pub raw: Value,
}

impl Alarm {
    /// Read one alarm; only a missing or non-integer `id` is an error.
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = util::object(v, "an alarm")?;
        let id = util::integer(o, "id").ok_or("the alarm has no integer id")?;
        Ok(Self {
            id,
            created: util::text(o, "createdDate").and_then(|t| Timestamp::parse(&t).ok()),
            level: util::enum_of(o, "level"),
            node: util::text(o, "node")
                .filter(|n| !n.is_empty())
                .map(|n| AlarmNode::parse(&n)),
            room: o.get("room").and_then(AlarmRoom::from_json),
            title_text_id: util::text(o, "titleTextId"),
            description_text_id: util::text(o, "descriptionTextId"),
            help_text_id: util::text(o, "helpTextId"),
            is_read: util::boolean(o, "isRead"),
            raw: v.clone(),
        })
    }

    /// Not read yet (an alarm with no `isRead` counts as unread, as in the reference).
    pub fn is_unread(&self) -> bool {
        self.is_read != Some(true)
    }

    /// The title in English; the id itself if it is not in the table.
    pub fn title(&self) -> Option<String> {
        self.title_text_id.as_deref().map(readable)
    }

    /// The description in English; the id itself if it is not in the table.
    pub fn description(&self) -> Option<String> {
        self.description_text_id.as_deref().map(readable)
    }

    /// The help text; the table has none of them, so this is the id.
    pub fn help(&self) -> Option<String> {
        self.help_text_id.as_deref().map(readable)
    }

    fn ids(&self) -> impl Iterator<Item = &str> {
        [
            &self.title_text_id,
            &self.description_text_id,
            &self.help_text_id,
        ]
        .into_iter()
        .flatten()
        .map(String::as_str)
    }

    /// Is this about a low battery? (An id with `BATTERY_LOW` in it.)
    pub fn is_battery_low(&self) -> bool {
        self.ids().any(|i| i.contains("BATTERY_LOW"))
    }

    /// Is this about a critical battery?
    pub fn is_battery_critical(&self) -> bool {
        self.ids().any(|i| i.contains("BATTERY_CRITICAL"))
    }

    /// Low or critical battery.
    pub fn is_battery(&self) -> bool {
        self.is_battery_low() || self.is_battery_critical()
    }

    /// Is a device not answering? (`NODE_DEAD`.)
    pub fn is_node_dead(&self) -> bool {
        self.ids().any(|i| i.contains("NODE_DEAD"))
    }

    /// Is this about the ventilation unit (Danfoss Air, `HRV`)? By the node's kind or by an id
    /// with `_HRV_` in it.
    pub fn is_ventilation(&self) -> bool {
        self.node
            .as_ref()
            .and_then(|n| n.kind.as_deref())
            .is_some_and(|k| k.eq_ignore_ascii_case("HRV"))
            || self.ids().any(|i| i.contains("_HRV_"))
    }

    /// The id of the room it is about, if it names one that is in `rooms` (or a number).
    pub fn room_id(&self, rooms: &[RoomDetail]) -> Option<i64> {
        match self.room.as_ref()? {
            AlarmRoom::Id(id) => Some(*id),
            AlarmRoom::Name(name) => rooms
                .iter()
                .find(|r| r.name.as_deref() == Some(name.as_str()))
                .map(|r| r.id),
        }
    }

    /// The room it is about, if it names one that is in `rooms`.
    pub fn room<'a>(&self, rooms: &'a [RoomDetail]) -> Option<&'a RoomDetail> {
        let id = self.room_id(rooms)?;
        rooms.iter().find(|r| r.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nodes() {
        let n = AlarmNode::parse("RS-007");
        assert_eq!(
            (n.kind.as_deref(), n.number, n.name),
            (Some("RS"), Some(7), None)
        );
        let n = AlarmNode::parse("HRV-005|Ventilation unit");
        assert_eq!(
            (n.kind.as_deref(), n.number, n.name.as_deref()),
            (Some("HRV"), Some(5), Some("Ventilation unit"))
        );
        assert_eq!(n.text, "HRV-005|Ventilation unit");
        let n = AlarmNode::parse("FT-016|Towel rail|extra");
        assert_eq!(
            (n.number, n.name.as_deref()),
            (Some(16), Some("Towel rail|extra"))
        );
        for odd in ["", "Gateway", "-5", "RS-", "RS-x1", "a b-3"] {
            let n = AlarmNode::parse(odd);
            assert_eq!((n.kind, n.number), (None, None), "{odd:?}");
            assert_eq!(n.text, odd);
        }
        assert_eq!(
            AlarmNode::parse("Gateway|Main").name.as_deref(),
            Some("Main")
        );
        assert_eq!(AlarmNode::parse("RS-1|").name, None);
    }

    #[test]
    fn rooms_in_every_form() {
        let r = |v: Value| Alarm::from_json(&json!({"id": 1, "room": v})).unwrap().room;
        assert_eq!(r(json!(3)), Some(AlarmRoom::Id(3)));
        assert_eq!(r(json!("3")), Some(AlarmRoom::Id(3)));
        assert_eq!(r(json!(" 3 ")), Some(AlarmRoom::Id(3)));
        assert_eq!(
            r(json!("Gæsteloft")),
            Some(AlarmRoom::Name("Gæsteloft".into()))
        );
        assert_eq!(r(json!(null)), None);
        assert_eq!(r(json!("")), None);
        assert_eq!(r(json!(1.5)), None);
        assert_eq!(r(json!([1])), None);
    }

    #[test]
    fn tolerance() {
        assert!(Alarm::from_json(&json!({"level": "Warning"})).is_err());
        assert!(Alarm::from_json(&json!({"id": "7"})).is_err());
        assert!(Alarm::from_json(&json!(5)).is_err());
        let a = Alarm::from_json(
            &json!({"id": 7, "node": null, "level": null, "createdDate": "garbage",
            "titleTextId": null, "isRead": "yes", "newField": [1]}),
        )
        .unwrap();
        assert!(a.node.is_none() && a.level.is_none() && a.created.is_none());
        assert!(a.title_text_id.is_none() && a.is_read.is_none());
        assert!(a.is_unread());
        assert_eq!(a.raw["newField"], json!([1]));
        let a = Alarm::from_json(
            &json!({"id": 7, "level": "Catastrophe", "titleTextId": "IDS_NOT_KNOWN"}),
        )
        .unwrap();
        assert_eq!(a.level, Some(AlarmLevel::Other("Catastrophe".into())));
        assert_eq!(a.title().as_deref(), Some("IDS_NOT_KNOWN"));
        assert!(!a.is_battery() && !a.is_ventilation() && !a.is_node_dead());
    }
}
