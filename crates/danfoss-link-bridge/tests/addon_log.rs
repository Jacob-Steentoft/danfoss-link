//! The add-on's log, from pairing to the broker settings, holds no pairing code, no Supervisor
//! token and no broker password. A test binary of its own, so that its subscriber is the only
//! one and sees every line.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use danfoss_link::testing::{FakeGrid, GridConfig};
use danfoss_link_bridge::addon::{AddonArgs, AddonEnv, AddonOptions, prepare};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const CODE: &str = "0012-3456-7890";
const TOKEN: &str = "supervisor-token-of-the-test";
const PASSWORD: &str = "broker-password-of-the-test";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A Supervisor on 127.0.0.1 that names a broker with a user and a password.
async fn supervisor() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let body = format!(
        r#"{{"result":"ok","data":{{"host":"broker","port":1883,"ssl":false,"username":"u","password":"{PASSWORD}"}}}}"#
    );
    let answer = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let _ = stream.write_all(answer.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    url
}

#[tokio::test]
async fn the_log_holds_no_code_token_or_password() {
    let captured = Captured::default();
    let writer = captured.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();

    let mut random = [0u8; 8];
    getrandom::fill(&mut random).unwrap();
    let dir = std::env::temp_dir().join(format!("danfoss-link-addon-log-{}", hex::encode(random)));
    std::fs::create_dir_all(&dir).unwrap();

    let result = tokio::time::timeout(Duration::from_secs(120), async {
        let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
        let env = AddonEnv::new(&AddonArgs {
            data_dir: dir.clone(),
            supervisor_url: supervisor().await,
            supervisor_token: Some(TOKEN.to_owned()),
            supervisor_socket: None,
            relay: Some(grid.relay_addr().to_string()),
        });
        let options = AddonOptions {
            pairing_code: Some(CODE.to_owned()),
            ..AddonOptions::default()
        };
        let first = prepare(&env, &options, std::future::pending()).await;
        let second = prepare(&env, &options, std::future::pending()).await;
        (first.map(|_| ()), second.map(|_| ()))
    })
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    let (first, second) = result.expect("the test took more than 120 seconds");
    first.expect("pairing and the broker settings");
    second.expect("the second start");

    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("Paired. Remove the pairing code"), "{log}");
    assert!(log.contains("paired already"), "{log}");
    for secret in [TOKEN, PASSWORD, CODE, "001234567890"] {
        assert!(!log.contains(secret), "{secret} is in the log:\n{log}");
    }
}
