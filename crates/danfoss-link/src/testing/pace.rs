//! The fake controller's half of the pairing (PACE), after the description in the docstring of
//! `pairing.py` and spec. It has its own arithmetic below and shares only the
//! curve primitives with the client.
//!
//! The server's steps:
//!
//! 1. read `client_hello`; answer `server_hello {1: 1, 2: 0, 3: salt, 4: iv, 5: z}` where
//!    `z` is the secret nonce encrypted with a key made from the password and both public keys;
//! 2. both sides send `xy = G*a` and map the generator: `G' = G*nonce + (peer xy)*a`;
//! 3. both send `pk = G'*b`; the shared point is `(peer pk)*b`;
//! 4. both send `proof = hex(HMAC-SHA256(SHA-256(shared), peer's pk))` (the proof is over the key the
//!    peer sent, so each side can check it with its own key);
//! 5. `contact_info` both ways.

use super::{Conn, Inner, PairedClient, read_frame, write_tagged};
use crate::cert::{PeerCertificate, spki_to_pem};
use crate::curve::rand_core::UnwrapErr;
use crate::curve::{Point, PrivateKey, Scalar};
use crate::proto::pb::{Message, Writer};
use aes::Aes256;
use cbc::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::NoPadding};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::time::sleep;

const PACE_MAGIC: u32 = 0xF09D_8CA7;
/// "a literal constant in the app's pace.lua" (comment in the reference's fake).
const SALT: &[u8] = b"1234";

fn random_scalar() -> Scalar {
    PrivateKey::generate(&mut UnwrapErr(getrandom::SysRng)).to_scalar()
}

fn encode(p: &Point) -> Vec<u8> {
    p.to_uncompressed().expect("not the identity").to_vec()
}

/// `u16 length + bytes` for the password and the two key texts, then 0xFF.
fn pi(password: &str, controller_pem: &str, client_pem: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for item in [
        password.as_bytes(),
        controller_pem.as_bytes(),
        client_pem.as_bytes(),
    ] {
        out.extend_from_slice(&(item.len() as u16).to_be_bytes());
        out.extend_from_slice(item);
    }
    out.push(0xFF);
    out
}

fn proof_over(shared: &Point, key: &[u8]) -> Vec<u8> {
    let mac_key = Sha256::digest(encode(shared));
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&mac_key).expect("any length");
    mac.update(key);
    hex::encode(mac.finalize().into_bytes()).into_bytes()
}

/// The encrypted nonce: AES-256-CBC, zero IV, key = the first 16 bytes of
/// PBKDF2-HMAC-SHA256(pi, salt, 1024) padded with zeros to 32 bytes; plaintext = the nonce as
/// 40 big-endian bytes followed by 24 random bytes.
fn encrypted_nonce(pi: &[u8], nonce: &Scalar) -> Vec<u8> {
    let mut derived = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(pi, SALT, 1024, &mut derived);
    let mut key = [0u8; 32];
    key[..16].copy_from_slice(&derived[..16]);
    let mut plain = [0u8; 64];
    plain[..40].copy_from_slice(nonce.to_be_bytes().as_slice());
    getrandom::fill(&mut plain[40..]).expect("random numbers");
    let mut buf = plain;
    cbc::Encryptor::<Aes256>::new(&key.into(), &[0u8; 16].into())
        .encrypt_padded::<NoPadding>(&mut buf, 64)
        .expect("64 bytes is a whole number of blocks");
    buf.to_vec()
}

fn single(payload: &[u8]) -> Result<Vec<u8>, String> {
    Ok(Message::parse(payload)
        .map_err(|e| e.0)?
        .bytes(1)
        .unwrap_or_default()
        .to_vec())
}

async fn expect(conn: &mut Conn, tag: u8) -> Result<Vec<u8>, String> {
    let frame = read_frame(conn).await?;
    let (&got, payload) = frame.split_first().ok_or("an empty frame")?;
    if got != tag {
        return Err(format!("expected pairing message {tag}, got {got}"));
    }
    Ok(payload.to_vec())
}

fn record_failure(inner: &Inner) {
    let mut s = inner.lock();
    s.stats.pairings_failed += 1;
    s.wrong_attempts += 1;
    if s.wrong_attempts >= 3 {
        s.code_open = false;
    }
}

/// A party that does not know the code: it answers with a point of its own and then sends the
/// client's own key and proof back.
async fn reflect(inner: &Arc<Inner>, conn: &mut Conn) -> Result<(), String> {
    inner.log("controller: reflecting the client's messages (it does not know the code)");
    let xy = encode(&Point::mul_generator(&random_scalar()));
    write_tagged(conn, 3, &Writer::new().bytes(1, &xy).finish()).await?;
    let _client_xy = expect(conn, 3).await?;
    let client_pk = expect(conn, 4).await?;
    write_tagged(conn, 4, &client_pk).await?;
    let client_proof = expect(conn, 5).await?;
    write_tagged(conn, 5, &client_proof).await?;
    // Whatever the client does next, nothing is ever stored.
    let _ = read_frame(conn).await;
    record_failure(inner);
    Ok(())
}

