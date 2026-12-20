//! Pairing with a controller, using the code its display shows.
//!
//! This is the app's "remote pairing", rebuilt (by the reference integration, from the app's Lua
//! sources) as `custom_components/danfoss_link/api/pairing.py`, which this module follows step by
//! step (the line numbers in the comments refer to it):
//!
//! 1. Make our own key and self-signed certificate.
//! 2. On the relay's control connection send `place_pairing_call` with the code's *pair ID*.
//!    The reply routes us to the controller like a normal call.
//! 3. Open the end-to-end TLS session through the router, presenting our certificate. This is
//!    the one moment we learn the controller's key; it cannot be checked against anything yet, so
//!    the session is [`Trust::Learn`]. It is **authenticated by what follows**: only a controller
//!    that knows the code's password can finish the PACE exchange, and the exchange is bound to
//!    both public keys (they are part of the secret π).
//! 4. Inside TLS run PACE, a password-authenticated key exchange on brainpoolP320r1, with the last
//!    five characters of the code as the password:
//!
//!    ```text
//!    client_hello ->      <- server_hello {salt, iv, z}
//!    xy ->                <- xy
//!    pk ->                <- pk
//!    proof ->             <- proof
//!    contact_info ->      <- contact_info
//!    ```
//! 5. The controller keeps our certificate; we keep its peer ID **and its whole public key**
//!    (the Python keeps only the ID), and tell the relay on the control connection that this
//!    controller may call us.
//!
//! Codes starting with `0000` are for pairing on the local network; those are refused, as in
//! the Python.
//!
//! **Order of checks.** Every point received is validated (on the curve, not the identity) as it
//! arrives, and the controller's proof is verified, in constant time, *before* anything is
//! returned or stored. The controller's rejection of our proof (it just closes the connection)
//! and a proof that does not match both mean the code was wrong.

use crate::cert::{CertError, Identity, PeerCertificate, spki_to_pem};
use crate::credentials::{Credentials, CredentialsError, PeerId};
use crate::curve::rand_core::UnwrapErr;
use crate::curve::{CurveError, Point, PrivateKey, Scalar};
use crate::error::Error;
use crate::proto::frame::FrameBuffer;
use crate::proto::pairing::{
    self as msg, PACE_VERSION, PT_CLIENT_HELLO, PT_CONTACT_INFO, PT_PK, PT_PROOF, PT_SERVER_HELLO,
    PT_XY,
};
use crate::proto::routing::PEER_TIMEOUT;
use crate::relay::{self, Control, RelayOptions, Trust, error_chain, log_failure};
use crate::wire_record::WireStream;

/// A part of the PACE version for a message: "unknown" when the controller left it out.
fn part(v: Option<u64>) -> String {
    v.map_or_else(|| "unknown".to_owned(), |n| n.to_string())
}
use aes::Aes256;
use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::NoPadding};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use subtle::ConstantTimeEq;
use tokio::time::timeout;
use zeroize::Zeroizing;

/// `DEFAULT_NAME` (pairing.py:79).
pub const DEFAULT_NAME: &str = "Home Assistant";
const PASSWORD_LENGTH: usize = 5;
const LAN_CODE_PREFIX: &str = "0000";
/// Characters a person may type between the digits (pairing.py:82).
const CODE_SEPARATORS: &str = "- .,";
const PBKDF2_ROUNDS: u32 = 1024;

