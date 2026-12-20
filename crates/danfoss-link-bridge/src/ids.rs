//! How things are named: the [`slug`] of a room name, and from it every MQTT topic, object id
//! and unique id ([`Naming`], [`RoomIds`]). Home Assistant keeps an entity and its history as
//! long as its unique id stays the same, so these strings are a contract with every existing
//! installation.

use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

/// The default first part of every topic of the bridge.
pub const DEFAULT_TOPIC_PREFIX: &str = "danfoss";
/// The default discovery prefix of Home Assistant.
pub const DEFAULT_DISCOVERY_PREFIX: &str = "homeassistant";
/// The default name of the bridge's devices in Home Assistant.
pub const DEFAULT_DEVICE_NAME: &str = "Danfoss Link";

/// The names of the topics and devices of one bridge: the topic prefix (`danfoss`) and the
/// name of its devices (`Danfoss Link`). The discovery prefix is the MQTT connection's
/// (`crabode_mqtt::entities::EntitiesBuilder::discovery_prefix`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Naming {
    prefix: String,
    device_name: String,
}

impl Default for Naming {
    fn default() -> Self {
        Self::new(DEFAULT_TOPIC_PREFIX, DEFAULT_DEVICE_NAME)
    }
}

impl Naming {
    /// `topic_prefix` loses a trailing `/`.
    #[must_use]
    pub fn new(topic_prefix: &str, device_name: &str) -> Self {
        Self {
            prefix: topic_prefix.trim_end_matches('/').to_owned(),
            device_name: device_name.to_owned(),
        }
    }

    /// The first part of every topic: `danfoss`.
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// The name of the house's device; a room's device is this and the room's name.
    #[must_use]
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// `danfoss/bridge/status`: `online` while the bridge is connected (retained, with the last
    /// will `offline`).
    #[must_use]
    pub fn status_topic(&self) -> String {
        format!("{}/bridge/status", self.prefix)
    }

    /// `danfoss/bridge/owner`: the mark of the instance that publishes (see [`crate::rival`]).
    #[must_use]
    pub fn owner_topic(&self) -> String {
        format!("{}/bridge/owner", self.prefix)
    }

    /// `danfoss/bridge/heartbeat`: the mark of the instance that publishes, sent again and again
    /// while it runs (not retained; see [`crate::rival`]). `heartbeat`, like `status` and
    /// `owner`, is never the last part of a room's topic.
    #[must_use]
    pub fn heartbeat_topic(&self) -> String {
        format!("{}/bridge/heartbeat", self.prefix)
    }

    /// `danfoss/#`: everything the bridge listens to.
    #[must_use]
    pub fn all_topics(&self) -> String {
        format!("{}/#", self.prefix)
    }

    /// `danfoss/+/set`: where Home Assistant sends a room's new target.
    #[must_use]
    pub fn room_commands(&self) -> String {
        format!("{}/+/set", self.prefix)
    }

    /// `danfoss/_system`: the base of the house's topics (`_system` is never the slug of a room,
    /// which never starts with `_`).
    #[must_use]
    pub fn system(&self) -> String {
        format!("{}/_system", self.prefix)
    }

    /// `danfoss/_system/<name>`.
    #[must_use]
    pub fn system_topic(&self, name: &str) -> String {
        format!("{}/_system/{name}", self.prefix)
    }

    /// `danfoss/_system/online/<read>`.
    #[must_use]
    pub fn online_topic(&self, read: &str) -> String {
        format!("{}/_system/online/{read}", self.prefix)
    }

    /// `danfoss/<slug>/<what>`.
    #[must_use]
    pub fn room_topic(&self, slug: &str, what: &str) -> String {
        format!("{}/{slug}/{what}", self.prefix)
    }

    /// The topics and ids of the room with this name at the controller.
    #[must_use]
    pub fn room(&self, name: &str) -> RoomIds {
        RoomIds {
            name: name.to_owned(),
            slug: slug(name),
            prefix: self.prefix.clone(),
        }
    }

    /// The parts of a topic after the prefix, or `None` for a topic that is not the bridge's.
    #[must_use]
    pub fn parts<'a>(&self, topic: &'a str) -> Option<Vec<&'a str>> {
        let rest = topic
            .strip_prefix(self.prefix.as_str())?
            .strip_prefix('/')?;
        Some(rest.split('/').collect())
    }
}