/// Run the controller's side of one pairing session with `client`.
pub(super) async fn respond(
    inner: &Arc<Inner>,
    conn: &mut Conn,
    client: &PeerCertificate,
) -> Result<(), String> {
    let hello = expect(conn, 1).await?;
    let hello = Message::parse(&hello).map_err(|e| e.0)?;
    if hello.int(1) != Some(u64::from(PACE_MAGIC))
        || hello.int(2) != Some(1)
        || hello.int(3) != Some(0)
    {
        return Err("the client_hello is not PACE version 1.0".into());
    }
    let sw = inner.switches();
    sleep(sw.controller_delay).await;

    let password = &inner.password;
    let pi = pi(
        password,
        &spki_to_pem(inner.controller_identity.certificate().spki_der()),
        &spki_to_pem(client.spki_der()),
    );
    let nonce = random_scalar();
    let z = encrypted_nonce(&pi, &nonce);
    // A controller sends a 16-byte iv field that nobody uses (the key exchange runs with a zero
    // IV). Here it is random.
    let mut iv = [0u8; 16];
    getrandom::fill(&mut iv).expect("random numbers");
    let server_hello = Writer::new()
        .varint(1, 1)
        .varint(2, 0)
        .bytes(3, SALT)
        .bytes(4, &iv)
        .bytes(5, &z)
        .finish();
    write_tagged(conn, 2, &server_hello).await?;

    if sw.pace_reflects {
        return reflect(inner, conn).await;
    }
    let (a, b) = (random_scalar(), random_scalar());
    let mut xy = encode(&Point::mul_generator(&a));
    if sw.pace_off_curve_point {
        // Move y until the point is no longer on the curve.
        while Point::from_uncompressed(&xy).is_ok() {
            xy[80] = xy[80].wrapping_add(1);
        }
    }
    write_tagged(conn, 3, &Writer::new().bytes(1, &xy).finish()).await?;

    let client_xy = single(&expect(conn, 3).await?)?;
    let client_xy = Point::from_uncompressed(&client_xy).map_err(|e| e.to_string())?;
    let mapped = Point::mul_generator(&nonce).add(&client_xy.mul(&a));
    let my_pk = mapped.mul(&b);
    write_tagged(conn, 4, &Writer::new().bytes(1, &encode(&my_pk)).finish()).await?;

    let client_pk_bytes = single(&expect(conn, 4).await?)?;
    let client_pk = Point::from_uncompressed(&client_pk_bytes).map_err(|e| e.to_string())?;
    let shared = client_pk.mul(&b);

    let mut my_proof = proof_over(&shared, &client_pk_bytes);
    if sw.pace_wrong_proof {
        my_proof[0] = if my_proof[0] == b'0' { b'1' } else { b'0' };
    }
    let their_expected = proof_over(&shared, &encode(&my_pk));

    // Two orders are possible (the documents do not say which a controller uses): proofs are
    // sent first and checked after, or the client's proof is checked first and the controller
    // stays silent if it is wrong. Both end with the controller closing the connection.
    let proof_ok;
    if sw.pace_close_on_bad_proof {
        let their_proof = single(&expect(conn, 5).await?)?;
        proof_ok = their_proof == their_expected;
        if proof_ok {
            write_tagged(conn, 5, &Writer::new().bytes(1, &my_proof).finish()).await?;
        }
    } else {
        write_tagged(conn, 5, &Writer::new().bytes(1, &my_proof).finish()).await?;
        let their_proof = single(&expect(conn, 5).await?)?;
        proof_ok = their_proof == their_expected;
    }
    if !proof_ok {
        inner.log("controller: the client's proof is wrong (wrong code); closing");
        record_failure(inner);
        conn.drop_connection().await;
        return Ok(());
    }
    write_tagged(
        conn,
        6,
        &Writer::new().text(1, &inner.controller_name).finish(),
    )
    .await?;
    let contact = expect(conn, 6).await?;
    let name = Message::parse(&contact).map_err(|e| e.0)?.text(1);
    let peer_id = client.peer_id();
    inner.log(format!("controller: paired with {peer_id} ({name:?})"));
    {
        let mut s = inner.lock();
        s.paired.retain(|p| p.peer_id != peer_id);
        s.paired.push(PairedClient { peer_id, name });
        s.stats.pairings_ok += 1;
        if !inner.reusable_code {
            s.code_open = false;
        }
    }
    let _ = conn.shutdown().await;
    Ok(())
}
