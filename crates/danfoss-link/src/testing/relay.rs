//! The fake relay: the control connection (spec section 2).
//!
//! Tags (spec 2.2): HANDSHAKE 1, BYE 2, PING 4, PING_REPLY 5, PLACE_CALL 10, PLACE_CALL_REPLY 11,
//! SET_PEER_WHITELIST 20, SET_PEER_WHITELIST_REPLY 21, PLACE_PAIRING_CALL 32, ..._REPLY 33.

use super::{Conn, Inner, TokenKind, accept_tls, read_frame, write_tagged};
use crate::proto::pb::{Message, Writer};
use crate::tls::testing::ServerConfig;
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio::time::sleep;

const CONTROL_MAGIC: u32 = 0xF09D_8CA8;

pub(super) async fn serve(inner: Arc<Inner>, stream: TcpStream) {
    if let Err(e) = run(&inner, stream).await {
        inner.log(format!("relay: connection ended: {e}"));
    }
}

async fn run(inner: &Arc<Inner>, stream: TcpStream) -> Result<(), String> {
    // Like the vendor's relay: AES-256-GCM, P-256 signed with SHA-256, no extended
    // master secret although offered, its CertificateRequest.
    let mut conn = accept_tls(
        stream,
        ServerConfig::real_relay(inner.relay_identity.clone()),
    )
    .await?;
    let caller = conn
        .client_certificate()
        .map(|c| c.peer_id())
        .ok_or("the client sent no certificate")?;
    inner.lock().stats.control_connections += 1;
    inner.log(format!("relay: TLS up with client {caller}"));

    // The client's handshake comes first (spec 2.3); the relay's follows.
    let first = read_frame(&mut conn).await?;
    if first.first() != Some(&1) {
        return Err("the first message was not a handshake".into());
    }
    let hello = Message::parse(&first[1..]).map_err(|e| e.0)?;
    if hello.int(1) != Some(u64::from(CONTROL_MAGIC)) {
        return Err("the handshake has the wrong magic".into());
    }
    // Spec 2.3: version 1.0 (a real relay may refuse another; the fake does).
    if hello.int(2) != Some(1) || hello.int(3) != Some(0) {
        return Err("the handshake is not version 1.0".into());
    }
    let ours = Writer::new()
        .fixed32(1, CONTROL_MAGIC)
        .varint(2, 1)
        .varint(3, 0)
        .finish();
    write_tagged(&mut conn, 1, &ours).await?;

    // Spec 2.3: "single counter per connection starting at 1, incremented for every request".
    let mut last_request_id = 0;
    loop {
        let frame = read_frame(&mut conn).await?;
        let (&tag, payload) = frame.split_first().ok_or("an empty frame")?;
        let msg = Message::parse(payload).map_err(|e| e.0)?;
        let req_id = msg.int(1).unwrap_or(0);
        if matches!(tag, 4 | 10 | 20 | 32) {
            if req_id <= last_request_id {
                return Err(format!(
                    "request id {req_id} does not follow {last_request_id}: the ids must count up"
                ));
            }
            last_request_id = req_id;
        }
        let delay = inner.switches().relay_delay;
        match tag {
            20 => {
                let peers: Vec<String> = msg
                    .all_bytes(2)
                    .into_iter()
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .collect();
                inner.log(format!("relay: whitelist {peers:?}"));
                let peers_empty = peers.is_empty();
                inner.lock().stats.last_whitelist = peers;
                sleep(delay).await;
                let sw = inner.switches();
                if sw.relay_refuses || (sw.relay_refuses_nonempty_whitelist && !peers_empty) {
                    inner.log("relay: refusing: bye (denied)");
                    let bye = Writer::new().varint(1, 3).text(2, "denied").finish();
                    write_tagged(&mut conn, 2, &bye).await?;
                    let _ = conn.shutdown().await;
                    return Ok(());
                }
                write_tagged(&mut conn, 21, &Writer::new().varint(1, req_id).finish()).await?;
                if sw.relay_pings {
                    write_tagged(&mut conn, 4, &Writer::new().varint(1, 77).finish()).await?;
                }
            }
            10 => place_call(inner, &mut conn, &caller, &msg, req_id, delay).await?,
            32 => place_pairing_call(inner, &mut conn, &msg, req_id, delay).await?,
            4 => {
                inner.lock().stats.client_pings.push(req_id);
                write_tagged(&mut conn, 5, &Writer::new().varint(1, req_id).finish()).await?;
            }
            5 => {
                inner.lock().stats.ping_replies.push(req_id);
                inner.log(format!("relay: ping reply {req_id}"));
            }
            13 => {}
            other => inner.log(format!("relay: ignoring message type {other}")),
        }
    }
}

