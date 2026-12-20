//! Reading a wire record ([`wire_record`](crate::wire_record)) as a timeline a person can follow.
//!
//! This is what to read after a connection to a controller or the relay has failed. The
//! `show_record` example is a thin wrapper around [`decode`] and [`render`].
//!
//! What is decoded: everything that is not encrypted. That is the plain routing frames on a router
//! connection, and the TLS handshake up to the `ChangeCipherSpec` in each direction: record
//! headers, the handshake messages inside them (what we offered, what the other side chose, its
//! certificates with their SHA-256, the key exchange), and alerts, named. After the
//! `ChangeCipherSpec` a direction is only "encrypted record, N bytes".
//!
//! It copes with records split over several reads (the bytes of each direction of each connection
//! are put together before they are cut into records) and with garbage: what cannot be read is
//! printed in hex (and as text) and decoding goes on with whatever comes next.
//!
//! Alerts, errors and garbage are marked `!!` in the output and listed again in the summary at
//! the end.

use crate::proto::pb;
use crate::proto::routing;
use crate::tls::AlertDescription;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use x509_cert::Certificate;
use x509_cert::der::{Decode, Tag, Tagged};
use x509_cert::spki::SubjectPublicKeyInfoOwned;

// ----------------------------------------------------------------- helpers shared with the logs

/// The subject of a certificate (DER), as text.
pub fn certificate_subject(der: &[u8]) -> Option<String> {
    let cert = Certificate::from_der(der).ok()?;
    Some(cert.tbs_certificate().subject().to_string())
}

/// How a `SubjectPublicKeyInfo` (DER) names its curve: by an object identifier, or with all the
/// numbers spelled out.
pub fn curve_encoding(spki_der: &[u8]) -> &'static str {
    let params = SubjectPublicKeyInfoOwned::from_der(spki_der)
        .ok()
        .and_then(|s| s.algorithm.parameters)
        .map(|p| p.tag());
    match params {
        Some(Tag::ObjectIdentifier) => "described by name (object identifier)",
        Some(Tag::Sequence) => "described with explicit parameters (all the numbers spelled out)",
        _ => "described in an unexpected way",
    }
}

// ------------------------------------------------------------------------------------ the items

/// Which way the bytes went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dir {
    /// We sent them.
    Out,
    /// We received them.
    In,
}

impl Dir {
    fn word(self) -> &'static str {
        match self {
            Dir::Out => "out",
            Dir::In => "in",
        }
    }
}

/// What one line of the timeline is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// `connect`, `eof`, `shutdown`, `close`, `error` or `start` of a connection, or
    /// `shutdown-failed`: the operating system failed our closing of a connection after we had sent
    /// our closing alert (the peer got there first; harmless, so not [`Item::notable`]).
    Event(String),
    /// A read or a write of this many bytes.
    Chunk(usize),
    /// A TLS record header (the text says its type).
    Record,
    /// A handshake message inside a record, by name (`ClientHello`, `Certificate`, ...).
    Handshake(String),
    /// A `ChangeCipherSpec`: from here on this direction is encrypted.
    ChangeCipherSpec,
    /// An encrypted record (after the `ChangeCipherSpec`).
    Encrypted(usize),
    /// An alert: fatal or not, and its name.
    Alert { fatal: bool, name: String },
    /// A plain routing frame, by tag name (`Handshake`, `PleaseHold`, `GoAhead`, `RoutingError`).
    Routing(String),
    /// Bytes that could not be read, or a line of the file that could not be read.
    Garbage,
    /// Something else worth saying (an unexpected record type, bytes left over).
    Note,
}

/// One line of the timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// Seconds since the recording started.
    pub t: f64,
    pub conn: String,
    pub dir: Option<Dir>,
    pub kind: Kind,
    /// What it says; may have several lines.
    pub text: String,
}

impl Item {
    /// Should this stand out? Alerts, errors, garbage and unexpected leftovers do. What "unusual"
    /// means: something the person reading a failed connection should look at. A failed
    /// `shutdown` after our own closing alert is not that (see [`Kind::Event`]); a failed
    /// `shutdown` anywhere else, a read or write error, and every other alert are.
    pub fn notable(&self) -> bool {
        match &self.kind {
            Kind::Alert { .. } | Kind::Garbage => true,
            Kind::Event(e) => e == "error",
            Kind::Routing(name) => name == "RoutingError" || name == "unknown",
            Kind::Note => true,
            _ => false,
        }
    }
}

// ----------------------------------------------------------------------------- reading the bytes