/// What can go wrong while pairing. The first four are about the code; the rest are about the
/// network or the protocol.
#[derive(Debug, thiserror::Error)]
pub enum PairingError {
    /// The text is not a pairing code (pairing.py `InvalidPairingCode`).
    #[error("that does not look like a pairing code from the controller")]
    InvalidCode,
    /// A code starting with 0000 is for pairing on the local network, which is not supported.
    #[error(
        "codes starting with 0000 are for pairing on the local network, which is not supported; \
         choose remote pairing on the controller to get a code without 0000"
    )]
    LanPairingNotSupported,
    /// The relay (or the router) could not put us through: no controller is waiting for this
    /// code. It has expired, or it was mistyped in the first part.
    #[error("no controller is waiting for this code ({0}): it has expired or was mistyped")]
    CodeExpired(String),
    /// A controller answered, but the password part of the code did not match.
    #[error("the code does not match the one shown on the controller: {0}")]
    WrongCode(&'static str),
    /// A step took too long.
    #[error("the relay or the controller stopped answering ({0})")]
    Timeout(&'static str),
    /// The relay or the connection failed.
    #[error(transparent)]
    Connection(#[from] Error),
    /// The other side did not follow the protocol (the text says how).
    #[error("the pairing exchange failed: {0}")]
    Protocol(String),
    /// The credentials could not be assembled.
    #[error("cannot make the credentials: {0}")]
    Credentials(#[from] CredentialsError),
    #[error("cannot make our certificate: {0}")]
    Identity(#[from] CertError),
}

/// Settings for [`pair`].
#[derive(Debug, Clone, Default)]
pub struct PairingOptions {
    /// The relay addresses and the time limits.
    pub relay: RelayOptions,
}

// ------------------------------------------------------------------------------------- code

/// Split a code as typed into `(pair_id, password)` (`parse_pairing_code`, pairing.py:104-117).
///
/// The separators `- .,` are dropped. The last five characters are the PACE password; the
/// rest, with its leading zeros, is the pair ID the relay knows the controller's pairing channel
/// by.
pub fn parse_pairing_code(code: &str) -> Result<(String, String), PairingError> {
    let cleaned: String = code
        .trim()
        .chars()
        .filter(|c| !CODE_SEPARATORS.contains(*c))
        .collect();
    if cleaned.len() <= PASSWORD_LENGTH || !cleaned.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(PairingError::InvalidCode);
    }
    if cleaned.starts_with(LAN_CODE_PREFIX) {
        return Err(PairingError::LanPairingNotSupported);
    }
    let (pair_id, password) = cleaned.split_at(cleaned.len() - PASSWORD_LENGTH);
    Ok((pair_id.to_owned(), password.to_owned()))
}

// ------------------------------------------------------------------------------------ PACE

/// π: the password and both public keys, each as a 16-bit length and the bytes, then `0xFF`
/// (`calculate_pi`, pairing.py:151-156). The keys are the PEM texts of the two
/// `SubjectPublicKeyInfo`s, the controller's first.
pub fn calculate_pi(password: &str, controller_pem: &[u8], client_pem: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in [password.as_bytes(), controller_pem, client_pem] {
        out.extend_from_slice(&(item.len() as u16).to_be_bytes());
        out.extend_from_slice(item);
    }
    out.push(0xFF);
    out
}

/// kπ: the first 16 bytes of PBKDF2-HMAC-SHA256(π, salt, 1024 rounds, 32 bytes)
/// (`calculate_kpi`, pairing.py:159-161).
pub fn calculate_kpi(pi: &[u8], salt: &[u8]) -> [u8; 16] {
    let mut full = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(pi, salt, PBKDF2_ROUNDS, &mut full);
    full[..16].try_into().expect("16 bytes")
}

/// The nonce: `z` decrypted with AES-256-CBC, with kπ zero-padded to 32 bytes as the key and a
/// zero IV (the controller's own `iv` field is ignored, as in the Python); the first 40 bytes
/// as a big-endian number (`decode_nonce`, pairing.py:164-177). Like the Python, no padding is
/// checked. The number is reduced modulo the group order, which changes nothing in the
/// point multiplication it is used for.
pub fn decode_nonce(kpi: &[u8; 16], z: &[u8]) -> Result<Scalar, PairingError> {
    if z.is_empty() || !z.len().is_multiple_of(16) {
        return Err(PairingError::Protocol(
            "the controller's server_hello has a malformed nonce".into(),
        ));
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key[..16].copy_from_slice(kpi);
    let mut buf = Zeroizing::new(z.to_vec());
    let plain = cbc::Decryptor::<Aes256>::new(&(*key).into(), &[0u8; 16].into())
        .decrypt_padded::<NoPadding>(&mut buf)
        .map_err(|_| PairingError::Protocol("the nonce could not be decrypted".into()))?;
    let head = &plain[..plain.len().min(40)];
    let nonce = Scalar::from_be_bytes_reduced(head)
        .map_err(|e| PairingError::Protocol(format!("the nonce is unusable: {e}")))?;
    // Beyond the Python: a nonce of zero (or a multiple of the group order) would make the
    // mapped generator just the other side's point. An honest controller never sends one.
    if nonce.is_zero() {
        return Err(PairingError::Protocol(
            "the nonce is unusable: it is zero".into(),
        ));
    }
    Ok(nonce)
}

fn encode_point(p: &Point) -> Result<[u8; 81], PairingError> {
    p.to_uncompressed()
        .map_err(|_| PairingError::Protocol("PACE produced the point at infinity".into()))
}

fn decode_point(bytes: &[u8]) -> Result<Point, PairingError> {
    Point::from_uncompressed(bytes).map_err(|e| match e {
        CurveError::NotOnCurve => {
            PairingError::Protocol("PACE peer sent a point that is not on the curve".into())
        }
        other => PairingError::Protocol(format!("PACE peer sent a bad point ({other})")),
    })
}

/// The proof: `HMAC-SHA256(key = SHA-256(encoded shared point), message = encoded pk)` as
/// lowercase hex text (`proof_token`, pairing.py:180-184).
pub fn proof_token(shared: &Point, pk: &Point) -> Result<Vec<u8>, PairingError> {
    let key = Sha256::digest(encode_point(shared)?);
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&key).expect("any key length");
    mac.update(&encode_point(pk)?);
    Ok(hex::encode(mac.finalize().into_bytes()).into_bytes())
}

/// One side of the PACE steps after the nonce is known (`PaceExchange`, pairing.py:187-219):
/// anonymous ECDH to H, map `G' = nonce*G + H`, ECDH on `G'`, exchange proofs over each other's key.
pub struct PaceExchange {
    nonce: Scalar,
    a: Scalar,
    b: Scalar,
    my_pk: Option<Point>,
    shared: Option<Point>,
    my_proof: Option<Vec<u8>>,
}

fn random_scalar() -> Scalar {
    PrivateKey::generate(&mut UnwrapErr(getrandom::SysRng)).to_scalar()
}

impl PaceExchange {
    pub fn new(nonce: Scalar) -> Self {
        Self::with_secrets(nonce, random_scalar(), random_scalar())
    }

    /// The same with our two secrets given (for tests with known numbers).
    pub(crate) fn with_secrets(nonce: Scalar, a: Scalar, b: Scalar) -> Self {
        Self {
            nonce,
            a,
            b,
            my_pk: None,
            shared: None,
            my_proof: None,
        }
    }

    /// Our point `G*a`.
    pub fn xy(&self) -> Result<[u8; 81], PairingError> {
        encode_point(&Point::mul_generator(&self.a))
    }

    /// From the peer's `xy`: the mapped generator `G' = G*nonce + peer*a`, and our key `G'*b`.
    ///
    /// Beyond the Python: the peer's point must not be our own (a party that only repeats our
    /// messages back to us has not used the password).
    pub fn pk(&mut self, peer_xy: &[u8]) -> Result<[u8; 81], PairingError> {
        let peer = decode_point(peer_xy)?;
        if peer == Point::mul_generator(&self.a) {
            return Err(PairingError::Protocol(
                "PACE peer sent our own point back".into(),
            ));
        }
        let h = peer.mul(&self.a);
        let mapped = Point::mul_generator(&self.nonce).add(&h);
        if mapped.is_identity() {
            return Err(PairingError::Protocol(
                "PACE mapping produced the point at infinity".into(),
            ));
        }
        let pk = mapped.mul(&self.b);
        let encoded = encode_point(&pk)?;
        self.my_pk = Some(pk);
        Ok(encoded)
    }

    /// From the peer's `pk`: the shared point `peer_pk*b`, and our proof over the peer's key.
    ///
    /// Beyond the Python: the peer's key must not be our own. The proof we send is over the
    /// peer's key and the proof we expect is over ours, so a party that sends our own key back
    /// can send our own proof back as "its" proof and pass the check without knowing the
    /// password (a reflection). With a key of its own the two proofs always differ.
    pub fn proof(&mut self, peer_pk: &[u8]) -> Result<Vec<u8>, PairingError> {
        let peer = decode_point(peer_pk)?;
        if self.my_pk.as_ref() == Some(&peer) {
            return Err(PairingError::Protocol(
                "PACE peer sent our own key back".into(),
            ));
        }
        let shared = peer.mul(&self.b);
        let token = proof_token(&shared, &peer)?;
        self.shared = Some(shared);
        self.my_proof = Some(token.clone());
        Ok(token)
    }

    /// Does the peer's proof match (over our own key)? Compared in constant time.
    pub fn verify(&self, peer_proof: &[u8]) -> Result<bool, PairingError> {
        let (Some(shared), Some(mine)) = (&self.shared, &self.my_pk) else {
            return Err(PairingError::Protocol("verify called too early".into()));
        };
        let expected = proof_token(shared, mine)?;
        // Our own proof coming back is never an answer (see `proof`).
        if self.my_proof.as_deref() == Some(peer_proof) {
            return Ok(false);
        }
        Ok(bool::from(peer_proof.ct_eq(&expected)))
    }
}

// ----------------------------------------------------------------------------- the exchange

async fn step<T>(
    limit: Duration,
    what: &'static str,
    fut: impl Future<Output = Result<T, Error>>,
) -> Result<T, PairingError> {
    match timeout(limit, fut).await {
        Err(_) => Err(PairingError::Timeout(what)),
        Ok(r) => Ok(r?),
    }
}

struct Wire<'a> {
    stream: &'a mut crate::tls::TlsStream<WireStream>,
    buf: FrameBuffer,
    limit: Duration,
}

/// What a PACE message holds, for the log: lengths of its fields, and for a public point its
/// first and last four bytes. Never the proof, the nonce or anything else secret.
fn describe_pace(tag: u8, payload: &[u8]) -> String {
    let point = |p: &[u8]| {
        if p.len() >= 8 {
            format!(
                "point of {} bytes (first 4: {}, last 4: {})",
                p.len(),
                hex::encode(&p[..4]),
                hex::encode(&p[p.len() - 4..])
            )
        } else {
            format!("field of {} bytes", p.len())
        }
    };
    match tag {
        PT_XY | PT_PK => match msg::first_bytes(payload) {
            Ok(p) => point(&p),
            Err(e) => format!("unreadable ({})", e.0),
        },
        PT_PROOF => match msg::first_bytes(payload) {
            Ok(p) => format!("proof of {} bytes", p.len()),
            Err(e) => format!("unreadable ({})", e.0),
        },
        PT_SERVER_HELLO => match msg::parse_server_hello(payload) {
            Ok(h) => format!(
                "version {}.{}, salt {} bytes, iv {} bytes, nonce {} bytes",
                part(h.version.0),
                part(h.version.1),
                h.salt.len(),
                h.iv.len(),
                h.z.len()
            ),
            Err(e) => format!("unreadable ({})", e.0),
        },
        _ => "fields not shown".to_owned(),
    }
}

impl Wire<'_> {
    async fn send(
        &mut self,
        tag: u8,
        payload: &[u8],
        what: &'static str,
    ) -> Result<(), PairingError> {
        tracing::info!(
            "pairing message sent: tag {tag} ({}), payload {} bytes: {}",
            msg::tag_name(tag),
            payload.len(),
            describe_pace(tag, payload)
        );
        step(
            self.limit,
            what,
            relay::write_tagged(self.stream, tag, payload),
        )
        .await
        .inspect_err(|e| log_failure(what, e))
    }

    /// `expect(tag)` of `_run_pace` (pairing.py:232-235). Returns the payload.
    async fn expect(&mut self, tag: u8, what: &'static str) -> Result<Vec<u8>, PairingError> {
        let (got, payload) = step(
            self.limit,
            what,
            relay::read_tagged(self.stream, &mut self.buf),
        )
        .await
        .inspect_err(|e| log_failure(what, e))?;
        tracing::info!(
            "pairing message received: tag {got} ({}), payload {} bytes: {}",
            msg::tag_name(got),
            payload.len(),
            describe_pace(got, &payload)
        );
        if got != tag {
            let e = PairingError::Protocol(format!("expected pairing message {tag}, got {got}"));
            log_failure(what, &e);
            return Err(e);
        }
        Ok(payload)
    }
}

/// The client side of PACE over the established stream (`_run_pace`, pairing.py:228-270).
async fn run_pace(
    wire: &mut Wire<'_>,
    password: &str,
    controller: &PeerCertificate,
    own: &PeerCertificate,
) -> Result<(), PairingError> {
    wire.send(PT_CLIENT_HELLO, &msg::client_hello(), "sending the hello")
        .await?;
    let hello = msg::parse_server_hello(
        &wire
            .expect(PT_SERVER_HELLO, "waiting for the controller's hello")
            .await?,
    )
    .map_err(|e| PairingError::Protocol(e.0))?;
    if hello.version != (Some(PACE_VERSION.0), Some(PACE_VERSION.1)) {
        let e = PairingError::Protocol(format!(
            "unsupported PACE version {}.{}",
            part(hello.version.0),
            part(hello.version.1)
        ));
        log_failure("checking the controller's PACE version", &e);
        return Err(e);
    }
    tracing::info!("PACE: working out the secret from the code and both public keys");
    // π from the password and the two public-key texts, controller's first.
    let pi = Zeroizing::new(calculate_pi(
        password,
        spki_to_pem(controller.spki_der()).as_bytes(),
        spki_to_pem(own.spki_der()).as_bytes(),
    ));
    let kpi = Zeroizing::new(calculate_kpi(&pi, &hello.salt));
    let mut pace = PaceExchange::new(
        decode_nonce(&kpi, &hello.z)
            .inspect_err(|e| log_failure("decoding the controller's nonce", e))?,
    );

    wire.send(PT_XY, &msg::single_bytes(&pace.xy()?), "sending our point")
        .await?;
    let peer_xy = first(
        &wire
            .expect(PT_XY, "waiting for the controller's point")
            .await?,
    )?;
    let pk = pace
        .pk(&peer_xy)
        .inspect_err(|e| log_failure("checking the controller's point", e))?;
    wire.send(PT_PK, &msg::single_bytes(&pk), "sending our key")
        .await?;
    let peer_pk = first(
        &wire
            .expect(PT_PK, "waiting for the controller's key")
            .await?,
    )?;
    let proof = pace
        .proof(&peer_pk)
        .inspect_err(|e| log_failure("checking the controller's key", e))?;
    wire.send(PT_PROOF, &msg::single_bytes(&proof), "sending our proof")
        .await?;
    // If the password was wrong the controller closes the connection instead of answering.
    let peer_proof = match wire
        .expect(
            PT_PROOF,
            "waiting for the controller's proof (a wrong code can look like this)",
        )
        .await
    {
        Ok(p) => first(&p)?,
        Err(PairingError::Connection(Error::ConnectionLost(_))) => {
            let e = PairingError::WrongCode("the controller rejected the code");
            tracing::warn!(
                "the controller closed the connection instead of sending its proof: it most likely rejected our proof"
            );
            log_failure("waiting for the controller's proof", &e);
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    if !pace.verify(&peer_proof)? {
        let e = PairingError::WrongCode("the controller's proof does not match");
        log_failure("checking the controller's proof", &e);
        return Err(e);
    }
    tracing::info!("PACE: the controller's proof matches ours: the code was right");
    Ok(())
}

fn first(payload: &[u8]) -> Result<Vec<u8>, PairingError> {
    msg::first_bytes(payload).map_err(|e| PairingError::Protocol(e.0))
}

/// Pair with the controller that shows `code`, as a device called `name` (used as the name in
/// our certificate and as our contact information). Returns the credentials; **nothing is
/// stored by this function**: save them with [`Credentials::save`].
///
/// This talks to the relay in `options.relay` (the vendor's by default). Pairing codes are short
/// lived and single use: an attempt that got past the pairing call uses the code up, even if the
/// pairing then fails.
pub async fn pair(
    code: &str,
    name: &str,
    options: &PairingOptions,
) -> Result<Credentials, PairingError> {
    let result = pair_steps(code, name, options).await;
    if let Err(e) = &result {
        tracing::error!("pairing did not complete: {}", error_chain(e));
    }
    result
}

async fn pair_steps(
    code: &str,
    name: &str,
    options: &PairingOptions,
) -> Result<Credentials, PairingError> {
    let (pair_id, password) =
        parse_pairing_code(code).inspect_err(|e| log_failure("reading the pairing code", e))?;
    tracing::info!("pairing as {name:?} (the code itself is never logged)");
    let identity = Arc::new(Identity::generate(
        &mut UnwrapErr(getrandom::SysRng),
        name,
        SystemTime::now(),
    )?);

    tracing::info!(
        "made our own key and certificate: peer ID {}, SubjectPublicKeyInfo SHA-256 {}",
        identity.peer_id(),
        hex::encode(Sha256::digest(identity.certificate().spki_der()))
    );

    // The control connection, with an empty whitelist (`_PairingClient._whitelist`).
    let control = Control::connect(&identity, &[], &options.relay).await?;
    // Whatever happens next, the relay is told goodbye properly (close_notify), not dropped.
    let result = pair_on_control(&control, &identity, &pair_id, &password, name, options).await;
    control.close().await;
    result
}

/// Everything after the control connection is up. The caller closes `control`.
async fn pair_on_control(
    control: &Control,
    identity: &Arc<Identity>,
    pair_id: &str,
    password: &str,
    name: &str,
    options: &PairingOptions,
) -> Result<Credentials, PairingError> {
    let t = options.relay.timeouts;
    // (The pair ID is part of the code, so it is not logged.)
    tracing::info!("asking the relay to place the pairing call (the code's pair ID is not logged)");
    let routing = match control.place_pairing_call(pair_id).await {
        Ok(r) => r,
        Err(Error::PeerNotAvailable(text)) => {
            let e = PairingError::CodeExpired(text);
            log_failure("asking the relay to place the pairing call", &e);
            return Err(e);
        }
        Err(e) => {
            log_failure("asking the relay to place the pairing call", &e);
            return Err(e.into());
        }
    };
    // Like the app, only the first router is used (pairing.py:236).
    let router = &routing.routers[0];
    let (tcp, rest) = match relay::hop(
        &router.host,
        router.port,
        &routing.token,
        &t,
        options.relay.wire_record.as_ref(),
    )
    .await
    {
        Ok(x) => x,
        Err(Error::Routing {
            code: Some(PEER_TIMEOUT),
            ..
        }) => {
            return Err(PairingError::CodeExpired(
                "the controller did not pick up the pairing call".into(),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let mut stream = relay::tls_to_controller(tcp, rest, identity, &Trust::Learn, &t).await?;
    let controller = stream.peer_certificate().clone();

    let result: Result<Option<String>, PairingError> = async {
        let mut wire = Wire {
            stream: &mut stream,
            buf: FrameBuffer::new(),
            limit: t.request,
        };
        run_pace(&mut wire, password, &controller, identity.certificate()).await?;
        tracing::info!("PACE succeeded; exchanging contact information");
        wire.send(
            PT_CONTACT_INFO,
            &msg::contact_info(name),
            "sending our contact information",
        )
        .await?;
        let info = wire
            .expect(
                PT_CONTACT_INFO,
                "waiting for the controller's contact information",
            )
            .await?;
        msg::parse_contact_info(&info).map_err(|e| PairingError::Protocol(e.0))
    }
    .await;
    // The tunnel to the controller is closed properly whether pairing worked or not.
    let _ = timeout(Duration::from_secs(1), stream.shutdown()).await;
    drop(stream);
    let controller_name = result?;

    let peer_id: PeerId = controller
        .peer_id()
        .parse()
        .map_err(|e: CredentialsError| PairingError::Protocol(e.to_string()))?;
    tracing::info!("paired with the controller {peer_id} (it calls itself {controller_name:?})");
    // pairing.py:`client.set_whitelist([cc_peer_id])`. Beyond the Python, a failure here does not
    // lose the pairing: the controller has already accepted us, and every later connection
    // sends the whitelist again anyway.
    tracing::info!("telling the relay that the controller {peer_id} may call us");
    if let Err(e) = control.set_whitelist(&[peer_id.to_colon_hex()]).await {
        tracing::warn!(
            "paired, but the relay did not take the whitelist ({e}); it is sent again on every connection"
        );
    }
    Ok(Credentials::new(
        identity.clone(),
        peer_id,
        controller.spki_der().to_vec(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small(n: u8) -> Scalar {
        Scalar::from_be_bytes_reduced(&[n]).unwrap()
    }

    #[test]
    fn code_parsing() {
        // The reference's tests/test_pairing.py:122-135
        for (code, id, pw) in [
            ("0012-3456-7890", "0012345", "67890"),
            (" 0012 3456 7890 ", "0012345", "67890"),
            ("0012.3456,7890", "0012345", "67890"),
            ("123456", "1", "23456"),
        ] {
            assert_eq!(
                parse_pairing_code(code).unwrap(),
                (id.into(), pw.into()),
                "{code}"
            );
        }
        for bad in ["", "12345", "12-34-5", "1234/56789", "１２３４５６７"] {
            assert!(
                matches!(parse_pairing_code(bad), Err(PairingError::InvalidCode)),
                "{bad:?}"
            );
        }
        assert!(matches!(
            parse_pairing_code("0000-1234-5678"),
            Err(PairingError::LanPairingNotSupported)
        ));
    }

    // The known answers of the reference's tests/test_pairing.py lines 152-165
    // (`test_pace_known_answers`), which the Python's author computed "with the reference sketch of
    // pace.lua".
    #[test]
    fn known_answer_pi() {
        let pi = calculate_pi("12345", b"SRV-PEM", b"CLI-PEM");
        assert_eq!(
            hex::encode(&pi),
            "0005313233343500075352562d50454d0007434c492d50454dff"
        );
    }

    #[test]
    fn known_answer_kpi() {
        let pi = calculate_pi("12345", b"SRV-PEM", b"CLI-PEM");
        assert_eq!(
            hex::encode(calculate_kpi(&pi, b"1234")),
            "5ae3b58fbcfa674d81183fcff29c332a"
        );
    }

    #[test]
    fn known_answer_nonce() {
        let pi = calculate_pi("12345", b"SRV-PEM", b"CLI-PEM");
        let kpi = calculate_kpi(&pi, b"1234");
        let z: Vec<u8> = (0..64).collect();
        let nonce = decode_nonce(&kpi, &z).unwrap();
        assert_eq!(
            hex::encode(nonce.to_be_bytes().as_slice()),
            "2afd982d871608f78eebbbf63949c5749b7f374427ac40cebfc096ab4066915474af9d87e5fc4f34"
        );
    }

    #[test]
    fn known_answer_proof_token() {
        let g = Point::generator();
        let token = proof_token(&g.mul(&small(7)), &g.mul(&small(11))).unwrap();
        assert_eq!(
            token,
            b"47ed1ee5b34bc775ec1dd00b474324a81e363ed196af310397f12ea90f9bccf9"
        );
    }

    #[test]
    fn nonce_input_checks() {
        let kpi = [1u8; 16];
        assert!(decode_nonce(&kpi, &[]).is_err());
        assert!(decode_nonce(&kpi, &[0; 17]).is_err());
        assert!(decode_nonce(&kpi, &[0; 16]).is_ok());
    }

    /// `test_pace_exchange`: both sides with the same nonce agree; with different nonces not.
    #[test]
    fn both_sides_agree_only_with_the_same_nonce() {
        for same in [true, false] {
            let nonce = random_scalar();
            let other = if same { nonce } else { random_scalar() };
            let (mut client, mut server) = (PaceExchange::new(nonce), PaceExchange::new(other));
            let (cx, sx) = (client.xy().unwrap(), server.xy().unwrap());
            let (cpk, spk) = (client.pk(&sx).unwrap(), server.pk(&cx).unwrap());
            let (cproof, sproof) = (client.proof(&spk).unwrap(), server.proof(&cpk).unwrap());
            assert_eq!(client.verify(&sproof).unwrap(), same);
            assert_eq!(server.verify(&cproof).unwrap(), same);
        }
    }

    /// `test_pace_rejects_bad_points`
    #[test]
    fn bad_points_are_refused() {
        let good = encode_point(&Point::generator().mul(&small(3))).unwrap();
        let mut off_curve = good;
        off_curve[80] ^= 1;
        let mut pace = PaceExchange::new(small(5));
        for bad in [&off_curve[..], &good[..80], &[2u8; 41][..], &[0u8; 81][..]] {
            assert!(matches!(pace.pk(bad), Err(PairingError::Protocol(_))));
            assert!(matches!(pace.proof(bad), Err(PairingError::Protocol(_))));
        }
        assert!(
            pace.verify(b"x").is_err(),
            "verify before the exchange is an error"
        );
    }

    fn multiple(n: u8) -> Point {
        Point::generator().mul(&small(n))
    }

    /// Which secret multiplies which point, worked out with whole numbers instead of the code:
    /// nonce 7, our secrets a=3 and b=5, the peer's point 11*G and key 13*G (pairing.py:195-217:
    /// `mapped = G*nonce + peer_xy*a`, `my_pk = mapped*b`, `shared = peer_pk*b`).
    ///
    /// * mapped = 7G + 3*(11G) = 40G; my key = 5*(40G) = 200G; our xy = 3G;
    /// * shared = 5*(13G) = 65G; our proof = token(65G, 13G) (over the PEER's key);
    /// * the proof we expect from the peer = token(65G, 200G) (over OUR key).
    #[test]
    fn the_mapping_multiplies_the_points_the_python_does() {
        let mut pace = PaceExchange::with_secrets(small(7), small(3), small(5));
        assert_eq!(pace.xy().unwrap(), encode_point(&multiple(3)).unwrap());
        let pk = pace.pk(&encode_point(&multiple(11)).unwrap()).unwrap();
        assert_eq!(
            pk,
            encode_point(&multiple(200)).unwrap(),
            "5 * (7 + 3*11) = 200"
        );
        let proof = pace.proof(&encode_point(&multiple(13)).unwrap()).unwrap();
        assert_eq!(proof, proof_token(&multiple(65), &multiple(13)).unwrap());
        let theirs = proof_token(&multiple(65), &multiple(200)).unwrap();
        assert!(pace.verify(&theirs).unwrap());
        assert!(
            !pace.verify(&proof).unwrap(),
            "our own proof is not an answer"
        );
        // The other ways round give other numbers: 7*5 + 3*11 would be 68, 3*7 + 5*11 = 76.
        assert_ne!(pk, encode_point(&multiple(68)).unwrap());
        assert_ne!(pk, encode_point(&multiple(76)).unwrap());
    }

    /// The reflection attack: a party that knows nothing sends our own messages back. Without the
    /// checks it passes (our proof over its "key", which is ours, is exactly the proof we expect).
    #[test]
    fn a_peer_that_repeats_our_messages_back_is_refused() {
        // Our key sent back as the peer's key.
        let mut pace = PaceExchange::new(random_scalar());
        let attacker = Point::mul_generator(&random_scalar());
        let mine = pace.pk(&encode_point(&attacker).unwrap()).unwrap();
        let err = pace.proof(&mine).unwrap_err();
        assert!(
            matches!(&err, PairingError::Protocol(t) if t.contains("own key")),
            "{err}"
        );

        // Our point sent back as the peer's point.
        let mut pace = PaceExchange::new(random_scalar());
        let ours = pace.xy().unwrap();
        let err = pace.pk(&ours).unwrap_err();
        assert!(
            matches!(&err, PairingError::Protocol(t) if t.contains("own point")),
            "{err}"
        );

        // Even if the key check were passed some other way, our proof is never accepted back.
        let mut pace = PaceExchange::new(random_scalar());
        pace.pk(&encode_point(&attacker).unwrap()).unwrap();
        let theirs = encode_point(&attacker).unwrap();
        let proof = pace.proof(&theirs).unwrap();
        assert!(!pace.verify(&proof).unwrap());
    }

    #[test]
    fn a_zero_nonce_is_refused() {
        // z = the encryption of 16 zero bytes under the key made from this kpi.
        use cbc::cipher::BlockModeEncrypt;
        let kpi = [9u8; 16];
        let mut key = [0u8; 32];
        key[..16].copy_from_slice(&kpi);
        let mut block = [0u8; 16];
        cbc::Encryptor::<Aes256>::new(&key.into(), &[0u8; 16].into())
            .encrypt_padded::<NoPadding>(&mut block, 16)
            .unwrap();
        let err = decode_nonce(&kpi, &block).unwrap_err();
        assert!(
            matches!(&err, PairingError::Protocol(t) if t.contains("zero")),
            "{err}"
        );
    }

    #[test]
    fn proof_comparison_checks_length_and_content() {
        let nonce = random_scalar();
        let (mut c, mut s) = (PaceExchange::new(nonce), PaceExchange::new(nonce));
        let (cx, sx) = (c.xy().unwrap(), s.xy().unwrap());
        let (cpk, spk) = (c.pk(&sx).unwrap(), s.pk(&cx).unwrap());
        let _ = c.proof(&spk).unwrap();
        let good = s.proof(&cpk).unwrap();
        assert!(c.verify(&good).unwrap());
        assert!(!c.verify(&good[..63]).unwrap());
        let mut bad = good.clone();
        bad[0] = if bad[0] == b'0' { b'1' } else { b'0' };
        assert!(!c.verify(&bad).unwrap());
        assert!(!c.verify(&[]).unwrap());
    }
}