fn routing(inner: &Inner, peer: &[u8], token: &[u8]) -> Vec<u8> {
    let router = Writer::new()
        .text(1, &inner.router_addr.ip().to_string())
        .varint(2, u64::from(inner.router_addr.port()))
        .finish();
    Writer::new()
        .bytes(3, peer)
        .bytes(4, &router)
        .bytes(5, token)
        .finish()
}

async fn place_call(
    inner: &Arc<Inner>,
    conn: &mut Conn,
    caller: &str,
    msg: &Message<'_>,
    req_id: u64,
    delay: std::time::Duration,
) -> Result<(), String> {
    let peer = msg.bytes(2).unwrap_or_default().to_vec();
    let protocol = msg.text(3).unwrap_or_default();
    sleep(delay).await;
    let controller_id = inner.controller_identity.certificate().peer_id();
    let known = inner.lock().paired.iter().any(|p| p.peer_id == caller);
    let unavailable = {
        let mut s = inner.lock();
        s.stats.place_calls += 1;
        if s.switches.peer_not_available {
            true
        } else if s.switches.peer_not_available_times > 0 {
            s.switches.peer_not_available_times -= 1;
            true
        } else {
            false
        }
    };
    let known = known || inner.switches().relay_skips_whitelist_check;
    let ok = !unavailable && protocol == "cc_json" && known && peer == controller_id.as_bytes();
    inner.log(format!(
        "relay: place_call from {caller} to {} protocol {protocol}: {}",
        String::from_utf8_lossy(&peer),
        if ok { "OK" } else { "PEER_NOT_AVAILABLE" }
    ));
    let reply = if ok {
        let token = inner.new_token(TokenKind::Call);
        Writer::new()
            .varint(1, req_id)
            .varint(2, 0)
            .bytes(3, &routing(inner, &peer, &token))
            .finish()
    } else {
        Writer::new()
            .varint(1, req_id)
            .varint(2, 1)
            .text(4, "PEER_NOT_AVAILABLE")
            .finish()
    };
    write_tagged(conn, 11, &reply).await
}

async fn place_pairing_call(
    inner: &Arc<Inner>,
    conn: &mut Conn,
    msg: &Message<'_>,
    req_id: u64,
    delay: std::time::Duration,
) -> Result<(), String> {
    let pair_id = msg.text(2).unwrap_or_default();
    sleep(delay).await;
    let ok = {
        let mut s = inner.lock();
        s.stats.pairing_calls += 1;
        let ok = pair_id == inner.pair_id && s.code_open && !s.switches.pairing_code_expired;
        // The code is used up as soon as a call was placed with it, whether or not the pairing
        // then succeeds.
        if ok && !inner.reusable_code {
            s.code_open = false;
        }
        ok
    };
    inner.log(format!(
        "relay: place_pairing_call for pair ID {pair_id:?}: {}",
        if ok {
            "OK"
        } else {
            "PEER_NOT_AVAILABLE (no such code)"
        }
    ));
    let reply = if ok {
        let token = inner.new_token(TokenKind::Pairing);
        let peer = inner.controller_identity.certificate().peer_id();
        Writer::new()
            .varint(1, req_id)
            .varint(2, 0)
            .bytes(3, &routing(inner, peer.as_bytes(), &token))
            .finish()
    } else {
        Writer::new()
            .varint(1, req_id)
            .varint(2, 1)
            .text(4, "PEER_NOT_AVAILABLE")
            .finish()
    };
    write_tagged(conn, 33, &reply).await
}
