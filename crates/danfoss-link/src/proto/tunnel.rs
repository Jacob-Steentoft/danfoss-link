//! The application protocol inside the tunnel: the controller's REST interface wrapped in JSON
//! (`cc_json`). Translated from `_exchange` and `_read_tunnel_message` of `client.py` (lines
//! 398-443) and spec sections 4.2 to 4.4.
//!
//! A request is `{"id":N,"data":{"type":"JsonWebRequest","data":{"uri":..,"method":..,
//! "headers":["Accept: application/json; charset=utf-8"],"port":8000,"content":..}}}`, a response
//! `{"id":N,"cc_time":..,"data":{"type":"JsonWebResponse","data":{"status":200,..,"content":..}}}`.
//! Each is one frame `[u16 length][JSON]` (see [`frame`]).
//!
//! **The controller's broken JSON.** When the real response body is empty, the controller splices
//! nothing in and the JSON becomes `..."content":}}`. The Danfoss app repairs this with
//! `str.replace("\"content\":}}", "\"content\":{}}}")` (spec 4.4). The Python integration does not
//! (it would take the error for a dead tunnel). We do: [`parse_message`] first tries the text as
//! it is, and only if that is not valid JSON applies the app's repair and tries again.

use super::{ProtoError, frame};
use serde::Serialize;
use serde_json::Value;
use std::borrow::Cow;

/// `CC_HTTP_PORT` (client.py:52): the controller's internal REST server.
pub const CC_HTTP_PORT: u16 = 8000;
/// The only header the Python sends (client.py:410).
pub const ACCEPT_HEADER: &str = "Accept: application/json; charset=utf-8";

/// The next request id: `self._next_id % 0x7FFFFFFF + 1` (client.py:140), so 1, 2, ... and back
/// to 1 after 0x7FFFFFFF.
pub fn next_id(previous: u64) -> u64 {
    previous % 0x7FFF_FFFF + 1
}

#[derive(Serialize)]
struct Inner<'a> {
    uri: &'a str,
    method: &'a str,
    headers: [&'static str; 1],
    port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a Value>,
}

#[derive(Serialize)]
struct Outer<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    data: Inner<'a>,
}

#[derive(Serialize)]
struct Envelope<'a> {
    id: u64,
    data: Outer<'a>,
}

/// The JSON of a request, without the length prefix. The keys come in the order the Python
/// writes them (`id`, `data.type`, `data.data.uri`, `method`, `headers`, `port`, `content`), with
/// no spaces. `content` is left out when there is none.
pub fn request_json(
    id: u64,
    method: &str,
    uri: &str,
    content: Option<&Value>,
) -> Result<Vec<u8>, ProtoError> {
    let envelope = Envelope {
        id,
        data: Outer {
            kind: "JsonWebRequest",
            data: Inner {
                uri,
                method,
                headers: [ACCEPT_HEADER],
                port: CC_HTTP_PORT,
                content,
            },
        },
    };
    serde_json::to_vec(&envelope)
        .map_err(|e| ProtoError::new(format!("cannot encode the request: {e}")))
}

/// A whole request frame: length prefix and JSON. Fails if it is over 65535 bytes ("Request too
/// large" in the Python).
pub fn encode_request(
    id: u64,
    method: &str,
    uri: &str,
    content: Option<&Value>,
) -> Result<Vec<u8>, ProtoError> {
    frame::encode_plain(&request_json(id, method, uri, content)?)
        .map_err(|_| ProtoError::new("the request is too large for one frame (over 65535 bytes)"))
}

/// The app's repair of an empty `content` (spec 4.4): `"content":}}` becomes `"content":{}}}`.
/// Every occurrence is replaced, like `str.replace`.
pub fn repair_empty_content(raw: &[u8]) -> Cow<'_, [u8]> {
    const BROKEN: &[u8] = b"\"content\":}}";
    const FIXED: &[u8] = b"\"content\":{}}}";
    if !raw.windows(BROKEN.len()).any(|w| w == BROKEN) {
        return Cow::Borrowed(raw);
    }
    let mut out = Vec::with_capacity(raw.len() + 4);
    let mut i = 0;
    while i < raw.len() {
        if raw[i..].starts_with(BROKEN) {
            out.extend_from_slice(FIXED);
            i += BROKEN.len();
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    Cow::Owned(out)
}

/// A message from the controller, taken apart.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// `id`, to match a response to its request. Absent in unsolicited messages.
    pub id: Option<u64>,
    /// `data.type`; a response has `JsonWebResponse`.
    pub kind: Option<String>,
    /// `data.data.status`: the HTTP status the controller got from its own REST server.
    pub status: Option<i64>,
    /// `data.data.content`: the response body as JSON (`None` if there was no such field).
    pub content: Option<Value>,
    /// The message exactly as it arrived (without the length prefix), before any repair.
    pub raw: Vec<u8>,
    /// Was the text not valid JSON until the app's repair of an empty `content` was applied?
    pub repaired: bool,
}

