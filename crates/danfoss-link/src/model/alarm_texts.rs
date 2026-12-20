//! English texts for the alarm ids the controller sends (`titleTextId`, `descriptionTextId`).
//!
//! The controller sends the *names* of Android string resources; the phone app looks them up. This
//! table is copied as data from `custom_components/danfoss_link/alarm_texts.py` of
//! `Ole-JH/ha-danfoss-link` (MIT, see `NOTICE.md`), which got it from the app's English strings
//! (APK 1.3.10). The long `*_HELP` texts are not in it, so [`readable`] gives their id.
//! Of the 62 ids here, three were seen on firmware 4.2.1797: `BATTERY_LOW_ALERT`,
//! `HRV_FILTERWARNING_ALERT` and `HRV_FILTERERROR_DESCRIPTION`; the other id seen (a help text)
//! is not in the table, nor is `BATTERY_LOW_DESCRIPTION`.

/// `(id, text)`, sorted by id.
pub const ALARM_TEXTS: &[(&str, &str)] = &[
    (
        "IDS_UA1_ALERTVIEWER_BATTERY_CRITICAL_ALERT",
        "Critical battery level.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_BATTERY_LOW_ALERT",
        "Low battery level.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_BR_CONFIGURATIONERROR_ALERT",
        "Cannot run boiler optimization.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_DBR_CONFIGURATIONERROR_ALERT",
        "Cannot run dynamic boiler optimization.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_DBR_SENSORDISCONNECTED_ALERT",
        "Temperature sensor is disconnected.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_DBR_SENSORSHORTCIRCUIT_ALERT",
        "Temperature sensor is short-circuited.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_ECL_HYDRONICNODES_ALERT",
        "ECL controlling error",
    ),
    (
        "IDS_UA1_ALERTVIEWER_ECL_MANUALMODE_ALERT",
        "ECL is in manual mode.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_ECL_RETURNTEMPERATURETOOHIGH_ALERT",
        "Return temp. is too high.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_ECL_S1_ALERT",
        "Outdoor temp. is invalid.",
    ),
    ("IDS_UA1_ALERTVIEWER_ECL_S3_ALERT", "Flow temp. is invalid."),
    (
        "IDS_UA1_ALERTVIEWER_ECL_S4_ALERT",
        "Return temp. is invalid.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_ERROR_ENERGY_OPTIMIZATION_ALERT",
        "Room is causing repeatable increases of the heat curve temperature.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_ERROR_ENERGY_OPTIMIZATION_DESCRIPTION",
        "Room is causing repeatable increases of the heat curve temperature.\nThis can be due to insufficient heat supply to the room, or a high set point temperature.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_FTS_SENSORDISCONNECTED_ALERT",
        "Floor sensor is disconnected.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_FTS_SENSORSHORTCIRCUIT_ALERT",
        "Floor sensor is short-circuited.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_HP_CONFIGURATIONERROR_ALERT",
        "Cannot use System Integration.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_HP_ENERGYOPTIMIZATIONERROR_ALERT",
        "Cannot regulate the house in System Integration.",
    ),
    ("IDS_UA1_ALERTVIEWER_HP_ERROR_ALERT", "Alarm on heat pump."),
    (
        "IDS_UA1_ALERTVIEWER_HP_HEATIMBALANCEERROR_ALERT",
        "Imbalance in the heating system.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_HRV_BASICSTEPS_ALERT",
        "Basic steps not adjustet.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_HRV_FILTERWARNING_ALERT",
        "Replace airfilter.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_HRV_FILTERWARNING_NOTICE",
        "Order new airfilter.",
    ),
    ("IDS_UA1_ALERTVIEWER_HRV_FIRERISK_ALERT", "Fire risk!"),
    (
        "IDS_UA1_ALERTVIEWER_HRV_MODBUS_ALERT",
        "Ventilation unit communication error.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_HRV_SENSORERROR_ALERT",
        "Ventilation unit sensor error.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_HRV_SUPPLYAIR_ALERT",
        "Supply air too cold.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_INPUT1DISCONNECTED_ALERT",
        "Input 1 disconnected",
    ),
    (
        "IDS_UA1_ALERTVIEWER_INPUT1SHORTCIRCUIT_ALERT",
        "Input 1 is short-circuited",
    ),
    (
        "IDS_UA1_ALERTVIEWER_INPUT2ERROR_ALERT",
        "Input 2 (vacation) error",
    ),
    (
        "IDS_UA1_ALERTVIEWER_INPUT3ERROR_ALERT",
        "Input 3 (cooling) error",
    ),
    (
        "IDS_UA1_ALERTVIEWER_MAXFLOORTEMP_REACHED_ALERT",
        "Max floor temperature reached.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_NODE_DEAD_ALERT",
        "No response from unit.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_NODE_TYPE_NOT_ALLOWED_ALERT",
        "No license for this unit.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_OUTPUTDISCONNECTED_ALERT",
        "Output disconnected.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_OUTPUTSHORTCIRCUIT_ALERT",
        "Output is short-circuited",
    ),
    (
        "IDS_UA1_ALERTVIEWER_OVERHEATED_ALERT",
        "Thermostat is overheated.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_REMOTE_ACCESS_NOT_POSSIBLE_ALERT",
        "No connection to Danfoss Cloud.\nRemote access not possible.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_TOOLOWROOMTEMPERATURE_ALERT",
        "Too low temperature in room.",
    ),
    (
        "IDS_UA1_ALERTVIEWER_TOOMANYDEADNODES_ALERT",
        "Room cannot be regulated.",
    ),
    ("IDS_UA1_ALERTVIEWER_UNKNOWN_ALERT", "Unknown alert."),
    (
        "IDS_UA1_ALERTVIEWER_UNRECOVERABLE_ERROR_ALERT",
        "Unrecoverable error.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_ECL_HYDRONICNODES_DESCRIPTION",
        "The ECL cannot be controlled since there is no hydronic heating on the system. Setup hydronic room heating to control ECL.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_ECL_MANUALMODE_DESCRIPTION",
        "The ECL is in manual mode and is not allowed to follow the the system demand.\n\nChange the mode of the ECL to Comfort to allow it to be controlled by system demand.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_ECL_RETURNTEMPERATURETOOHIGH_DESCRIPTION",
        "The return temp. has been too high for more than two hours!\n\nA too high return temp. means bad performance of you heating system. Contact your installer for system inspection.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_ECL_S1_DESCRIPTION",
        "The outdoor temperature could not be read from ECL. Contact your installer to have the sensor replaced.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_ECL_S3_DESCRIPTION",
        "The flow temperature could not be read from ECL. Contact your installer to have the sensor replaced.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_ECL_S4_DESCRIPTION",
        "The return temperature could not be read from ECL. Contact your installer to have the sensor replaced.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_BASICSTEPS_DESCRIPTION",
        "The basic steps has not been adjusted, as a result the Danfoss Air unit might run with reduced performance or higher noice levels than needed.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_FILTERERROR_DESCRIPTION",
        "The filter lifetime has expired, replace airfilter as soon as possible.\n\nOnce airfilter is replaced, reset airfilter timer to remove this alert.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_FILTERNOTICE_DESCRIPTION",
        "The filter lifetime is nearly expired, please order a replacement airfilter as soon as possible.\n\nOnce airfilter is replaced, reset airfilter timer to remove this alert.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_FIRERISK_DESCRIPTION",
        "Leave the premises. If there is no longer an emergency and the system is ready for operation, the ventilation system should be restarted to resume normal operation.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_MODBUS_DESCRIPTION",
        "The cable from the CCM module to the unit has been unplugged or is defective.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_SENSORERROR_DESCRIPTION",
        "A fault has been detected in the ventilation unit. Contact a trained technician to have this problem resolved, do not try to fix this yourself.",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_SENSORERROR_EXHAUSTFAN",
        "The fault in the ventilation system is related to: Exhaust fan",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_SENSORERROR_RHSENSOR",
        "The fault in the ventilation system is related to: Relative humidity sensor",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_SENSORERROR_SUPPLYFAN",
        "The fault in the ventilation system is related to: Supply fan",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_SENSORERROR_T1SENSOR",
        "The fault in the ventilation system is related to: Outdoor air temperature sensor",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_SENSORERROR_T2SENSOR",
        "The fault in the ventilation system is related to: Supply air temperature sensor",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_SENSORERROR_T3SENSOR",
        "The fault in the ventilation system is related to: Extract air temperature sensor",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_SENSORERROR_T4SENSOR",
        "The fault in the ventilation system is related to: Exhaust air temperature sensor",
    ),
    (
        "IDS_UA2_ALERTVIEWER_HRV_SUPPLYAIR_DESCRIPTION",
        "To protect the heatexchanger from freezing and avoid the house beeing cooled down, the ventilation has been shut down. It needs to be restarted to resume normal operation.",
    ),
];

