//! The rooms the fake controller starts with, modelled on `ROOMS` of the reference integration's
//! `tests/fake_mdg.py` and the room object of reference protocol.md, with the keys a real
//! controller sends (`mode`, `hasTemperatureSensor`; no `sortOrder`) and the `regulationState`
//! values seen (`Heating`, `Deadband`).

use serde_json::{Value, json};

fn day(periods: &[(&str, &str, &str)]) -> Value {
    Value::Array(
        periods
            .iter()
            .map(|(from, to, state)| {
                json!({"startTimeFromMidnight": from, "endTimeFromMidnight": to, "state": state})
            })
            .collect(),
    )
}

/// Three rooms: a living room in a schedule with a weekly plan (only in `GET /api/rooms/{id}`,
/// as a real controller lists them), a bathroom in manual mode, and a hall whose sensor gives no reading
/// (`ambientTemperature` is `null`).
pub fn rooms_fixture() -> Vec<Value> {
    let weekday = day(&[
        ("00:00:00", "06:00:00", "Away"),
        ("06:00:00", "08:00:00", "AtHome"),
        ("08:00:00", "16:00:00", "Away"),
        ("16:00:00", "21:30:00", "AtHome"),
        ("21:30:00", "1.00:00:00", "Away"),
    ]);
    let weekend = day(&[
        ("00:00:00", "07:30:00", "Away"),
        ("07:30:00", "1.00:00:00", "AtHome"),
    ]);
    vec![
        json!({
            "id": 0,
            "name": "Living room",
            "ambientTemperature": 20.6,
            "setpoint": {"temperature": 21.0, "type": "Adjustable"},
            "regulation": {"type": "Schedule", "atHomeSetpoint": 21.0, "awaySetpoint": 17.0, "manualSetpoint": 22.0},
            "minSetpoint": 5.0,
            "maxSetpoint": 28.0,
            "regulationState": "Heating",
            "state": "Normal",
            "mode": "Schedule",
            "hasTemperatureSensor": true,
            "zone": "Living",
            "schedule": {
                "monday": weekday, "tuesday": weekday, "wednesday": weekday,
                "thursday": weekday, "friday": weekday,
                "saturday": weekend, "sunday": weekend,
            },
        }),
        json!({
            "id": 1,
            "name": "Bathroom",
            "ambientTemperature": 23.1,
            "setpoint": {"temperature": 24.0, "type": "Adjustable"},
            "regulation": {"type": "Manual", "atHomeSetpoint": 24.0, "awaySetpoint": 19.0, "manualSetpoint": 24.0},
            "minSetpoint": 5.0,
            "maxSetpoint": 35.0,
            "regulationState": "Heating",
            "state": "Normal",
            "mode": "Manual",
            "hasTemperatureSensor": true,
            "zone": "None",
        }),
        json!({
            "id": 2,
            "name": "Hall",
            "ambientTemperature": null,
            "setpoint": {"temperature": 18.0, "type": "Adjustable"},
            "regulation": {"type": "Manual", "manualSetpoint": 18.0},
            "minSetpoint": 6.0,
            "maxSetpoint": 30.0,
            "regulationState": "Deadband",
            "state": "Normal",
            "mode": "Manual",
            "hasTemperatureSensor": false,
            "zone": "None",
            "newFieldFromAFutureFirmware": {"anything": [1, 2, 3]},
        }),
    ]
}
