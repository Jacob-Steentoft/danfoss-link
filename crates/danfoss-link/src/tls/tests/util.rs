//! Helpers shared by the TLS tests: fixed identities, a deterministic random source, a pair of
//! connected endpoints, and a timeout around everything.

use crate::cert::Identity;
use crate::curve::rand_core::{TryCryptoRng, TryRng};
use crate::tls::{
    PeerPolicy, Profile, SignatureHash, TlsConfig, TlsError, TlsStream,
    testing::{Framing, Misbehaviour, ServerConfig, ServerError, ServerKx, TestServer},
};
use sha2::{Digest, Sha256};
use std::convert::Infallible;
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};
use tokio::io::DuplexStream;

/// A deterministic "random" source for tests: SHA-256 in counter mode over a seed. Not secure,
/// and marked as a crypto generator only so that the tests can plug it in.
pub struct TestRng {
    seed: [u8; 8],
    counter: u64,
    buffer: Vec<u8>,
}

impl TestRng {
    pub fn new(seed: u64) -> Self {
        Self {
            seed: seed.to_be_bytes(),
            counter: 0,
            buffer: Vec::new(),
        }
    }
}

impl TryRng for TestRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        let mut b = [0u8; 4];
        self.try_fill_bytes(&mut b)?;
        Ok(u32::from_be_bytes(b))
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        let mut b = [0u8; 8];
        self.try_fill_bytes(&mut b)?;
        Ok(u64::from_be_bytes(b))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        for byte in dst {
            if self.buffer.is_empty() {
                let mut h = Sha256::new();
                h.update(self.seed);
                h.update(self.counter.to_be_bytes());
                self.counter += 1;
                self.buffer = h.finalize().to_vec();
                self.buffer.reverse();
            }
            *byte = self.buffer.pop().expect("just filled");
        }
        Ok(())
    }
}

impl TryCryptoRng for TestRng {}

/// Fixed identities, made once per test run (key generation is slow-ish).
pub fn server_identity() -> Arc<Identity> {
    static ID: OnceLock<Arc<Identity>> = OnceLock::new();
    ID.get_or_init(|| make_identity("test server", 1001))
        .clone()
}

pub fn other_server_identity() -> Arc<Identity> {
    static ID: OnceLock<Arc<Identity>> = OnceLock::new();
    ID.get_or_init(|| make_identity("another test server", 1002))
        .clone()
}

pub fn client_identity() -> Arc<Identity> {
    static ID: OnceLock<Arc<Identity>> = OnceLock::new();
    ID.get_or_init(|| make_identity("test client", 1003))
        .clone()
}

fn make_identity(name: &str, seed: u64) -> Arc<Identity> {
    Arc::new(
        Identity::generate(&mut TestRng::new(seed), name, SystemTime::now())
            .expect("an identity can be made"),
    )
}

/// Everything a test may want to vary.
#[derive(Clone)]
pub struct Setup {
    pub profile: Profile,
    pub suite: u16,
    pub hash: SignatureHash,
    pub ems: bool,
    pub request_client_certificate: bool,
    pub client_has_identity: bool,
    pub framing: Framing,
    pub pinned: bool,
    pub misbehaviour: Option<Misbehaviour>,
    /// The key exchange of a server on the app profile: P-256, like a controller with firmware 4.2.1797 (the
    /// default), or brainpoolP320r1 under group 29, as the reference describes. The control
    /// profile always has P-256.
    pub app_kx: ServerKx,
    /// The control profile's server normally does P-256; this is for the case where it does not.
    pub control_kx: ServerKx,
    pub client_seed: u64,
    pub server_seed: u64,
}

impl Setup {
    pub fn new(profile: Profile) -> Self {
        Self {
            profile,
            suite: 0xC02B,
            hash: SignatureHash::Sha256,
            ems: true,
            request_client_certificate: false,
            client_has_identity: true,
            framing: Framing::OneMessagePerRecord,
            pinned: false,
            misbehaviour: None,
            app_kx: ServerKx::P256,
            control_kx: ServerKx::P256,
            client_seed: 11,
            server_seed: 22,
        }
    }

    /// The same setup with the app profile's key exchange on brainpoolP320r1 under group 29.
    pub fn brainpool(mut self) -> Self {
        self.app_kx = ServerKx::Brainpool;
        self
    }

    pub fn client_config(&self) -> TlsConfig {
        let policy = if self.pinned {
            PeerPolicy::Pinned(server_identity().certificate().spki_der().to_vec())
        } else {
            PeerPolicy::AcceptAndReport
        };
        let mut config =
            TlsConfig::new(self.profile, policy).with_rng(TestRng::new(self.client_seed));
        if self.profile == Profile::Control {
            config = config.with_server_name("relay.example.test");
        }
        if self.client_has_identity {
            config = config.with_identity(client_identity());
        }
        config
    }

    pub fn server_config(&self) -> ServerConfig {
        let kx = match self.profile {
            Profile::App => self.app_kx,
            Profile::Control => self.control_kx,
        };
        let mut cfg = ServerConfig::new(server_identity(), kx);
        cfg.suite = self.suite;
        cfg.signature_hash = self.hash;
        cfg.extended_master_secret = self.ems;
        cfg.request_client_certificate = self.request_client_certificate;
        cfg.framing = self.framing;
        cfg.misbehaviour = self.misbehaviour.clone();
        cfg.rng = Box::new(TestRng::new(self.server_seed));
        cfg
    }
}

/// Run a test body, failing it if it takes more than a minute (a hang is a bug).
pub async fn timed<F: Future>(f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(60), f)
        .await
        .expect("the test hung (more than 60 seconds)")
}

pub type ClientResult = Result<TlsStream<DuplexStream>, TlsError>;
pub type ServerResult = Result<TestServer<DuplexStream>, ServerError>;

/// Run both ends of a handshake against each other.
pub async fn handshake(setup: &Setup) -> (ClientResult, ServerResult) {
    let (a, b) = tokio::io::duplex(1 << 20);
    timed(async {
        tokio::join!(
            TlsStream::connect(a, setup.client_config()),
            TestServer::accept(b, setup.server_config())
        )
    })
    .await
}

/// A connected pair; panics if either side fails.
pub async fn connected(setup: &Setup) -> (TlsStream<DuplexStream>, TestServer<DuplexStream>) {
    let (c, s) = handshake(setup).await;
    (
        c.unwrap_or_else(|e| panic!("client handshake failed: {e}")),
        s.unwrap_or_else(|e| panic!("server handshake failed: {e}")),
    )
}

/// The client's error from a handshake that must fail (and no panic or hang).
pub async fn client_error(setup: &Setup) -> TlsError {
    match handshake(setup).await.0 {
        Err(e) => e,
        Ok(_) => panic!("the handshake succeeded but should have failed"),
    }
}

/// Hex text (spaces allowed) to bytes.
pub fn unhex(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    assert!(s.len().is_multiple_of(2), "odd number of hex digits");
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex digit"))
        .collect()
}