/// Read one message's JSON (without the length prefix). It must be a JSON object. An empty
/// `content` is repaired as described in the module docs.
pub fn parse_message(raw: &[u8]) -> Result<Message, ProtoError> {
    let mut repaired = false;
    let value: Value = match serde_json::from_slice(raw) {
        Ok(v) => v,
        Err(first) => {
            repaired = true;
            serde_json::from_slice(&repair_empty_content(raw)).map_err(|_| {
                ProtoError::new(format!(
                    "the controller sent text that is not JSON: {first}"
                ))
            })?
        }
    };
    let Value::Object(top) = value else {
        return Err(ProtoError::new(
            "the controller's message is not a JSON object",
        ));
    };
    let data = top.get("data").and_then(Value::as_object);
    let response = data.and_then(|d| d.get("data")).and_then(Value::as_object);
    Ok(Message {
        id: top.get("id").and_then(Value::as_u64),
        kind: data
            .and_then(|d| d.get("type"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        status: response
            .and_then(|r| r.get("status"))
            .and_then(Value::as_i64),
        content: response.and_then(|r| r.get("content")).cloned(),
        raw: raw.to_vec(),
        repaired,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn id_counter() {
        assert_eq!(next_id(0), 1);
        assert_eq!(next_id(1), 2);
        assert_eq!(next_id(0x7FFF_FFFE), 0x7FFF_FFFF);
        assert_eq!(next_id(0x7FFF_FFFF), 1);
    }

    #[test]
    fn get_request_bytes() {
        // client.py:405-418 for GET /api/rooms with id 1: json.dumps(..., separators=(",", ":")).
        let want = r#"{"id":1,"data":{"type":"JsonWebRequest","data":{"uri":"/api/rooms","method":"GET","headers":["Accept: application/json; charset=utf-8"],"port":8000}}}"#;
        assert_eq!(
            request_json(1, "GET", "/api/rooms", None).unwrap(),
            want.as_bytes()
        );
        let framed = encode_request(1, "GET", "/api/rooms", None).unwrap();
        assert_eq!(&framed[..2], (want.len() as u16).to_be_bytes());
        assert_eq!(&framed[2..], want.as_bytes());
    }

    #[test]
    fn patch_request_bytes() {
        // coordinator.py:306-308: {"id": room_id, "setpoint": {"temperature": 21.5}}, id 2.
        let body = json!({"id": 3, "setpoint": {"temperature": 21.5}});
        let want = r#"{"id":2,"data":{"type":"JsonWebRequest","data":{"uri":"/api/rooms/3","method":"PATCH","headers":["Accept: application/json; charset=utf-8"],"port":8000,"content":{"id":3,"setpoint":{"temperature":21.5}}}}}"#;
        assert_eq!(
            request_json(2, "PATCH", "/api/rooms/3", Some(&body)).unwrap(),
            want.as_bytes()
        );
    }

    #[test]
    fn too_large_request() {
        let big = json!({"x": "a".repeat(70000)});
        assert!(encode_request(1, "PUT", "/x", Some(&big)).is_err());
    }

    #[test]
    fn response_is_read() {
        let raw = br#"{"id":7,"cc_time":23,"data":{"type":"JsonWebResponse","data":{"headers":[],"status":200,"statusDescription":"OK","content":[{"id":0}]}}}"#;
        let m = parse_message(raw).unwrap();
        assert_eq!(m.id, Some(7));
        assert_eq!(m.kind.as_deref(), Some("JsonWebResponse"));
        assert_eq!(m.status, Some(200));
        assert_eq!(m.content, Some(json!([{"id": 0}])));
    }

    #[test]
    fn empty_content_is_repaired() {
        // Spec 4.4: an empty body gives invalid JSON.
        let raw = br#"{"id":7,"data":{"type":"JsonWebResponse","data":{"headers":[],"status":200,"content":}}}"#;
        assert!(serde_json::from_slice::<Value>(raw).is_err());
        assert_eq!(
            repair_empty_content(raw).as_ref(),
            br#"{"id":7,"data":{"type":"JsonWebResponse","data":{"headers":[],"status":200,"content":{}}}}"#
        );
        // The shape in the spec has the content last, so that "content":}} appears as written.
        let raw = br#"{"id":8,"data":{"type":"JsonWebResponse","data":{"status":200,"content":}}}"#;
        let m = parse_message(raw).unwrap();
        assert_eq!(m.id, Some(8));
        assert_eq!(m.status, Some(200));
        assert_eq!(m.content, Some(json!({})));
        // Valid JSON is left alone (nothing to repair), even if the text looks similar inside a string.
        assert!(matches!(repair_empty_content(b"{}"), Cow::Borrowed(_)));
        let tricky = br#"{"id":1,"data":{"type":"JsonWebResponse","data":{"status":200,"content":"\"content\":}}"}}}"#;
        assert_eq!(
            parse_message(tricky).unwrap().content,
            Some(json!("\"content\":}}"))
        );
    }

    #[test]
    fn other_messages() {
        // The 503 the controller sends when it is busy (spec 4.4): no content at all.
        let raw = br#"{"id":4,"data":{"type":"JsonWebResponse","data":{"status":503,"statusDescription":"Service Unavailable (from cc_json)"}}}"#;
        let m = parse_message(raw).unwrap();
        assert_eq!((m.status, m.content), (Some(503), None));
        // An unsolicited message has no id or another type.
        let m = parse_message(br#"{"data":{"type":"Event","data":{}}}"#).unwrap();
        assert_eq!((m.id, m.kind.as_deref()), (None, Some("Event")));
        assert!(parse_message(b"[1]").is_err());
        assert!(parse_message(b"not json").is_err());
        assert!(parse_message(b"").is_err());
    }
}
