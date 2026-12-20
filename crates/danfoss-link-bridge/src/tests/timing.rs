//! The write path's timing on the **paused clock**, with the production values (5 s gap, 30 s
//! deadline, 30 s per room, the real back-off), against a controller kept in memory that has the
//! synthetic house.

use danfoss_link::Error;
use danfoss_link::control::{Applied, Context, Needs, Snapshot as Reads, Write};
use danfoss_link::model::{HouseMode, ModeKind, ModeState, RoomDetail};
use danfoss_link::testing::House;

use super::*;
use crate::bridge::{
    BoxFuture, CONTROL_DEADLINE, CONTROL_GAP, CONTROL_READS_MAX_AGE, ControlTiming,
};
use crate::controls::{PAUSE_HOURS, VACATION_DAYS_MAX};

#[derive(Default)]
struct Mini {
    boost: bool,
    rooms: Vec<Value>,
    down: bool,
    applied: Vec<(Instant, Write)>,
}

#[derive(Clone, Default)]
struct Controller(Arc<Mutex<Mini>>);

impl Controller {
    fn new() -> Self {
        let (_, rooms) = House::from_survey(&House::survey_dir()).expect("the survey");
        let controller = Self::default();
        controller.with(|s| s.rooms = rooms);
        controller
    }

    fn with<T>(&self, change: impl FnOnce(&mut Mini) -> T) -> T {
        change(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn applied(&self) -> Vec<(Instant, Write)> {
        self.with(|s| s.applied.clone())
    }
}

struct MiniSource(Controller);

fn gone() -> Error {
    Error::PeerNotAvailable("the test has taken the controller away".to_owned())
}

impl Source for MiniSource {
    fn rooms(&mut self) -> BoxFuture<'_, Result<Vec<Room>, Error>> {
        Box::pin(async move {
            self.0.with(|s| {
                if s.down {
                    return Err(gone());
                }
                Ok(s.rooms
                    .iter()
                    .filter_map(|r| serde_json::from_value::<Room>(r.clone()).ok())
                    .collect())
            })
        })
    }

    fn set_setpoint(&mut self, _: i64, _: f64) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async { Err(Error::Protocol("not used".into())) })
    }

    fn reopen(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn read_for(&mut self, _: &Needs) -> BoxFuture<'_, Result<Reads, Error>> {
        Box::pin(async move {
            self.0.with(|s| {
                if s.down {
                    return Err(gone());
                }
                let (house, _) = House::from_survey(&House::survey_dir()).expect("the survey");
                let mut reads = Reads::empty(0);
                reads.modes = house
                    .modes
                    .iter()
                    .map(|m| HouseMode::from_json(m).unwrap())
                    .collect();
                for mode in &mut reads.modes {
                    if mode.kind == ModeKind::Boost {
                        mode.state = Some(if s.boost {
                            ModeState::Active
                        } else {
                            ModeState::Inactive
                        });
                    }
                }
                reads.rooms = s
                    .rooms
                    .iter()
                    .map(|r| RoomDetail::from_json(r).unwrap())
                    .collect();
                Ok(reads)
            })
        })
    }

    fn apply(&mut self, write: &Write, ctx: &Context) -> BoxFuture<'_, Result<Applied, Error>> {
        let (write, ctx) = (write.clone(), ctx.clone());
        Box::pin(async move {
            self.0.with(|s| {
                if s.down {
                    return Err(gone());
                }
                let request = write
                    .request(&ctx)
                    .map_err(|why| Error::InvalidValue(why.to_string()))?;
                s.applied.push((Instant::now(), write.clone()));
                match &write {
                    Write::BoostStart => s.boost = true,
                    Write::BoostStop => s.boost = false,
                    Write::RoomTarget { room, celsius } => {
                        let slot = s.rooms.iter_mut().find(|r| r["id"] == *room).unwrap();
                        slot["setpoint"]["temperature"] = json!(celsius);
                    }
                    _ => {}
                }
                Ok(Applied {
                    request,
                    status: 200,
                    content: Value::Null,
                })
            })
        })
    }
}

fn start(controller: &Controller) -> Bridge {
    let timing = Timing {
        jitter: 0.0,
        ..Timing::new(secs(60))
    };
    Bridge::start(
        Box::new(MiniSource(controller.clone())),
        Config {
            read_only: false,
            timing,
        },
    )
}

#[test]
fn the_production_values_are_the_documented_ones() {
    let control = ControlTiming::default();
    assert_eq!(control.gap, secs(5));
    assert_eq!(control.deadline, secs(30));
    assert_eq!(control.reads_max_age, secs(10));
    assert_eq!(
        (CONTROL_GAP, CONTROL_DEADLINE, CONTROL_READS_MAX_AGE),
        (secs(5), secs(30), secs(10))
    );
    let timing = Timing::new(secs(60));
    assert_eq!(
        timing.write_gap,
        secs(30),
        "per room, the climate entities' rule"
    );
    assert_eq!(timing.readback, secs(3));
    assert_eq!(timing.retry_first, secs(15));
    assert_eq!((*PAUSE_HOURS.start(), *PAUSE_HOURS.end()), (1, 72));
    assert_eq!(VACATION_DAYS_MAX, 60);
    assert_eq!(
        live_controls::ControlSettings::default(),
        live_controls::ControlSettings {
            pause_hours: 2,
            vacation_days: 7
        },
        "a first tap on the vacation switch is not a vacation with no end"
    );
}