/// The slug of a room name: lower case, `æ` to `ae`, `ø` to `oe`, `å` to `aa`, then Unicode's
/// compatibility decomposition (NFKD), then every run of anything but `a`-`z` and `0`-`9`
/// becomes one `_`, and a `_` at either end is dropped. The same as this JavaScript:
///
/// ```js
/// const slug = s => s.toLowerCase().replace(/æ/g,'ae').replace(/ø/g,'oe').replace(/å/g,'aa')
///                    .normalize('NFKD').replace(/[^a-z0-9]+/g,'_').replace(/^_|_$/g,'');
/// ```
///
/// A combining mark becomes an underscore: `Müller` is `mu_ller`.
#[must_use]
pub fn slug(name: &str) -> String {
    let text = name
        .to_lowercase()
        .replace('æ', "ae")
        .replace('ø', "oe")
        .replace('å', "aa");
    let mut out = String::new();
    let mut in_run = false;
    for c in text.nfkd() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    let out = out.strip_prefix('_').unwrap_or(&out);
    out.strip_suffix('_').unwrap_or(out).to_owned()
}

/// The topics and ids of one room, all derived from the slug of its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomIds {
    /// The room's name as the controller gives it ("Living room").
    pub name: String,
    /// `slug(name)`.
    pub slug: String,
    /// The topic prefix.
    pub prefix: String,
}

impl RoomIds {
    /// `danfoss/<slug>`.
    #[must_use]
    pub fn base(&self) -> String {
        format!("{}/{}", self.prefix, self.slug)
    }

    /// `danfoss/<slug>/current`: the room temperature.
    #[must_use]
    pub fn current_topic(&self) -> String {
        format!("{}/current", self.base())
    }

    /// `danfoss/<slug>/target`: the target temperature.
    #[must_use]
    pub fn target_topic(&self) -> String {
        format!("{}/target", self.base())
    }

    /// `danfoss/<slug>/set`: a new target from Home Assistant.
    #[must_use]
    pub fn set_topic(&self) -> String {
        format!("{}/set", self.base())
    }

    /// `danfoss/<slug>/available`: `online` while the room's values are fresh.
    #[must_use]
    pub fn available_topic(&self) -> String {
        format!("{}/available", self.base())
    }

    /// `danfoss/<slug>/action`: `heating` or `idle`.
    #[must_use]
    pub fn action_topic(&self) -> String {
        format!("{}/action", self.base())
    }

    /// The object id of the climate entity: `danfoss_<slug>`.
    #[must_use]
    pub fn object_id(&self) -> String {
        format!("danfoss_{}", self.slug)
    }

    /// `danfoss_link_<slug>`: the unique id of the climate entity and the identifier of the
    /// room's device.
    #[must_use]
    pub fn unique_id(&self) -> String {
        format!("danfoss_link_{}", self.slug)
    }

    /// The discovery configuration of the room's climate entity, with the room's own limits.
    /// Available while both the bridge and the room are (`availability_mode` `all`).
    #[must_use]
    pub fn discovery_config(&self, min: f64, max: f64, status_topic: &str) -> Value {
        json!({
            "name": null,
            "unique_id": self.unique_id(),
            "availability": [
                {"topic": status_topic},
                {"topic": self.available_topic()},
            ],
            "availability_mode": "all",
            "modes": ["heat"],
            "current_temperature_topic": self.current_topic(),
            "temperature_state_topic": self.target_topic(),
            "temperature_command_topic": self.set_topic(),
            "action_topic": self.action_topic(),
            "min_temp": number(min),
            "max_temp": number(max),
            "temp_step": 0.5,
            "precision": 0.1,
            "temperature_unit": "C",
        })
    }
}

/// The devices' model text.
pub const MODEL: &str = "Danfoss Link CC";

/// 5 as `5` and 5.5 as `5.5`, the way `JSON.stringify` writes numbers.
fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 1e9 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// A temperature as JavaScript's `String(Number)` writes it: `21`, `20.6`.
#[must_use]
pub fn temperature_text(value: f64) -> String {
    format!("{value}")
}