/// The English text for an id, if the table has it.
pub fn alarm_text(id: &str) -> Option<&'static str> {
    ALARM_TEXTS
        .binary_search_by(|(k, _)| (*k).cmp(id))
        .ok()
        .map(|i| ALARM_TEXTS[i].1)
}

/// A readable text for an id: the table's English text, or the id itself when it is not in the
/// table (the app does the same).
pub fn readable(id: &str) -> String {
    alarm_text(id).map_or_else(|| id.to_owned(), str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_sorted_and_the_real_ids_resolve() {
        assert!(
            ALARM_TEXTS.windows(2).all(|w| w[0].0 < w[1].0),
            "sorted, no duplicates"
        );
        assert_eq!(
            alarm_text("IDS_UA1_ALERTVIEWER_BATTERY_LOW_ALERT"),
            Some("Low battery level.")
        );
        assert_eq!(
            readable("IDS_UA1_ALERTVIEWER_HRV_FILTERWARNING_ALERT"),
            "Replace airfilter."
        );
        assert!(
            readable("IDS_UA2_ALERTVIEWER_HRV_FILTERERROR_DESCRIPTION")
                .starts_with("The filter lifetime has expired")
        );
        // Not in the table: the id comes back.
        assert_eq!(
            readable("IDS_UA2_ALERTVIEWER_HRV_FILTERWARNING_HELP"),
            "IDS_UA2_ALERTVIEWER_HRV_FILTERWARNING_HELP"
        );
        assert_eq!(alarm_text(""), None);
    }
}
