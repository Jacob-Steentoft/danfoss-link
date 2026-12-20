//! The fake router (spec section 3) and the fake controller behind it (spec section 4, and
//! reference protocol.md for the REST interface).

use super::{Canned, Conn, Inner, TokenKind, accept_tls, pace, read_frame, write_frame, writes};
use crate::proto::pb::{Message, Writer};
use crate::tls::testing::{ServerConfig, ServerKx};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::sleep;

const ROUTING_MAGIC: u32 = 0xF09D_8C95;

pub(super) async fn serve_router(inner: Arc<Inner>, stream: TcpStream) {
    if let Err(e) = route(&inner, stream).await {
        inner.log(format!("router/controller: connection ended: {e}"));
    }
}

/// Read one plain `[u16][tag][protobuf]` frame from the router's socket, byte for byte (nothing
/// past it is consumed: the client's TLS hello follows only after `GoAhead`).
async fn read_plain(stream: &mut TcpStream) -> Result<(u8, Vec<u8>), String> {
    let mut head = [0u8; 2];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| e.to_string())?;
    let mut body = vec![0u8; usize::from(u16::from_be_bytes(head))];
    stream
        .read_exact(&mut body)
        .await
        .map_err(|e| e.to_string())?;
    let (&tag, payload) = body.split_first().ok_or("an empty routing frame")?;
    Ok((tag, payload.to_vec()))
}

async fn write_plain(stream: &mut TcpStream, tag: u8, payload: &[u8]) -> Result<(), String> {
    let mut out = ((payload.len() + 1) as u16).to_be_bytes().to_vec();
    out.push(tag);
    out.extend_from_slice(payload);
    stream.write_all(&out).await.map_err(|e| e.to_string())
}

async fn route(inner: &Arc<Inner>, mut stream: TcpStream) -> Result<(), String> {
    // Routing handshake: tag 0, magic, version, token, supported protocols.
    let (tag, payload) = read_plain(&mut stream).await?;
    if tag != 0 {
        return Err(format!("the first routing message has tag {tag}, not 0"));
    }
    let hello = Message::parse(&payload).map_err(|e| e.0)?;
    if hello.int(1) != Some(u64::from(ROUTING_MAGIC)) {
        return Err("the routing handshake has the wrong magic".into());
    }
    if hello.int(2) != Some(1) || hello.int(3) != Some(0) {
        return Err("the routing handshake is not version 1.0".into());
    }
    if hello.text(5).as_deref() != Some("tlsv1_2") {
        return Err("the client does not offer tlsv1_2".into());
    }
    let token = hello.bytes(4).unwrap_or_default().to_vec();
    let kind = inner.lock().tokens.remove(&token);
    let sw = inner.switches();
    let Some(kind) = kind else {
        inner.log("router: unknown token: routing error 3 (invalid token)");
        write_plain(&mut stream, 3, &Writer::new().varint(1, 3).finish()).await?;
        return Ok(());
    };
    if let Some(code) = sw.router_error {
        inner.log(format!("router: answering with routing error {code}"));
        write_plain(&mut stream, 3, &Writer::new().varint(1, code).finish()).await?;
        return Ok(());
    }
    // PleaseHold (tag 1, empty), then GoAhead (tag 2, selected protocol).
    write_plain(&mut stream, 1, &[]).await?;
    if sw.router_never_go_ahead {
        inner.log("router: silent after PleaseHold");
        sleep(Duration::from_secs(3600)).await;
    }
    if sw.router_holds_forever {
        inner.log("router: holding forever");
        loop {
            sleep(Duration::from_millis(10)).await;
            write_plain(&mut stream, 1, &[]).await?;
        }
    }
    sleep(sw.router_delay).await;
    write_plain(&mut stream, 2, &Writer::new().text(1, "tlsv1_2").finish()).await?;
    inner.log("router: GoAhead sent; the controller takes the connection");
    controller(inner, stream, kind).await
}

