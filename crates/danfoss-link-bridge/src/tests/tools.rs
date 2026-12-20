//! The subcommands besides `run`, against the stand-in relay and controller.

use std::path::Path;

use danfoss_link::testing::{FakeGrid, GridConfig};

use super::cli::{ControllerArgs, PairArgs, RoomsArgs};
use super::grid::{PAIRING_CODE, limited, relay_for};
use super::*;

/// A directory of its own under the system's temporary directory, removed at the end.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).unwrap();
        let path =
            std::env::temp_dir().join(format!("danfoss-link-bridge-{}", hex::encode(random)));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pair_args(grid: &FakeGrid, out: &Path, force: bool) -> PairArgs {
    PairArgs {
        code: PAIRING_CODE.to_owned(),
        out: out.to_owned(),
        name: "Home Assistant".to_owned(),
        force,
        relay: Some(grid.relay_addr().to_string()),
        verbose: false,
    }
}

#[tokio::test]
async fn pair_writes_a_private_credentials_file_that_run_can_load() {
    limited(async {
        let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
        let dir = TempDir::new();
        let out = dir.path().join("credentials.json");
        assert_eq!(crate::tools::pair(&pair_args(&grid, &out, false)).await, 0);
        app::load_credentials(&out).expect("the file loads");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        }
        // `rooms` reads the controller with it.
        let rooms = RoomsArgs {
            controller: ControllerArgs {
                credentials: out.clone(),
                relay: Some(grid.relay_addr().to_string()),
            },
            json: true,
            verbose: false,
        };
        assert_eq!(crate::tools::rooms(&rooms).await, 0);
        assert!(grid.requests().iter().all(|r| r.method == "GET"));
    })
    .await;
}

#[tokio::test]
async fn pair_refuses_to_replace_a_file_without_force_and_does_not_connect() {
    limited(async {
        let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
        let dir = TempDir::new();
        let out = dir.path().join("credentials.json");
        std::fs::write(&out, "the key to another controller").unwrap();
        let before = grid.stats().control_connections;
        assert_eq!(crate::tools::pair(&pair_args(&grid, &out, false)).await, 2);
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "the key to another controller"
        );
        assert_eq!(
            grid.stats().control_connections,
            before,
            "the code is not used up"
        );
        // With --force it is replaced.
        assert_eq!(crate::tools::pair(&pair_args(&grid, &out, true)).await, 0);
        app::load_credentials(&out).expect("the new file loads");
    })
    .await;
}

#[test]
fn a_credentials_file_that_is_missing_or_broken_is_an_error_without_its_content() {
    let dir = TempDir::new();
    let missing = dir.path().join("missing.json");
    let error = app::load_credentials(&missing).unwrap_err().to_string();
    assert!(error.contains("missing.json"), "{error}");
    let broken = dir.path().join("broken.json");
    std::fs::write(&broken, "{\"private_key\": \"c2VjcmV0LWtleS1ieXRlcw\"").unwrap();
    let error = app::load_credentials(&broken).unwrap_err().to_string();
    assert!(error.contains("broken.json"), "{error}");
    assert!(!error.contains("c2VjcmV0"), "{error}");
}

#[tokio::test]
async fn a_code_rejected_before_sending_is_said_to_be_still_usable() {
    limited(async {
        let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
        let dir = TempDir::new();
        let out = dir.path().join("credentials.json");
        for code in ["abc", "0000-1234-5678"] {
            let error = danfoss_link::pairing::pair(
                code,
                "Home Assistant",
                &danfoss_link::pairing::PairingOptions {
                    relay: relay_for(&grid),
                },
            )
            .await
            .unwrap_err();
            assert_eq!(
                crate::tools::pairing_advice(&error),
                "This code was not sent; it can still be used.",
                "{code}: {error}"
            );
            let args = PairArgs {
                code: code.to_owned(),
                ..pair_args(&grid, &out, false)
            };
            assert_eq!(crate::tools::pair(&args).await, 1);
        }
        assert_eq!(grid.stats().control_connections, 0);
        assert!(!out.exists());
    })
    .await;
}

#[tokio::test]
async fn a_wrong_last_part_of_the_code_is_said_to_use_the_code_up() {
    limited(async {
        let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
        let wrong = format!("{}1111", &PAIRING_CODE[..PAIRING_CODE.len() - 4]);
        let error = danfoss_link::pairing::pair(
            &wrong,
            "Home Assistant",
            &danfoss_link::pairing::PairingOptions {
                relay: relay_for(&grid),
            },
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not match the one shown on the controller"),
            "{error}"
        );
        assert!(
            crate::tools::pairing_advice(&error).contains("used up"),
            "{error}"
        );
    })
    .await;
}
