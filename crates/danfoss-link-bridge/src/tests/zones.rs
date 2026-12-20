//! A controller with more than one zone, against the stand-in controller in real time: every
//! zone gets its entities, the living zone keeps its ids, and a change for another zone is
//! refused without a request.

use danfoss_link::testing::{FakeGrid, GridConfig, House};

use super::bridge::ClientSource;
use super::extras::ExtraConfig;
use super::grid::{limited, paired, relay_for};
use super::*;

/// The surveyed house with a second zone, `Upstairs`, that has one of the rooms that are in no
/// zone.
async fn two_zones() -> (FakeGrid, i64) {
    let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
    grid.seed_from_survey(&House::survey_dir()).unwrap();
    let (house, rooms) = House::from_survey(&House::survey_dir()).unwrap();
    let in_a_zone: Vec<i64> = house
        .zones
        .iter()
        .flat_map(|z| z["rooms"].as_array().unwrap().iter())
        .map(|id| id.as_i64().unwrap())
        .collect();
    let alone = rooms
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .find(|id| !in_a_zone.contains(id))
        .expect("a room in no zone");
    grid.update_house(|h| {
        let mut upstairs = h.zones[0].clone();
        upstairs["name"] = json!("Upstairs");
        upstairs["regulationType"] = json!("Manual");
        upstairs["rooms"] = json!([alone]);
        h.zones.push(upstairs);
    });
    (grid, alone)
}

#[tokio::test]
async fn every_zone_gets_its_entities_and_only_the_living_zone_takes_changes() {
    limited(async {
        let (_log, _guard) = capture();
        let (grid, _) = two_zones().await;
        let credentials = paired(&grid).await;
        let options = danfoss_link::ClientOptions {
            relay: relay_for(&grid),
            ..danfoss_link::ClientOptions::default()
        };
        let timing = Timing {
            poll: Duration::from_millis(400),
            jitter: 0.0,
            ..Timing::new(secs(60))
        };
        let poll = timing.poll;
        let bridge = Bridge::start_with(
            Box::new(ClientSource::new(credentials, options).with_extras()),
            Config {
                read_only: false,
                timing,
            },
            ExtraConfig {
                slow_every: secs(600),
                slow_per_poll: 12,
            },
        );
        let broker = FakeBroker::new();
        let serving = Serving::start(&bridge, test_settings(false, poll), &broker);
        let declared = |object_id: &str| discovered(&broker, "select", object_id).is_some();
        for _ in 0..600 {
            if declared("danfoss_living_zone_mode") && declared("danfoss_upstairs_zone_mode") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let ids: Vec<String> = all_discovered(&broker)
            .into_iter()
            .map(|(_, id, _)| id)
            .collect();
        assert!(declared("danfoss_living_zone_mode"), "{ids:?}");
        assert!(declared("danfoss_upstairs_zone_mode"), "{ids:?}");
        let living = discovered(&broker, "select", "danfoss_living_zone_mode").unwrap();
        assert_eq!(living["name"], "Living zone mode");
        assert_eq!(
            living["command_topic"],
            "danfoss/_system/living_zone_mode/set"
        );
        let upstairs = discovered(&broker, "select", "danfoss_upstairs_zone_mode").unwrap();
        assert_eq!(upstairs["name"], "Upstairs zone mode");
        assert_eq!(
            upstairs["command_topic"],
            "danfoss/_system/upstairs_zone_mode/set"
        );
        for _ in 0..200 {
            if retained_text(&broker, "danfoss/_system/upstairs_zone_mode").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            retained_text(&broker, "danfoss/_system/upstairs_zone_mode").as_deref(),
            Some("Manual")
        );
        // A change for the other zone: refused, said in the last command, nothing sent.
        broker.publish(Publish::text(
            "danfoss/_system/upstairs_zone_mode/set",
            "Schedule",
        ));
        let refused = |broker: &FakeBroker| {
            retained_text(broker, "danfoss/_system/last_command_attributes")
                .is_some_and(|a| a.contains("living zone only"))
        };
        for _ in 0..200 {
            if refused(&broker) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            refused(&broker),
            "{:?}",
            retained_text(&broker, "danfoss/_system/last_command_attributes")
        );
        assert_eq!(
            retained_text(&broker, "danfoss/_system/last_command").as_deref(),
            Some("refused")
        );
        assert!(grid.writes().is_empty(), "{:?}", grid.writes());
        serving.stop().await.expect("a clean stop");
    })
    .await;
}

#[test]
fn a_change_for_a_zone_other_than_living_is_refused_in_words() {
    use super::house::{Stamped, ZoneFacts};
    use super::live_controls::{ControlSettings, Target, command, writable_zone};
    let zone = |name: &str, rooms: Vec<i64>| ZoneFacts {
        name: name.to_owned(),
        mode: None,
        rooms,
        schedule: None,
    };
    let view = HouseView {
        zones: Some(Stamped {
            value: vec![zone("Living", vec![0]), zone("Upstairs", vec![1])],
            read_at: Instant::now(),
        }),
        ..HouseView::default()
    };
    assert_eq!(writable_zone("living", &view), Ok(()));
    let why = writable_zone("upstairs", &view).unwrap_err();
    assert!(why.contains("living zone only"), "{why}");
    assert!(why.contains("Upstairs"), "{why}");
    let snapshot = Snapshot::default();
    let settings = ControlSettings::default();
    let why = command(
        &Target::Zone("upstairs".into()),
        "Schedule",
        &snapshot,
        &view,
        &settings,
    )
    .unwrap_err();
    assert!(why.contains("living zone only"), "{why}");
}