struct Reader<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn new(d: &'a [u8]) -> Self {
        Self { d, p: 0 }
    }
    fn left(&self) -> usize {
        self.d.len() - self.p
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.left() < n {
            return None;
        }
        let s = &self.d[self.p..self.p + n];
        self.p += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }
    fn u24(&mut self) -> Option<usize> {
        self.take(3)
            .map(|b| usize::from(b[0]) << 16 | usize::from(b[1]) << 8 | usize::from(b[2]))
    }
    /// A block with a 1-byte length in front.
    fn block8(&mut self) -> Option<&'a [u8]> {
        let n = usize::from(self.u8()?);
        self.take(n)
    }
    /// A block with a 2-byte length in front.
    fn block16(&mut self) -> Option<&'a [u8]> {
        let n = usize::from(self.u16()?);
        self.take(n)
    }
}

fn version_name(v: u16) -> String {
    let name = match v {
        0x0300 => "SSL 3.0",
        0x0301 => "TLS 1.0",
        0x0302 => "TLS 1.1",
        0x0303 => "TLS 1.2",
        0x0304 => "TLS 1.3",
        _ => "unknown version",
    };
    format!("{name} (0x{v:04x})")
}

fn cipher_suite_name(v: u16) -> String {
    let name = match v {
        0xc02b => "ECDHE_ECDSA_AES_128_GCM_SHA256",
        0xc02c => "ECDHE_ECDSA_AES_256_GCM_SHA384",
        0xc02f => "ECDHE_RSA_AES_128_GCM_SHA256",
        0xc030 => "ECDHE_RSA_AES_256_GCM_SHA384",
        0xc009 => "ECDHE_ECDSA_AES_128_CBC_SHA",
        0xc00a => "ECDHE_ECDSA_AES_256_CBC_SHA",
        0xc013 => "ECDHE_RSA_AES_128_CBC_SHA",
        0xc014 => "ECDHE_RSA_AES_256_CBC_SHA",
        0xc023 => "ECDHE_ECDSA_AES_128_CBC_SHA256",
        0xc024 => "ECDHE_ECDSA_AES_256_CBC_SHA384",
        0xc027 => "ECDHE_RSA_AES_128_CBC_SHA256",
        0xc028 => "ECDHE_RSA_AES_256_CBC_SHA384",
        0x009c => "RSA_AES_128_GCM_SHA256",
        0x009d => "RSA_AES_256_GCM_SHA384",
        0x002f => "RSA_AES_128_CBC_SHA",
        0x0035 => "RSA_AES_256_CBC_SHA",
        0x003c => "RSA_AES_128_CBC_SHA256",
        0x003d => "RSA_AES_256_CBC_SHA256",
        0x000a => "RSA_3DES_EDE_CBC_SHA",
        0x00ff => "EMPTY_RENEGOTIATION_INFO_SCSV",
        0x5600 => "FALLBACK_SCSV",
        _ => return format!("0x{v:04x}"),
    };
    format!("{name}(0x{v:04x})")
}

fn extension_name(t: u16) -> String {
    let name = match t {
        0 => "server_name",
        5 => "status_request",
        10 => "supported_groups",
        11 => "ec_point_formats",
        13 => "signature_algorithms",
        15 => "heartbeat",
        16 => "alpn",
        18 => "signed_certificate_timestamp",
        21 => "padding",
        22 => "encrypt_then_mac",
        23 => "extended_master_secret",
        35 => "session_ticket",
        43 => "supported_versions",
        45 => "psk_key_exchange_modes",
        51 => "key_share",
        65281 => "renegotiation_info",
        _ => return format!("{t}"),
    };
    format!("{name}({t})")
}

fn group_name(g: u16) -> String {
    let name = match g {
        22 => "secp256k1",
        23 => "secp256r1",
        24 => "secp384r1",
        25 => "secp521r1",
        26 => "brainpoolP256r1",
        27 => "brainpoolP384r1",
        28 => "brainpoolP512r1",
        29 => {
            "x25519 (in this protocol also brainpoolP320r1, as the reference describes; firmware 4.2.1797 uses 23)"
        }
        30 => "x448",
        _ => return format!("{g}"),
    };
    format!("{name}[{g}]")
}

fn sig_alg_name(v: u16) -> String {
    let hash = match v >> 8 {
        1 => "md5",
        2 => "sha1",
        3 => "sha224",
        4 => "sha256",
        5 => "sha384",
        6 => "sha512",
        _ => "?",
    };
    let sig = match v & 0xff {
        1 => "rsa",
        2 => "dsa",
        3 => "ecdsa",
        _ => "?",
    };
    format!("{hash}+{sig}(0x{v:04x})")
}