/// A requested target rounded to a multiple of 0.5, halves up: `Math.round(t * 2) / 2`.
#[must_use]
pub fn round_to_half(value: f64) -> f64 {
    (value * 2.0 + 0.5).floor() / 2.0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lower case, æ to ae, ø to oe, å to aa, then every run of anything but a-z and 0-9
    /// becomes one `_`.
    const TEN: [(&str, &str); 10] = [
        ("Gang", "gang"),
        ("Kælder", "kaelder"),
        ("Påklædning", "paaklaedning"),
        ("Ølkælder", "oelkaelder"),
        ("Gårdrum", "gaardrum"),
        ("Loft 1", "loft_1"),
        ("Loft 2", "loft_2"),
        ("Bad 1", "bad_1"),
        ("Bad 2", "bad_2"),
        ("Sovekammer øst", "sovekammer_oest"),
    ];

    #[test]
    fn danish_names_get_their_slugs() {
        for (name, expected) in TEN {
            assert_eq!(slug(name), expected, "{name}");
        }
    }

    #[test]
    fn topics_and_ids_follow_the_slug() {
        let naming = Naming::default();
        let ids = naming.room("Sovekammer øst");
        assert_eq!(ids.base(), "danfoss/sovekammer_oest");
        assert_eq!(ids.current_topic(), "danfoss/sovekammer_oest/current");
        assert_eq!(ids.target_topic(), "danfoss/sovekammer_oest/target");
        assert_eq!(ids.set_topic(), "danfoss/sovekammer_oest/set");
        assert_eq!(ids.available_topic(), "danfoss/sovekammer_oest/available");
        assert_eq!(ids.action_topic(), "danfoss/sovekammer_oest/action");
        assert_eq!(ids.unique_id(), "danfoss_link_sovekammer_oest");
        assert_eq!(ids.object_id(), "danfoss_sovekammer_oest");
        let ids = naming.room("Ølkælder");
        assert_eq!(ids.unique_id(), "danfoss_link_oelkaelder");
        for (name, slug) in TEN {
            let ids = naming.room(name);
            assert_eq!(ids.slug, slug);
            assert_eq!(ids.set_topic(), format!("danfoss/{slug}/set"));
            assert_eq!(ids.unique_id(), format!("danfoss_link_{slug}"));
        }
        assert_eq!(naming.status_topic(), "danfoss/bridge/status");
        assert_eq!(naming.owner_topic(), "danfoss/bridge/owner");
        assert_eq!(naming.heartbeat_topic(), "danfoss/bridge/heartbeat");
        assert_eq!(naming.room_commands(), "danfoss/+/set");
        assert_eq!(
            naming.system_topic("house_state"),
            "danfoss/_system/house_state"
        );
        assert_eq!(naming.online_topic("zone"), "danfoss/_system/online/zone");
    }

    #[test]
    fn another_prefix_moves_the_topics_and_not_the_ids() {
        let naming = Naming::new("heating/", "Heating");
        let ids = naming.room("Living room");
        assert_eq!(ids.set_topic(), "heating/living_room/set");
        assert_eq!(ids.unique_id(), "danfoss_link_living_room");
        assert_eq!(ids.object_id(), "danfoss_living_room");
        assert_eq!(naming.status_topic(), "heating/bridge/status");
        assert_eq!(
            naming.parts("heating/living_room/set"),
            Some(vec!["living_room", "set"])
        );
        assert_eq!(naming.parts("danfoss/living_room/set"), None);
        assert_eq!(naming.parts("heatingx/living_room/set"), None);
    }

    #[test]
    fn the_climate_config_has_the_bridge_and_the_room_as_availability() {
        let ids = Naming::default().room("Kitchen");
        let config = ids.discovery_config(5.0, 35.5, "danfoss/bridge/status");
        assert_eq!(
            config["availability"],
            json!([{"topic": "danfoss/bridge/status"}, {"topic": "danfoss/kitchen/available"}])
        );
        assert_eq!(config["min_temp"], json!(5));
        assert_eq!(config["max_temp"], json!(35.5));
        assert_eq!(config["unique_id"], json!("danfoss_link_kitchen"));
    }

    /// Names with accents, `ß`, digits, spaces, superscripts, full-width letters, ligatures,
    /// Vietnamese letters, a name that is already decomposed, and empty ones, with the answers
    /// of the JavaScript expression in [`slug`]'s documentation.
    const CORPUS: [(&str, &str); 67] = [
        ("K\u{e6}lder nord", "kaelder_nord"),
        ("Caf\u{e9} 1", "cafe_1"),
        ("M\u{fc}ller", "mu_ller"),
        ("Stra\u{df}e 3", "stra_e_3"),
        ("\u{c4}rger", "a_rger"),
        ("\u{d6}l", "o_l"),
        ("\u{dc}nder", "u_nder"),
        ("\u{c9}clair", "e_clair"),
        ("Cr\u{e8}me br\u{fb}l\u{e9}e", "cre_me_bru_le_e"),
        ("Se\u{f1}or", "sen_or"),
        ("\u{c7}ay", "c_ay"),
        ("\u{141}\u{f3}d\u{17a}", "o_dz"),
        ("\u{d8}rsted", "oersted"),
        ("\u{c5}se", "aase"),
        ("\u{c6}\u{d8}\u{c5}", "aeoeaa"),
        ("\u{e6}\u{f8}\u{e5}", "aeoeaa"),
        ("G\u{e4}ste-WC", "ga_ste_wc"),
        ("Bad (1. sal)", "bad_1_sal"),
        ("Rum 2\u{b2}", "rum_22"),
        ("Zone \u{2460}", "zone_1"),
        ("\u{ff34}\u{ff45}\u{ff53}\u{ff54} \u{ff11}", "test_1"),
        ("\u{fb01}sh", "fish"),
        ("\u{132}sselmeer", "ijsselmeer"),
        ("\u{17f}un", "sun"),
        ("Dvo\u{159}\u{e1}k", "dvor_a_k"),
        ("\u{1fa}rhus", "a_rhus"),
        ("Vi\u{1ec7}t Nam", "vie_t_nam"),
        ("\u{1ea0}d", "a_d"),
        ("\u{130}stanbul", "i_stanbul"),
        ("\u{3a3}\u{3af}\u{3c3}\u{3c5}\u{3c6}\u{3bf}\u{3c2}", ""),
        ("\u{391}\u{3a3}", ""),
        ("  Spaced  out  ", "spaced_out"),
        ("__x__", "x"),
        ("a--b", "a_b"),
        ("Rum\u{2116}5", "rum_o5"),
        ("\u{bd} bad", "1_2_bad"),
        ("K\u{e6}lder 0", "kaelder_0"),
        ("Gang/K\u{e6}lder", "gang_kaelder"),
        ("T\u{fc}r & Tor", "tu_r_tor"),
        ("na\u{ef}ve", "nai_ve"),
        ("co\u{f6}perate", "coo_perate"),
        ("fianc\u{e9}e", "fiance_e"),
        ("Loft\u{2013}Gang", "loft_gang"),
        ("\u{65e5}\u{672c}", ""),
        ("", ""),
        ("!!!", ""),
        ("\u{1c6}", "dz"),
        ("\u{1c5}", "dz"),
        ("\u{149}", "n"),
        ("\u{140}", "l"),
        ("\u{1f0}", "j"),
        ("\u{1f9}", "n"),
        ("\u{1de}", "a"),
        ("\u{1e9e}", ""),
        ("\u{1ff}", ""),
        ("\u{1fe}", ""),
        ("\u{1fd}", ""),
        ("\u{1e3}", ""),
        ("\u{133}", "ij"),
        ("m\u{b3}", "m3"),
        ("K", "k"),
        ("\u{aa}", "a"),
        ("\u{b5}m", "m"),
        ("\u{2d9}", ""),
        ("\u{e9}\u{301}", "e"),
        ("e\u{301}", "e"),
        ("E\u{308}", "e"),
    ];

    #[test]
    fn slug_agrees_with_javascript_on_a_corpus() {
        for (name, expected) in CORPUS {
            assert_eq!(slug(name), expected, "{name:?}");
        }
    }

    #[test]
    fn slug_edge_cases_follow_javascript() {
        assert_eq!(slug("  Bad -- Kælder!  "), "bad_kaelder");
        assert_eq!(slug("_x_"), "x");
        assert_eq!(slug("ÆØÅ"), "aeoeaa");
        // NFKD splits é into e and a combining mark, which becomes a `_` (and is a trailing
        // one here, which is stripped).
        assert_eq!(slug("Café"), "cafe");
        assert_eq!(slug("Café bar"), "cafe_bar");
        assert_eq!(slug("Zürich 2"), "zu_rich_2");
        assert_eq!(slug(""), "");
    }

    #[test]
    fn rounding_is_to_halves() {
        assert_eq!(round_to_half(21.2), 21.0);
        assert_eq!(round_to_half(21.25), 21.5);
        assert_eq!(round_to_half(21.74), 21.5);
        assert_eq!(round_to_half(21.75), 22.0);
        assert_eq!(round_to_half(22.0), 22.0);
        assert_eq!(temperature_text(21.0), "21");
        assert_eq!(temperature_text(20.6), "20.6");
    }
}