#[tokio::test(start_paused = true)]
async fn a_command_during_an_outage_is_refused_at_once_and_never_sent_later() {
    within(DAY, async {
        let (log, _guard) = capture();
        let controller = Controller::new();
        controller.with(|s| s.down = true);
        let bridge = start(&controller);
        let handle = bridge.heating();
        // Three failed polls: the gate is now 60 s.
        for _ in 0..120 {
            tokio::time::sleep(secs(1)).await;
            if bridge.stats().polls_failed_total() >= 3 {
                break;
            }
        }
        assert!(bridge.stats().polls_failed_total() >= 3);
        let asked = Instant::now();
        let outcome = handle.ventilation_boost(true).await;
        assert!(
            matches!(&outcome, Err(Failed::Dropped(why)) if why.contains("cannot be reached")),
            "{outcome:?}"
        );
        assert!(asked.elapsed() < secs(1), "{:?}", asked.elapsed());
        // The controller comes back, long after: nothing is sent for the old command.
        controller.with(|s| s.down = false);
        tokio::time::sleep(secs(900)).await;
        assert!(controller.applied().is_empty());
        assert_eq!(log.count(&["cannot be reached"]), 1);
        bridge.shutdown().await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn after_one_failed_call_a_command_waits_for_the_gate_and_is_sent_within_30_seconds() {
    within(DAY, async {
        let controller = Controller::new();
        let bridge = start(&controller);
        let handle = bridge.heating();
        tokio::time::sleep(secs(30)).await;
        // The second poll (at 60 s) fails; the gate is 15 s from then.
        controller.with(|s| s.down = true);
        tokio::time::sleep(secs(31)).await;
        assert_eq!(bridge.stats().polls_failed_total(), 1);
        let asked = Instant::now();
        let waiting = tokio::spawn(async move { handle.ventilation_boost(true).await });
        tokio::time::sleep(secs(2)).await;
        controller.with(|s| s.down = false);
        let outcome = waiting.await.unwrap();
        assert_eq!(outcome, Ok(Done::TookEffect));
        let applied = controller.applied();
        assert_eq!(applied.len(), 1);
        assert!(
            applied[0].0 - asked <= secs(30),
            "{:?}",
            applied[0].0 - asked
        );
        bridge.shutdown().await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_second_target_for_a_room_within_30_seconds_is_refused_at_once_with_too_soon() {
    within(DAY, async {
        let controller = Controller::new();
        let bridge = start(&controller);
        let handle = bridge.heating();
        tokio::time::sleep(secs(1)).await;
        assert_eq!(handle.set_room_target(6, 19.5).await, Ok(Done::TookEffect));
        let asked = Instant::now();
        let outcome = handle.set_room_target(6, 20.5).await;
        assert!(
            matches!(&outcome, Err(Failed::Refused(why)) if why.contains("too soon")),
            "{outcome:?}"
        );
        assert!(asked.elapsed() < secs(1), "{:?}", asked.elapsed());
        assert_eq!(controller.applied().len(), 1);
        // Another room is not held back by it (only the 5 s between any two controls).
        assert_eq!(handle.set_room_target(5, 19.5).await, Ok(Done::TookEffect));
        tokio::time::sleep(secs(31)).await;
        assert_eq!(handle.set_room_target(6, 20.5).await, Ok(Done::TookEffect));
        assert_eq!(controller.applied().len(), 3);
        bridge.shutdown().await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn two_controls_are_5_seconds_apart_and_a_flood_leaves_the_refusals_in_the_log() {
    within(DAY, async {
        let (log, _guard) = capture();
        let controller = Controller::new();
        let bridge = start(&controller);
        let handle = bridge.heating();
        tokio::time::sleep(secs(1)).await;
        let a = tokio::spawn({
            let handle = handle.clone();
            async move { handle.set_room_target(6, 19.5).await }
        });
        let b = tokio::spawn({
            let handle = handle.clone();
            async move { handle.set_room_target(5, 19.5).await }
        });
        assert_eq!(a.await.unwrap(), Ok(Done::TookEffect));
        assert_eq!(b.await.unwrap(), Ok(Done::TookEffect));
        let applied = controller.applied();
        assert_eq!(applied.len(), 2);
        assert!(applied[1].0 - applied[0].0 >= secs(5));
        // Twelve refused requests in a minute: only ten are logged as requests, all twelve
        // refusals.
        for _ in 0..12 {
            assert!(handle.pause_for(secs(0)).await.is_err());
        }
        assert_eq!(log.count(&["a program asks"]), 10);
        assert_eq!(log.count(&["refused: a pause of 0 hours"]), 12);
        bridge.shutdown().await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_pause_through_the_handle_is_asked_for_exactly_and_never_rounded_up() {
    within(DAY, async {
        let controller = Controller::new();
        let bridge = start(&controller);
        let handle = bridge.heating();
        tokio::time::sleep(secs(1)).await;
        // Ten minutes is ten minutes (this stand-in has no clock in its reads: the refusal is
        // the client's, and it names the end it was asked for, not an hour).
        let outcome = handle.pause_for(secs(600)).await;
        let Err(Failed::Refused(why)) = &outcome else {
            panic!("{outcome:?}")
        };
        assert!(!why.contains("hours"), "{why}");
        // Under two minutes, and over 72 hours, by the bridge's own limits.
        for seconds in [1u64, 119, 72 * 3600 + 1] {
            let outcome = handle.pause_for(secs(seconds)).await;
            assert!(matches!(outcome, Err(Failed::Refused(_))), "{seconds}");
        }
        bridge.shutdown().await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_request_after_the_bridge_has_stopped_is_answered_and_does_not_wait() {
    within(DAY, async {
        let controller = Controller::new();
        let bridge = start(&controller);
        let handle = bridge.heating();
        tokio::time::sleep(secs(1)).await;
        bridge.shutdown().await;
        let outcome = handle.ventilation_boost(true).await;
        assert!(matches!(outcome, Err(Failed::Stopped(_))), "{outcome:?}");
        assert!(controller.applied().is_empty());
    })
    .await;
}