async fn controller(inner: &Arc<Inner>, stream: TcpStream, kind: TokenKind) -> Result<(), String> {
    let sw = inner.switches();
    let identity = if sw.controller_other_key {
        inner.other_identity.clone()
    } else {
        inner.controller_identity.clone()
    };
    // Like a real controller: P-256 key exchange signed with SHA-512, the three extensions it
    // echoes, its CertificateRequest. The reference's brainpoolP320r1 key exchange
    // is a switch.
    let mut cfg = ServerConfig::real_controller(identity);
    if sw.controller_brainpool_key_exchange {
        cfg.kx = ServerKx::Brainpool;
    }
    let mut conn = accept_tls(stream, cfg).await?;
    let client = conn
        .client_certificate()
        .ok_or("the client sent no certificate")?
        .clone();
    let client_id = client.peer_id();
    inner.lock().stats.tunnels += 1;
    match kind {
        TokenKind::Pairing => {
            inner.log(format!("controller: pairing session with {client_id}"));
            pace::respond(inner, &mut conn, &client).await
        }
        TokenKind::Call => {
            // `mdg_mdg_peer_comm.lua check_socket`: the client must be one the controller paired.
            let known = inner.lock().paired.iter().any(|p| p.peer_id == client_id);
            if !known {
                inner.log(format!("controller: {client_id} is not paired; closing"));
                conn.drop_connection().await;
                return Ok(());
            }
            inner.log(format!("controller: tunnel from {client_id}"));
            serve_requests(inner, &mut conn).await
        }
    }
}

async fn serve_requests(inner: &Arc<Inner>, conn: &mut Conn) -> Result<(), String> {
    loop {
        let idle = inner.switches().controller_idle_close;
        let read = async {
            match idle {
                Some(limit) => tokio::time::timeout(limit, read_frame(conn)).await.ok(),
                None => Some(read_frame(conn).await),
            }
        };
        let body = match read.await {
            Some(Ok(b)) => b,
            Some(Err(_)) => return Ok(()),
            None => {
                inner.log("controller: closing a quiet tunnel");
                conn.drop_connection().await;
                return Ok(());
            }
        };
        let request: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        let id = request["id"]
            .as_u64()
            .ok_or("a request without a numeric id")?;
        let envelope = &request["data"];
        if envelope["type"] != "JsonWebRequest" {
            return Err(format!("unexpected message type {}", envelope["type"]));
        }
        let inner_req = &envelope["data"];
        if inner_req["port"] != 8000 {
            return Err("the request does not name port 8000".into());
        }
        let method = inner_req["method"].as_str().ok_or("no method")?.to_owned();
        let uri = inner_req["uri"].as_str().ok_or("no uri")?.to_owned();
        // Spec 4.3: the path starts with "/" (the controller prepends it to its own address; a
        // uri starting with ":" would name another local port), and the one header the app sends.
        if !uri.starts_with('/') {
            return Err(format!("the uri {uri:?} does not start with '/'"));
        }
        if inner_req["headers"] != json!(["Accept: application/json; charset=utf-8"]) {
            return Err("the request does not carry the Accept header".into());
        }
        let content = inner_req.get("content").cloned();
        inner.log(format!("controller: {method} {uri} (id {id})"));

        let canned = if method == "GET" {
            inner.lock().canned.get(&uri).cloned()
        } else {
            None
        };
        if matches!(canned, Some(Canned::Drop)) {
            inner.log("controller: dropping the tunnel without answering (canned)");
            inner.lock().requests.push(super::SeenRequest {
                method: method.clone(),
                uri: uri.clone(),
                content: content.clone(),
            });
            conn.drop_connection().await;
            return Ok(());
        }
        let (drop_now, sw) = {
            let mut s = inner.lock();
            s.requests.push(super::SeenRequest {
                method: method.clone(),
                uri: uri.clone(),
                content: content.clone(),
            });
            let drop_now = s.switches.drop_tunnel_on_requests > 0;
            if drop_now {
                s.switches.drop_tunnel_on_requests -= 1;
            }
            (drop_now, s.switches.clone())
        };
        if drop_now {
            inner.log("controller: dropping the tunnel without answering");
            conn.drop_connection().await;
            return Ok(());
        }
        sleep(sw.controller_delay).await;

        if sw.unrelated_message {
            let event = json!({"data": {"type": "Event", "data": {}}});
            write_frame(conn, event.to_string().as_bytes()).await?;
        }
        if sw.garbage_json || matches!(canned, Some(Canned::Garbage)) {
            write_frame(conn, b"{this is not json").await?;
            continue;
        }
        let (status, answer) = match sw.status_override {
            Some(status) => (u64::from(status), None),
            None if matches!(canned, Some(Canned::Json(..))) => match canned {
                Some(Canned::Json(status, body)) => (u64::from(status), Some(body)),
                _ => unreachable!("just matched"),
            },
            None => {
                let (status, answer) = handle(inner, &method, &uri, content);
                (status, answer)
            }
        };
        // A real controller answers `GET /api/settings` with a 400 and no body at all.
        let empty_get = method == "GET"
            && answer.is_none()
            && status == 400
            && inner
                .lock()
                .house
                .as_ref()
                .is_some_and(|h| h.is_empty_400(&uri));
        let text = if (sw.empty_content_quirk && method == "PATCH" && status == 200) || empty_get {
            // Spec 4.4: with an empty body the controller splices in nothing: `"content":}}`.
            let description = if empty_get { "Bad Request" } else { "OK" };
            format!(
                r#"{{"id":{id},"cc_time":1,"data":{{"type":"JsonWebResponse","data":{{"headers":[],"status":{status},"statusDescription":"{description}","content":}}}}}}"#
            )
        } else {
            let mut data = json!({
                "headers": [],
                "status": status,
                "statusDescription": if status == 503 {"Service Unavailable (from cc_json)"} else {"OK"},
            });
            if let Some(content) = answer {
                data["content"] = content;
            }
            json!({"id": id, "cc_time": 1, "data": {"type": "JsonWebResponse", "data": data}})
                .to_string()
        };
        write_frame(conn, text.as_bytes()).await?;
    }
}