fn u16_list(bytes: &[u8], name: impl Fn(u16) -> String) -> String {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| name(u16::from_be_bytes(*c)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn handshake_type_name(t: u8) -> String {
    match t {
        0 => "HelloRequest".into(),
        1 => "ClientHello".into(),
        2 => "ServerHello".into(),
        4 => "NewSessionTicket".into(),
        11 => "Certificate".into(),
        12 => "ServerKeyExchange".into(),
        13 => "CertificateRequest".into(),
        14 => "ServerHelloDone".into(),
        15 => "CertificateVerify".into(),
        16 => "ClientKeyExchange".into(),
        20 => "Finished".into(),
        22 => "CertificateStatus".into(),
        n => format!("handshake message type {n}"),
    }
}

fn short_hex(bytes: &[u8]) -> String {
    if bytes.len() <= 48 {
        hex::encode(bytes)
    } else {
        format!("{}... ({} bytes)", hex::encode(&bytes[..48]), bytes.len())
    }
}

fn extensions(r: &mut Reader<'_>) -> Option<String> {
    if r.left() == 0 {
        return Some("no extensions".into());
    }
    let block = r.block16()?;
    let mut e = Reader::new(block);
    let mut parts = Vec::new();
    while e.left() > 0 {
        let t = e.u16()?;
        let data = e.block16()?;
        let detail = match t {
            0 => {
                // server_name: list length, type, name
                let mut d = Reader::new(data);
                let host = d
                    .block16()
                    .and_then(|l| {
                        let mut l = Reader::new(l);
                        l.u8()?;
                        l.block16()
                    })
                    .map(|h| format!(" {:?}", String::from_utf8_lossy(h)));
                host.unwrap_or_default()
            }
            10 => Reader::new(data)
                .block16()
                .map(|g| format!(" [{}]", u16_list(g, group_name)))
                .unwrap_or_default(),
            11 => Reader::new(data)
                .block8()
                .map(|f| format!(" {:?}", f))
                .unwrap_or_default(),
            13 => Reader::new(data)
                .block16()
                .map(|g| format!(" [{}]", u16_list(g, sig_alg_name)))
                .unwrap_or_default(),
            _ if data.is_empty() => String::new(),
            _ => format!(" ({} bytes)", data.len()),
        };
        parts.push(format!("{}{detail}", extension_name(t)));
    }
    Some(format!(
        "{} extension(s): {}",
        parts.len(),
        parts.join("; ")
    ))
}

/// Take apart one handshake message body. `None` means it is too short or malformed.
fn decode_handshake(msg_type: u8, body: &[u8]) -> Option<String> {
    let mut r = Reader::new(body);
    match msg_type {
        1 => {
            let version = r.u16()?;
            r.take(32)?;
            let sid = r.block8()?;
            let suites = r.block16()?;
            let comp = r.block8()?;
            let mut text = format!(
                "client version {}, session id {} bytes\ncipher suites ({}): {}\ncompression methods: {:?}\n",
                version_name(version),
                sid.len(),
                suites.len() / 2,
                u16_list(suites, cipher_suite_name),
                comp
            );
            text.push_str(&extensions(&mut r)?);
            Some(text)
        }
        2 => {
            let version = r.u16()?;
            r.take(32)?;
            let sid = r.block8()?;
            let suite = r.u16()?;
            let comp = r.u8()?;
            let mut text = format!(
                "server version {}, session id {} bytes\nchosen cipher suite: {}\ncompression method: {comp}\n",
                version_name(version),
                sid.len(),
                cipher_suite_name(suite)
            );
            text.push_str(&extensions(&mut r)?);
            Some(text)
        }
        11 => {
            let total = r.u24()?;
            let mut list = Reader::new(r.take(total)?);
            let mut lines = vec![format!("certificate list of {total} bytes")];
            let mut i = 0;
            while list.left() > 0 {
                let n = list.u24()?;
                let der = list.take(n)?;
                i += 1;
                let subject = certificate_subject(der)
                    .map(|s| format!(", subject {s}"))
                    .unwrap_or_default();
                lines.push(format!(
                    "certificate {i}: {n} bytes, SHA-256 {}{subject}",
                    hex::encode(Sha256::digest(der))
                ));
            }
            if i == 0 {
                lines.push("(no certificate: an empty list)".into());
            }
            Some(lines.join("\n"))
        }
        12 => {
            let curve_type = r.u8()?;
            if curve_type != 3 {
                return Some(format!(
                    "curve type {curve_type} (not named_curve), {} bytes: {}",
                    body.len() - 1,
                    short_hex(&body[1..])
                ));
            }
            let group = r.u16()?;
            let point = r.block8()?;
            let sig_alg = r.u16()?;
            let sig = r.block16()?;
            Some(format!(
                "curve type named_curve(3), group {}, public point {} bytes (first 4: {}, last 4: {})\nsignature algorithm {}, signature {} bytes",
                group_name(group),
                point.len(),
                hex::encode(&point[..point.len().min(4)]),
                hex::encode(&point[point.len().saturating_sub(4)..]),
                sig_alg_name(sig_alg),
                sig.len()
            ))
        }
        13 => {
            let types = r.block8()?;
            let algs = r.block16()?;
            let cas = r.block16()?;
            Some(format!(
                "certificate types {:?}, signature algorithms [{}], {} bytes of acceptable CA names",
                types,
                u16_list(algs, sig_alg_name),
                cas.len()
            ))
        }
        14 => Some(String::new()),
        15 => {
            let alg = r.u16()?;
            let sig = r.block16()?;
            Some(format!(
                "signature algorithm {}, signature {} bytes",
                sig_alg_name(alg),
                sig.len()
            ))
        }
        16 => {
            let point = r.block8()?;
            Some(format!(
                "public point {} bytes (first 4: {}, last 4: {})",
                point.len(),
                hex::encode(&point[..point.len().min(4)]),
                hex::encode(&point[point.len().saturating_sub(4)..])
            ))
        }
        0 => Some(String::new()),
        _ => Some(format!("{} bytes", body.len())),
    }
}

// ---------------------------------------------------------------------------- the decoder state

/// What is known about one direction of one connection.
#[derive(Default)]
struct Half {
    buf: Vec<u8>,
    /// Handshake message bytes collected across records.
    handshake: Vec<u8>,
    /// Routing frames may still come (router connections, until the first TLS record).
    routing_phase: bool,
    /// A `ChangeCipherSpec` went by: the rest is encrypted.
    encrypted: bool,
    /// The names of the handshake messages seen, for the summary.
    messages: Vec<String>,
    /// An alert record (a plain one, or an encrypted one: only its record type 21 shows) went by.
    /// On our side that is the `close_notify` of an orderly close.
    alert_seen: bool,
}

#[derive(Default)]
struct ConnState {
    out: Half,
    inn: Half,
}

fn looks_like_tls(buf: &[u8]) -> bool {
    matches!(buf.first(), Some(0x14..=0x18)) && buf.get(1).is_none_or(|v| *v == 3)
}

fn ascii(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| {
            if b.is_ascii_graphic() || *b == b' ' {
                *b as char
            } else {
                '.'
            }
        })
        .collect()
}

fn garbage_text(why: &str, bytes: &[u8]) -> String {
    let shown = &bytes[..bytes.len().min(64)];
    format!(
        "{why}: {} bytes skipped\n  hex:  {}{}\n  text: {}",
        bytes.len(),
        hex::encode(shown),
        if bytes.len() > shown.len() { "..." } else { "" },
        ascii(shown)
    )
}

struct Decoder {
    items: Vec<Item>,
    conns: BTreeMap<String, ConnState>,
}

impl Decoder {
    fn push(&mut self, t: f64, conn: &str, dir: Option<Dir>, kind: Kind, text: String) {
        self.items.push(Item {
            t,
            conn: conn.to_owned(),
            dir,
            kind,
            text,
        });
    }

    fn chunk(&mut self, t: f64, conn: &str, dir: Dir, bytes: &[u8]) {
        self.push(t, conn, Some(dir), Kind::Chunk(bytes.len()), String::new());
        let state = self.conns.entry(conn.to_owned()).or_insert_with(|| {
            let routing = conn.starts_with("router");
            ConnState {
                out: Half {
                    routing_phase: routing,
                    ..Half::default()
                },
                inn: Half {
                    routing_phase: routing,
                    ..Half::default()
                },
            }
        });
        let mut half = std::mem::take(match dir {
            Dir::Out => &mut state.out,
            Dir::In => &mut state.inn,
        });
        let continued = !half.buf.is_empty();
        half.buf.extend_from_slice(bytes);
        self.parse(t, conn, dir, &mut half, continued);
        let state = self.conns.get_mut(conn).expect("inserted above");
        match dir {
            Dir::Out => state.out = half,
            Dir::In => state.inn = half,
        }
    }

    /// Cut as many whole units as possible out of the buffer.
    fn parse(&mut self, t: f64, conn: &str, dir: Dir, half: &mut Half, mut continued: bool) {
        let note = |continued: &mut bool| {
            if std::mem::take(continued) {
                " (the rest arrived in this read)"
            } else {
                ""
            }
        };
        loop {
            if half.buf.is_empty() {
                return;
            }
            // Plain routing frame?
            if half.routing_phase && !looks_like_tls(&half.buf) {
                if half.buf.len() < 2 {
                    return;
                }
                let len = usize::from(u16::from_be_bytes([half.buf[0], half.buf[1]]));
                if len == 0 || len > 2048 {
                    let bytes = std::mem::take(&mut half.buf);
                    self.push(
                        t,
                        conn,
                        Some(dir),
                        Kind::Garbage,
                        garbage_text("not a routing frame and not TLS", &bytes),
                    );
                    continued = false;
                    continue;
                }
                if half.buf.len() < 2 + len {
                    return;
                }
                let frame: Vec<u8> = half.buf.drain(..2 + len).collect();
                let (tag, payload) = (frame[2], &frame[3..]);
                let name = routing::tag_name(tag);
                let detail = describe_routing(tag, payload);
                let suffix = note(&mut continued);
                self.push(
                    t,
                    conn,
                    Some(dir),
                    Kind::Routing(name.to_owned()),
                    format!(
                        "routing frame{suffix}: tag {tag} ({name}), payload {} bytes{detail}",
                        payload.len()
                    ),
                );
                half.messages.push(name.to_owned());
                continue;
            }
            // A TLS record.
            if half.buf.len() >= 5 {
                let (ct, major) = (half.buf[0], half.buf[1]);
                let len = usize::from(u16::from_be_bytes([half.buf[3], half.buf[4]]));
                if !(0x14..=0x18).contains(&ct) || major != 3 || len > 16384 + 2048 {
                    let bytes = std::mem::take(&mut half.buf);
                    self.push(
                        t,
                        conn,
                        Some(dir),
                        Kind::Garbage,
                        garbage_text("not a TLS record", &bytes),
                    );
                    continued = false;
                    continue;
                }
                if half.buf.len() < 5 + len {
                    return;
                }
            } else {
                if !looks_like_tls(&half.buf) {
                    let bytes = std::mem::take(&mut half.buf);
                    self.push(
                        t,
                        conn,
                        Some(dir),
                        Kind::Garbage,
                        garbage_text("not a TLS record", &bytes),
                    );
                    continued = false;
                    continue;
                }
                return;
            }
            let len = usize::from(u16::from_be_bytes([half.buf[3], half.buf[4]]));
            let record: Vec<u8> = half.buf.drain(..5 + len).collect();
            let (ct, version, body) = (
                record[0],
                u16::from_be_bytes([record[1], record[2]]),
                &record[5..],
            );
            half.routing_phase = false;
            let suffix = note(&mut continued);
            if ct == 21 {
                half.alert_seen = true;
            }
            if half.encrypted {
                self.push(
                    t,
                    conn,
                    Some(dir),
                    Kind::Encrypted(body.len()),
                    format!(
                        "encrypted record, {} bytes (record type {ct}){suffix}",
                        body.len()
                    ),
                );
                continue;
            }
            let type_name = match ct {
                20 => "change_cipher_spec",
                21 => "alert",
                22 => "handshake",
                23 => "application_data",
                _ => "heartbeat",
            };
            self.push(
                t,
                conn,
                Some(dir),
                Kind::Record,
                format!(
                    "TLS record: {type_name} ({ct}), {}, length {}{suffix}",
                    version_name(version),
                    body.len()
                ),
            );
            match ct {
                20 => {
                    half.encrypted = true;
                    self.push(
                        t,
                        conn,
                        Some(dir),
                        Kind::ChangeCipherSpec,
                        if body == [1] {
                            "ChangeCipherSpec: everything after this, in this direction, is encrypted".into()
                        } else {
                            format!("ChangeCipherSpec with an unexpected body: {}", short_hex(body))
                        },
                    );
                }
                21 => {
                    if body.len() == 2 {
                        let fatal = body[0] == 2;
                        let level = match body[0] {
                            1 => "warning".to_owned(),
                            2 => "fatal".to_owned(),
                            n => format!("unknown level {n}"),
                        };
                        let name = AlertDescription(body[1]).name();
                        self.push(
                            t,
                            conn,
                            Some(dir),
                            Kind::Alert {
                                fatal,
                                name: name.to_owned(),
                            },
                            format!("ALERT {} ({level}), {name} ({})", dir.word(), body[1]),
                        );
                        half.messages.push(format!("alert {name}"));
                    } else {
                        self.push(
                            t,
                            conn,
                            Some(dir),
                            Kind::Garbage,
                            garbage_text("an alert record that is not 2 bytes long", body),
                        );
                    }
                }
                22 => {
                    half.handshake.extend_from_slice(body);
                    self.handshake_messages(t, conn, dir, half);
                }
                23 => self.push(
                    t,
                    conn,
                    Some(dir),
                    Kind::Note,
                    format!(
                        "application data before the handshake finished: {} bytes (unexpected)",
                        body.len()
                    ),
                ),
                _ => self.push(
                    t,
                    conn,
                    Some(dir),
                    Kind::Note,
                    format!("a heartbeat record of {} bytes (not expected)", body.len()),
                ),
            }
        }
    }

    fn handshake_messages(&mut self, t: f64, conn: &str, dir: Dir, half: &mut Half) {
        while half.handshake.len() >= 4 {
            let h = &half.handshake;
            let len = usize::from(h[1]) << 16 | usize::from(h[2]) << 8 | usize::from(h[3]);
            if h.len() < 4 + len {
                return;
            }
            let msg: Vec<u8> = half.handshake.drain(..4 + len).collect();
            let name = handshake_type_name(msg[0]);
            let detail = match decode_handshake(msg[0], &msg[4..]) {
                Some(d) => d,
                None => format!(
                    "(cannot be read: too short or malformed) {}",
                    short_hex(&msg[4..])
                ),
            };
            half.messages.push(name.clone());
            let text = if detail.is_empty() {
                format!("{name} ({len} bytes)")
            } else {
                format!("{name} ({len} bytes)\n{detail}")
            };
            self.push(t, conn, Some(dir), Kind::Handshake(name), text);
        }
    }
}

fn describe_routing(tag: u8, payload: &[u8]) -> String {
    let Ok(m) = pb::Message::parse(payload) else {
        return format!(" (fields unreadable: {})", short_hex(payload));
    };
    match tag {
        routing::RMT_HANDSHAKE => format!(
            ": magic {}, version {:?}.{:?}, routing token {} bytes, protocol {:?}",
            m.int(1).map_or("?".to_owned(), |v| format!("0x{v:08x}")),
            m.int(2),
            m.int(3),
            m.bytes(4).map_or(0, <[u8]>::len),
            m.text(5).unwrap_or_default()
        ),
        routing::RMT_GO_AHEAD => format!(": protocol {:?}", m.text(1).unwrap_or_default()),
        routing::RMT_ROUTING_ERROR => {
            let code = m.int(1);
            format!(": code {code:?} ({})", routing::error_name(code))
        }
        _ => String::new(),
    }
}

// -------------------------------------------------------------------------------- the entry points

/// Decode the text of a record file (JSON lines) into a timeline.
pub fn decode(text: &str) -> Vec<Item> {
    let mut d = Decoder {
        items: Vec::new(),
        conns: BTreeMap::new(),
    };
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let bad = |d: &mut Decoder, why: &str| {
            d.push(
                0.0,
                "file",
                None,
                Kind::Garbage,
                format!(
                    "line {}: {why}: {}",
                    n + 1,
                    ascii(&line.as_bytes()[..line.len().min(80)])
                ),
            );
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            bad(&mut d, "not valid JSON");
            continue;
        };
        let t = v.get("t").and_then(|t| t.as_f64()).unwrap_or(0.0);
        let conn = v.get("conn").and_then(|c| c.as_str()).unwrap_or("?");
        let peer = v.get("peer").and_then(|c| c.as_str()).unwrap_or("");
        if let Some(event) = v.get("event").and_then(|e| e.as_str()) {
            let detail = v.get("detail").and_then(|e| e.as_str()).unwrap_or("");
            let text = match (event, detail.is_empty()) {
                ("connect", _) => format!("connected to {peer}"),
                (e, true) if peer.is_empty() => e.to_owned(),
                (e, false) if peer.is_empty() => format!("{e}: {detail}"),
                (e, true) => format!("{e} ({peer})"),
                (e, false) => format!("{e}: {detail} ({peer})"),
            };
            // Our own close: the peer may already have closed (or reset) the connection after our
            // `close_notify`, and then the operating system reports the `shutdown` as failed
            // (on Windows "connection forcibly closed", os error 10054). Nothing is wrong: the
            // conversation was over. It is not an "error" in the timeline's sense.
            let after_our_goodbye = event == "error"
                && detail.starts_with("shutdown:")
                && d.conns.get(conn).is_some_and(|c| c.out.alert_seen);
            let (event, text) = if after_our_goodbye {
                (
                    "shutdown-failed",
                    format!("{text} (harmless: we had already said goodbye)"),
                )
            } else {
                (event, text)
            };
            d.push(t, conn, None, Kind::Event(event.to_owned()), text);
            continue;
        }
        let dir = match v.get("dir").and_then(|e| e.as_str()) {
            Some("out") => Dir::Out,
            Some("in") => Dir::In,
            _ => {
                bad(&mut d, "no direction and no event");
                continue;
            }
        };
        let Some(bytes) = v
            .get("hex")
            .and_then(|h| h.as_str())
            .and_then(|h| hex::decode(h).ok())
        else {
            bad(&mut d, "the hex is not valid");
            continue;
        };
        d.chunk(t, conn, dir, &bytes);
    }
    // What was left over at the end: a record that never completed.
    let last_t = d.items.last().map_or(0.0, |i| i.t);
    let leftovers: Vec<(String, Dir, Vec<u8>)> = d
        .conns
        .iter()
        .flat_map(|(c, s)| {
            [(Dir::Out, &s.out), (Dir::In, &s.inn)]
                .into_iter()
                .filter(|(_, h)| !h.buf.is_empty() || !h.handshake.is_empty())
                .map(|(dir, h)| {
                    (
                        c.clone(),
                        dir,
                        [h.buf.clone(), h.handshake.clone()].concat(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect();
    for (conn, dir, bytes) in leftovers {
        d.push(
            last_t,
            &conn,
            Some(dir),
            Kind::Note,
            garbage_text(
                "the record ends in the middle of a message (the connection was cut, or the rest was not recorded)",
                &bytes,
            ),
        );
    }
    d.items
}

/// The timeline as text, with a summary of what stands out.
pub fn render(items: &[Item]) -> String {
    let mut out = String::new();
    for item in items {
        let mark = if item.notable() { "!!" } else { "  " };
        let dir = match item.dir {
            Some(Dir::Out) => "out",
            Some(Dir::In) => " in",
            None => " --",
        };
        let indent = match item.kind {
            Kind::Chunk(_) | Kind::Event(_) => 0,
            Kind::Garbage if item.dir.is_none() => 0,
            Kind::Record | Kind::Routing(_) | Kind::Encrypted(_) | Kind::Note => 2,
            Kind::Garbage | Kind::Alert { .. } | Kind::ChangeCipherSpec | Kind::Handshake(_) => 4,
        };
        let head = match &item.kind {
            Kind::Chunk(n) => format!("{n} bytes"),
            _ => String::new(),
        };
        let prefix = format!("{mark} {:>9.3}s {:<10} {dir} ", item.t, item.conn);
        let pad = " ".repeat(prefix.len() + indent);
        let text = if head.is_empty() { &item.text } else { &head };
        let mut lines = text.lines();
        let _ = writeln!(
            out,
            "{prefix}{}{}",
            " ".repeat(indent),
            lines.next().unwrap_or("")
        );
        for l in lines {
            let _ = writeln!(out, "{pad}  {l}");
        }
    }
    out.push_str(&summary(items));
    out
}

/// What stands out, and how far each connection got.
pub fn summary(items: &[Item]) -> String {
    let mut out = String::from("\n=== summary ===\n");
    let mut conns: BTreeMap<&str, Vec<&Item>> = BTreeMap::new();
    for i in items {
        conns.entry(i.conn.as_str()).or_default().push(i);
    }
    for (conn, list) in &conns {
        if list.iter().all(|i| i.dir.is_none()) {
            continue; // only events (the recorder's own "start"), no bytes
        }
        let names = |dir: Dir| -> Vec<String> {
            list.iter()
                .filter(|i| i.dir == Some(dir))
                .filter_map(|i| match &i.kind {
                    Kind::Handshake(n) | Kind::Routing(n) => Some(n.clone()),
                    Kind::Alert { name, .. } => Some(format!("ALERT {name}")),
                    Kind::ChangeCipherSpec => Some("ChangeCipherSpec".to_owned()),
                    _ => None,
                })
                .collect()
        };
        let encrypted = |dir: Dir| {
            list.iter()
                .filter(|i| i.dir == Some(dir) && matches!(i.kind, Kind::Encrypted(_)))
                .count()
        };
        let _ = writeln!(
            out,
            "{conn}: sent [{}], received [{}]; encrypted records sent {}, received {}",
            names(Dir::Out).join(", "),
            names(Dir::In).join(", "),
            encrypted(Dir::Out),
            encrypted(Dir::In)
        );
    }
    let notable: Vec<&Item> = items.iter().filter(|i| i.notable()).collect();
    if notable.is_empty() {
        out.push_str("nothing unusual: no alerts, errors or unreadable bytes.\n");
    } else {
        let _ = writeln!(out, "!! {} thing(s) to look at:", notable.len());
        for i in notable {
            let first = i.text.lines().next().unwrap_or("");
            let dir = i.dir.map_or("", Dir::word);
            let _ = writeln!(out, "!!   {:.3}s {} {dir}: {first}", i.t, i.conn);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(conn: &str, dir: &str, bytes: &[u8]) -> String {
        format!(
            r#"{{"t":0.001,"conn":"{conn}","peer":"p","dir":"{dir}","hex":"{}"}}"#,
            hex::encode(bytes)
        )
    }

    #[test]
    fn a_record_split_over_two_reads_is_put_together() {
        // An alert record (fatal, handshake_failure) in two pieces.
        let record = [0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x28];
        let text = [
            line("control", "in", &record[..3]),
            line("control", "in", &record[3..]),
        ]
        .join("\n");
        let items = decode(&text);
        assert!(items.iter().any(|i| matches!(
            &i.kind,
            Kind::Alert { fatal: true, name } if name == "handshake_failure"
        )));
        assert!(render(&items).contains("handshake_failure"));
    }

    #[test]
    fn garbage_is_shown_and_decoding_goes_on() {
        let alert = [0x15, 0x03, 0x03, 0x00, 0x02, 0x01, 0x00];
        let text = [
            line("control", "in", b"HTTP/1.1 400 Bad Request\r\n\r\n"),
            line("control", "in", &alert),
            "this is not json".to_owned(),
        ]
        .join("\n");
        let items = decode(&text);
        let kinds: Vec<_> = items.iter().filter(|i| i.notable()).collect();
        assert!(kinds.iter().any(|i| i.text.contains("HTTP/1.1")));
        assert!(items.iter().any(
            |i| matches!(&i.kind, Kind::Alert { fatal: false, name } if name == "close_notify")
        ));
        assert!(kinds.iter().any(|i| i.text.contains("not valid JSON")));
    }

    #[test]
    fn what_follows_a_change_cipher_spec_is_only_counted() {
        let ccs = [0x14, 0x03, 0x03, 0x00, 0x01, 0x01];
        let enc = [0x16, 0x03, 0x03, 0x00, 0x04, 1, 2, 3, 4];
        let text = [line("control", "out", &ccs), line("control", "out", &enc)].join("\n");
        let items = decode(&text);
        assert!(items.iter().any(|i| i.kind == Kind::ChangeCipherSpec));
        assert!(items.iter().any(|i| i.kind == Kind::Encrypted(4)));
    }

    fn event(conn: &str, event: &str, detail: &str) -> String {
        format!(r#"{{"t":0.002,"conn":"{conn}","peer":"p","event":"{event}","detail":"{detail}"}}"#)
    }

    #[test]
    fn a_failed_shutdown_after_our_goodbye_is_harmless_but_elsewhere_it_is_not() {
        // Our closing alert (an encrypted record of type 21), then the OS says the shutdown
        // failed because the peer had reset the connection.
        let goodbye = [0x15, 0x03, 0x03, 0x00, 0x02, 0xaa, 0xbb];
        let ccs = [0x14, 0x03, 0x03, 0x00, 0x01, 0x01];
        let reset = "shutdown: An existing connection was forcibly closed (os error 10054)";
        let text = [
            line("control", "out", &ccs),
            line("control", "out", &goodbye),
            event("control", "error", reset),
        ]
        .join("\n");
        let items = decode(&text);
        let failed = items
            .iter()
            .find(|i| matches!(&i.kind, Kind::Event(e) if e == "shutdown-failed"))
            .expect("recognised");
        assert!(!failed.notable());
        assert!(failed.text.contains("harmless"));
        assert!(
            !items
                .iter()
                .any(|i| matches!(&i.kind, Kind::Event(e) if e == "error"))
        );

        // The same error with no goodbye before it, and a read error after one, stay unusual.
        let alone = [event("control", "error", reset)].join("\n");
        assert!(decode(&alone).iter().any(Item::notable));
        let read_error = [
            line("control", "out", &ccs),
            line("control", "out", &[0x15, 0x03, 0x03, 0x00, 0x02, 1, 2]),
            event("control", "error", "read: reset"),
        ]
        .join("\n");
        assert!(decode(&read_error).iter().any(Item::notable));
    }

    #[test]
    fn a_truncated_record_is_reported_at_the_end() {
        let text = line("control", "in", &[0x16, 0x03, 0x03, 0x01, 0x00, 1, 2]);
        let items = decode(&text);
        assert!(
            items
                .iter()
                .any(|i| i.kind == Kind::Note && i.text.contains("middle of a message"))
        );
    }
}
