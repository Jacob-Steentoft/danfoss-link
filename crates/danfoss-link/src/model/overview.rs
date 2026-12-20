//! The poll: what a once-a-minute look at the house needs, in one call.

use super::{Alarm, HouseMode, Listing, RoomDetail, SystemInfo, SystemStatus};
use crate::client::Client;
use crate::error::Error;

/// One consistent look at the house. Each part is its own result: a part that failed does not
/// take the others with it.
#[derive(Debug)]
pub struct Overview {
    /// `/api/system/info`: the clock (`systemTime`, for the offset and for mode times) and the
    /// uptime (a drop shows a restart).
    pub info: Result<SystemInfo, Error>,
    /// `/api/system/status`: what the house is doing now, outdoor temperature, today's periods.
    pub status: Result<SystemStatus, Error>,
    /// `/api/rooms`: all rooms, without schedules.
    pub rooms: Result<Listing<RoomDetail>, Error>,
    /// `/api/modes`.
    pub modes: Result<Listing<HouseMode>, Error>,
    /// `/api/alarms`.
    pub alarms: Result<Listing<Alarm>, Error>,
}

impl Overview {
    /// The number of requests [`Client::overview`] sends.
    pub const REQUESTS: usize = 5;

    /// Did every part work, and was every item readable?
    pub fn is_complete(&self) -> bool {
        self.info.is_ok()
            && self.status.is_ok()
            && self.rooms.as_ref().is_ok_and(Listing::is_complete)
            && self.modes.as_ref().is_ok_and(Listing::is_complete)
            && self.alarms.as_ref().is_ok_and(Listing::is_complete)
    }
}

/// A failure that means there is no (working) tunnel to the controller, so asking again at once
/// would only wait for the same timeouts. `ConnectionLost` and `Timeout` count too: by the time
/// one reaches here, [`Client::request`] has already tried a fresh tunnel once for the read, so a
/// dead relay costs one such attempt per poll and not one per part.
fn is_connect_failure(e: &Error) -> bool {
    matches!(
        e,
        Error::RelayUnreachable(_)
            | Error::RelayRefused(_)
            | Error::PeerNotAvailable(_)
            | Error::Routing { .. }
            | Error::Tunnel(_)
            | Error::WrongController(_)
            | Error::ConnectionLost(_)
            | Error::Timeout(_)
    )
}

impl Client {
    /// Rooms, status, modes and alarms (and the system info for the clock) for a poll.
    ///
    /// **Five requests**, one after the other on the one tunnel: `info`, `status`, `rooms`,
    /// `modes`, `alarms`. Room schedules are not included (they rarely change: read them with
    /// [`Client::room`] now and then, one request per room). A part that fails is an `Err` in its
    /// field and the others are still asked. The exception is a failure to reach the controller at
    /// all (relay unreachable, controller not on the relay, wrong key, the connection lost or timed out): then the remaining parts are
    /// not asked and say so in an [`Error::Tunnel`], so a poll does not wait for the same time-out
    /// five times.
    #[allow(unused_assignments)] // the last `stop` is set and never read
    pub async fn overview(&mut self) -> Overview {
        let mut stop: Option<String> = None;
        macro_rules! part {
            ($call:expr) => {{
                match &stop {
                    Some(why) => Err(Error::Tunnel(format!(
                        "not asked, the request before it could not reach the controller ({why})"
                    ))),
                    None => {
                        let r = $call.await;
                        if let Err(e) = &r
                            && is_connect_failure(e)
                        {
                            stop = Some(e.to_string());
                        }
                        r
                    }
                }
            }};
        }
        let info = part!(self.system_info());
        let status = part!(self.system_status());
        let rooms = part!(self.rooms_detail());
        let modes = part!(self.modes());
        let alarms = part!(self.alarms());
        Overview {
            info,
            status,
            rooms,
            modes,
            alarms,
        }
    }
}