fn not_found() -> (u64, Option<Value>) {
    (404, Some(json!({"errorMessages": ["Not found"]})))
}

fn bad_request(text: &str) -> (u64, Option<Value>) {
    (400, Some(json!({"errorMessages": [text]})))
}

/// The REST interface (reference protocol.md). The uri may come with or without the leading slash.
fn handle(
    inner: &Arc<Inner>,
    method: &str,
    uri: &str,
    content: Option<Value>,
) -> (u64, Option<Value>) {
    let path = uri.strip_prefix('/').unwrap_or(uri);
    let mut state = inner.lock();
    // With a house, every write goes through the model of `writes.rs`.
    if matches!(method, "PATCH" | "PUT") && state.house.is_some() {
        return handle_write(inner, &mut state, method, path, content);
    }
    // The modelled house (system, modes, alarms, ...), `GET` only.
    if method == "GET"
        && let Some(answer) = state.house.as_ref().and_then(|h| h.get(path))
    {
        return answer;
    }
    match (method, path) {
        ("GET", "api/rooms") => {
            // The list leaves out the schedules.
            let list: Vec<Value> = state
                .rooms
                .iter()
                .map(|r| {
                    let mut r = r.clone();
                    r.as_object_mut().map(|o| o.remove("schedule"));
                    r
                })
                .collect();
            (200, Some(Value::Array(list)))
        }
        ("GET", "api/system/info") => (
            200,
            // The keys and types a real controller sends: `uptime` is text
            // (`d.hh:mm:ss`; this one is 1234 seconds) and there is a `systemTime` with an offset.
            Some(json!({
                "autoUpdateSoftware": true,
                "brandingType": "Danfoss",
                "limitPauseDuration": true,
                "name": "Fake home",
                "serialNo": "0000000000",
                "systemTime": "2026-11-04T12:00:00+01:00",
                "uptime": "0.00:20:34",
                "version": "4.2.1797",
            })),
        ),
        ("GET", p) if p.starts_with("api/rooms/") => {
            let id = p.trim_start_matches("api/rooms/");
            match state.rooms.iter().find(|r| id_is(r, id)) {
                Some(room) => (200, Some(room.clone())),
                None => not_found(),
            }
        }
        ("PATCH", p) if p.starts_with("api/rooms/") => {
            let id = p.trim_start_matches("api/rooms/");
            let Some(room) = state.rooms.iter_mut().find(|r| id_is(r, id)) else {
                return not_found();
            };
            let Some(Value::Object(patch)) = content else {
                return bad_request("JSON content does not conform to JSON Schema.");
            };
            if patch.get("id") != Some(&room["id"]) {
                return bad_request("JSON content does not conform to JSON Schema.");
            }
            // reference protocol.md: the controller's schema for this request has
            // `additionalProperties: false`: id, setpoint {temperature}, schedule.
            let only_known = patch
                .keys()
                .all(|k| matches!(k.as_str(), "id" | "setpoint" | "schedule"))
                && patch.get("setpoint").is_none_or(|s| {
                    s.as_object()
                        .is_some_and(|o| o.keys().all(|k| k == "temperature"))
                });
            if !only_known {
                return bad_request("JSON content does not conform to JSON Schema.");
            }
            if let Some(t) = patch.get("setpoint").and_then(|s| s.get("temperature")) {
                let (min, max) = (room["minSetpoint"].as_f64(), room["maxSetpoint"].as_f64());
                match (t.as_f64(), min, max) {
                    (Some(t), Some(min), Some(max)) if (min..=max).contains(&t) => {}
                    _ => return bad_request("JSON content does not conform to JSON Schema."),
                }
            }
            for (key, value) in patch {
                match (room.get_mut(&key), value) {
                    (Some(Value::Object(old)), Value::Object(new)) => old.extend(new),
                    (_, value) => room[key.as_str()] = value,
                }
            }
            (200, Some(Value::Null))
        }
        (m, _) => bad_request(&format!("Unsupported {m} {uri}")),
    }
}

