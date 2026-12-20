//! The typed reads on [`Client`]: one method per endpoint, each a body-less `GET`, so each is
//! allowed in a read-only client. Errors are those of [`Client::request`] (a status of 400 and
//! up is [`Error::Request`]) and [`Error::Protocol`] for an answer that is not the right kind of
//! thing at all. Writes are in [`crate::control`].

use super::{
    Alarm, ApiVersions, HouseMode, Listing, ModeKind, OnOffDevice, RoomDetail, SystemInfo,
    SystemStatus, TemperatureSettings, Zone, parse_list, parse_one,
};
use crate::client::Client;
use crate::error::Error;
use serde_json::Value;

/// A path segment made from a name (`Boost` becomes `boost`): letters and digits only, so the
/// name cannot add a slash or a query.
fn segment(name: &str, what: &str) -> Result<String, Error> {
    let s = name.to_ascii_lowercase();
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Err(Error::InvalidValue(format!(
            "{name:?} is not a usable {what} name (letters and digits only)"
        )));
    }
    Ok(s)
}

impl Client {
    async fn get_body(&mut self, path: &str) -> Result<Value, Error> {
        self.request("GET", path, None).await.map(|(_, body)| body)
    }

    /// `GET /api/system/info`.
    pub async fn system_info(&mut self) -> Result<SystemInfo, Error> {
        let body = self.get_body("/api/system/info").await?;
        parse_one(&body, "system info", SystemInfo::from_json)
    }

    /// `GET /api/system/status`.
    pub async fn system_status(&mut self) -> Result<SystemStatus, Error> {
        let body = self.get_body("/api/system/status").await?;
        parse_one(&body, "system status", SystemStatus::from_json)
    }

    /// `GET /api/system/apiversions`.
    pub async fn api_versions(&mut self) -> Result<ApiVersions, Error> {
        let body = self.get_body("/api/system/apiversions").await?;
        parse_one(&body, "API versions", ApiVersions::from_json)
    }

    /// `GET /api/rooms` as [`RoomDetail`]s (no schedules: the list leaves them out). Unlike
    /// [`Client::rooms`], one room that cannot be read is skipped and reported, and a `null` name
    /// is fine. It does not update what [`Client::set_room_setpoint`] knows about each room's limits.
    pub async fn rooms_detail(&mut self) -> Result<Listing<RoomDetail>, Error> {
        let body = self.get_body("/api/rooms").await?;
        parse_list(&body, "room list", RoomDetail::from_json)
    }

    /// `GET /api/rooms/{id}`: one room, with its weekly schedule.
    pub async fn room(&mut self, id: i64) -> Result<RoomDetail, Error> {
        let body = self.get_body(&format!("/api/rooms/{id}")).await?;
        parse_one(&body, "room", RoomDetail::from_json)
    }

    /// `GET /api/modes`: the house modes (`AtHome`, `Vacation`, `Pause`, `Boost`).
    pub async fn modes(&mut self) -> Result<Listing<HouseMode>, Error> {
        let body = self.get_body("/api/modes").await?;
        parse_list(&body, "mode list", HouseMode::from_json)
    }

    /// `GET /api/modes/{athome|vacation|pause|boost}`: one mode.
    pub async fn mode(&mut self, kind: &ModeKind) -> Result<HouseMode, Error> {
        let seg = segment(kind.as_str(), "mode")?;
        let body = self.get_body(&format!("/api/modes/{seg}")).await?;
        parse_one(&body, "mode", HouseMode::from_json)
    }

    /// `GET /api/alarms`.
    pub async fn alarms(&mut self) -> Result<Listing<Alarm>, Error> {
        let body = self.get_body("/api/alarms").await?;
        parse_list(&body, "alarm list", Alarm::from_json)
    }

    /// `GET /api/alarms/{id}`.
    pub async fn alarm(&mut self, id: i64) -> Result<Alarm, Error> {
        let body = self.get_body(&format!("/api/alarms/{id}")).await?;
        parse_one(&body, "alarm", Alarm::from_json)
    }

    /// `GET /api/onoffdevices`.
    pub async fn on_off_devices(&mut self) -> Result<Listing<OnOffDevice>, Error> {
        let body = self.get_body("/api/onoffdevices").await?;
        parse_list(&body, "on/off device list", OnOffDevice::from_json)
    }

    /// `GET /api/settings/temperature`.
    pub async fn temperature_settings(&mut self) -> Result<TemperatureSettings, Error> {
        let body = self.get_body("/api/settings/temperature").await?;
        parse_one(
            &body,
            "temperature settings",
            TemperatureSettings::from_json,
        )
    }

    /// `GET /api/zones`.
    pub async fn zones(&mut self) -> Result<Listing<Zone>, Error> {
        let body = self.get_body("/api/zones").await?;
        parse_list(&body, "zone list", Zone::from_json)
    }

    /// `GET /api/zones/{name}` (the name in lower case in the path: `living`).
    pub async fn zone(&mut self, name: &str) -> Result<Zone, Error> {
        let seg = segment(name, "zone")?;
        let body = self.get_body(&format!("/api/zones/{seg}")).await?;
        parse_one(&body, "zone", Zone::from_json)
    }

    /// `GET /api/zones/living`: the living zone, with the schedule its rooms share.
    pub async fn living_zone(&mut self) -> Result<Zone, Error> {
        self.zone("living").await
    }
}