/// A write to a fake with a house: check it on copies, then keep, ignore or delay them according
/// to the switches.
fn handle_write(
    inner: &Arc<Inner>,
    state: &mut super::State,
    method: &str,
    path: &str,
    content: Option<Value>,
) -> (u64, Option<Value>) {
    if state.switches.reject_next_writes > 0 {
        state.switches.reject_next_writes -= 1;
        return (
            400,
            Some(
                json!({"errorMessages": ["JSON content does not conform to JSON Schema.",
                "(the fake was told to refuse this write)"]}),
            ),
        );
    }
    let mut rooms = state.rooms.clone();
    let mut house = state.house.clone().expect("checked by the caller");
    let answer = writes::apply(&mut rooms, &mut house, method, path, content.clone());
    if answer.0 >= 400 {
        return answer;
    }
    if state.switches.ignore_next_writes > 0 {
        state.switches.ignore_next_writes -= 1;
    } else if let Some(delay) = state.switches.apply_writes_after {
        let (inner, method, path) = (inner.clone(), method.to_owned(), path.to_owned());
        tokio::spawn(async move {
            sleep(delay).await;
            let mut s = inner.lock();
            let mut rooms = s.rooms.clone();
            if let Some(mut house) = s.house.clone() {
                writes::apply(&mut rooms, &mut house, &method, &path, content);
                s.rooms = rooms;
                s.house = Some(house);
            }
        });
    } else {
        state.rooms = rooms;
        state.house = Some(house);
    }
    answer
}

/// Does this room have the id written as text in the uri?
fn id_is(room: &Value, id: &str) -> bool {
    room["id"].as_i64().is_some_and(|n| n.to_string() == id)
}
