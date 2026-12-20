//! The ClientHello for each profile, and the reading of the ServerHello.
//!
//! The bytes of the two ClientHellos are translated from `_client_hello` and the constants above
//! it in `custom_components/danfoss_link/api/tls.py` of the reference integration. The device
//! only accepts a hello shaped like the one the Danfoss app sends (the Python's own comment:
//! "the CC rejects other shapes with a handshake_failure alert"), so nothing here is tidied up.
//! The tests pin every byte.

use super::{
    Profile,
    crypto::CipherSuite,
    error::{AlertDescription, TlsError},
    wire::{Reader, handshake_message, put_u8, put_u16, put_vec8, put_vec16},
};

pub(crate) const HS_CLIENT_HELLO: u8 = 1;
pub(crate) const HS_SERVER_HELLO: u8 = 2;

pub(crate) const EXT_SERVER_NAME: u16 = 0x0000;
pub(crate) const EXT_SUPPORTED_GROUPS: u16 = 0x000A;
pub(crate) const EXT_EC_POINT_FORMATS: u16 = 0x000B;
pub(crate) const EXT_SIGNATURE_ALGORITHMS: u16 = 0x000D;
pub(crate) const EXT_HEARTBEAT: u16 = 0x000F;
pub(crate) const EXT_PADDING: u16 = 0x0015;
pub(crate) const EXT_EXTENDED_MASTER_SECRET: u16 = 0x0017;
pub(crate) const EXT_SIGNATURE_ALGORITHMS_CERT: u16 = 0x0032;
pub(crate) const EXT_RENEGOTIATION_INFO: u16 = 0xFF01;

/// tls.py `_APP_CIPHERS`: the app's (LibreSSL's) full offer, in its order, ending with the
/// signalling value 0x00FF (TLS_EMPTY_RENEGOTIATION_INFO_SCSV).
const APP_CIPHERS: [u16; 65] = [
    0xC030, 0xC02C, 0xC028, 0xC024, 0xC014, 0xC00A, 0x00A5, 0x00A3, 0x00A1, 0x009F, 0x006B, 0x006A,
    0x0069, 0x0068, 0x0039, 0x0038, 0x0037, 0x0036, 0xC032, 0xC02E, 0xC02A, 0xC026, 0xC00F, 0xC005,
    0x009D, 0x003D, 0x0035, 0xC02F, 0xC02B, 0xC027, 0xC023, 0xC013, 0xC009, 0x00A4, 0x00A2, 0x00A0,
    0x009E, 0x0067, 0x0040, 0x003F, 0x003E, 0x0033, 0x0032, 0x0031, 0x0030, 0xC031, 0xC02D, 0xC029,
    0xC025, 0xC00E, 0xC004, 0x009C, 0x003C, 0x002F, 0x0007, 0xC012, 0xC008, 0x0016, 0x0013, 0x0010,
    0x000D, 0xC00D, 0xC003, 0x000A, 0x00FF,
];

/// tls.py `_APP_GROUPS`.
const APP_GROUPS: [u16; 14] = [
    0x0017, 0x001D, 0x0019, 0x001C, 0x001B, 0x0018, 0x001A, 0x0016, 0x000E, 0x000D, 0x000B, 0x000C,
    0x0009, 0x000A,
];

/// tls.py `_APP_SIGALGS`.
const APP_SIGALGS: [u16; 15] = [
    0x0601, 0x0602, 0x0603, 0x0501, 0x0502, 0x0503, 0x0401, 0x0402, 0x0403, 0x0301, 0x0302, 0x0303,
    0x0201, 0x0202, 0x0203,
];

/// tls.py `_SIGALGS`: what the control profile offers.
const CONTROL_SIGALGS: [u16; 6] = [0x0403, 0x0503, 0x0603, 0x0401, 0x0501, 0x0601];

/// tls.py `list(_CIPHERS)[::-1]`: AES-256/SHA-384 first, then AES-128/SHA-256.
const CONTROL_CIPHERS: [u16; 2] = [0xC02C, 0xC02B];

/// The only group the control profile offers: secp256r1.
const CONTROL_GROUPS: [u16; 1] = [0x0017];

fn u16_list(values: &[u16]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

fn extension(out: &mut Vec<u8>, ext_type: u16, body: &[u8]) {
    put_u16(out, ext_type);
    put_vec16(out, body);
}

/// The record-layer version on the ClientHello record: 0x0301 for the app profile (what the
/// app sends), 0x0303 for the control profile.
pub(crate) fn hello_record_version(profile: Profile) -> u16 {
    match profile {
        Profile::App => 0x0301,
        Profile::Control => 0x0303,
    }
}

/// The cipher suites a profile offers, in order (including the 0x00FF signalling value for the
/// app profile).
pub(crate) fn offered_ciphers(profile: Profile) -> &'static [u16] {
    match profile {
        Profile::App => &APP_CIPHERS,
        Profile::Control => &CONTROL_CIPHERS,
    }
}

/// The extension types a profile sends, in order.
pub(crate) fn offered_extensions(profile: Profile, with_server_name: bool) -> Vec<u16> {
    match profile {
        Profile::App => vec![
            EXT_EC_POINT_FORMATS,
            EXT_SUPPORTED_GROUPS,
            EXT_SIGNATURE_ALGORITHMS,
            EXT_HEARTBEAT,
            EXT_PADDING,
        ],
        Profile::Control => {
            let mut v = vec![
                EXT_SIGNATURE_ALGORITHMS,
                EXT_SUPPORTED_GROUPS,
                EXT_EC_POINT_FORMATS,
                EXT_RENEGOTIATION_INFO,
                EXT_EXTENDED_MASTER_SECRET,
            ];
            if with_server_name {
                v.push(EXT_SERVER_NAME);
            }
            v.push(EXT_SIGNATURE_ALGORITHMS_CERT);
            v
        }
    }
}

fn app_extensions() -> Vec<u8> {
    let mut exts = Vec::new();
    // tls.py: `_vec8(b"\x03\x00\x01\x02")`. The extension is sent as `04 03 00 01 02` (a length
    // byte 4, then the list 03 00 01 02, which includes the unassigned format 3), as the app sends
    // it; the controller accepts it.
    let mut formats = Vec::new();
    put_vec8(&mut formats, &[0x03, 0x00, 0x01, 0x02]);
    extension(&mut exts, EXT_EC_POINT_FORMATS, &formats);

    let mut groups = Vec::new();
    put_vec16(&mut groups, &u16_list(&APP_GROUPS));
    extension(&mut exts, EXT_SUPPORTED_GROUPS, &groups);

    let mut sigalgs = Vec::new();
    put_vec16(&mut sigalgs, &u16_list(&APP_SIGALGS));
    extension(&mut exts, EXT_SIGNATURE_ALGORITHMS, &sigalgs);

    // Heartbeat: mode "peer_not_allowed_to_send" (2) would be the polite value; the app sends
    // 1 ("peer_allowed_to_send") and so do we. We never send or answer heartbeats.
    extension(&mut exts, EXT_HEARTBEAT, &[0x01]);
    extension(&mut exts, EXT_PADDING, &[0u8; 250]);
    exts
}

fn control_extensions(server_name: Option<&str>) -> Vec<u8> {
    let mut exts = Vec::new();
    let mut sigalgs = Vec::new();
    put_vec16(&mut sigalgs, &u16_list(&CONTROL_SIGALGS));
    extension(&mut exts, EXT_SIGNATURE_ALGORITHMS, &sigalgs);

    let mut groups = Vec::new();
    put_vec16(&mut groups, &u16_list(&CONTROL_GROUPS));
    extension(&mut exts, EXT_SUPPORTED_GROUPS, &groups);

    let mut formats = Vec::new();
    put_vec8(&mut formats, &[0x00]);
    extension(&mut exts, EXT_EC_POINT_FORMATS, &formats);

    // renegotiation_info with an empty "renegotiated_connection" (a first handshake).
    extension(&mut exts, EXT_RENEGOTIATION_INFO, &[0x00]);
    // Extended master secret (RFC 7627): an empty extension.
    extension(&mut exts, EXT_EXTENDED_MASTER_SECRET, &[]);

    if let Some(name) = server_name {
        // ServerNameList { ServerName { type host_name (0), HostName } }
        let mut entry = Vec::new();
        put_u8(&mut entry, 0);
        put_vec16(&mut entry, name.as_bytes());
        let mut list = Vec::new();
        put_vec16(&mut list, &entry);
        extension(&mut exts, EXT_SERVER_NAME, &list);
    }

    let mut sigalgs_cert = Vec::new();
    put_vec16(&mut sigalgs_cert, &u16_list(&CONTROL_SIGALGS));
    extension(&mut exts, EXT_SIGNATURE_ALGORITHMS_CERT, &sigalgs_cert);
    exts
}

/// The whole ClientHello handshake message (type, length, body) for a profile.
pub(crate) fn client_hello(
    profile: Profile,
    client_random: &[u8; 32],
    server_name: Option<&str>,
) -> Vec<u8> {
    let extensions = match profile {
        Profile::App => app_extensions(),
        Profile::Control => control_extensions(server_name),
    };
    let mut body = Vec::new();
    put_u16(&mut body, 0x0303);
    body.extend_from_slice(client_random);
    put_vec8(&mut body, &[]); // no session id: no resumption
    put_vec16(&mut body, &u16_list(offered_ciphers(profile)));
    put_vec8(&mut body, &[0x00]); // compression: null only
    put_vec16(&mut body, &extensions);
    handshake_message(HS_CLIENT_HELLO, &body)
}

/// What we need from the ServerHello.
pub(crate) struct ServerHello {
    pub random: [u8; 32],
    pub suite: CipherSuite,
    /// The server echoed the extended master secret extension.
    pub extended_master_secret: bool,
}

fn bad(message: impl Into<String>) -> TlsError {
    TlsError::protocol(AlertDescription::ILLEGAL_PARAMETER, message)
}

/// Read and check a ServerHello body against what we offered.
pub(crate) fn parse_server_hello(
    body: &[u8],
    profile: Profile,
    sent_server_name: bool,
) -> Result<ServerHello, TlsError> {
    let mut r = Reader::new(body, "ServerHello");
    let version = r.u16()?;
    if version != 0x0303 {
        return Err(TlsError::protocol(
            AlertDescription::PROTOCOL_VERSION,
            format!(
                "the server chose TLS version 0x{version:04X}, only TLS 1.2 (0x0303) is accepted"
            ),
        ));
    }
    let random: [u8; 32] = r.take(32)?.try_into().expect("32 bytes");
    let session_id = r.vec8()?;
    if session_id.len() > 32 {
        return Err(bad("the server's session id is longer than 32 bytes"));
    }
    let suite_id = r.u16()?;
    if !offered_ciphers(profile).contains(&suite_id) {
        return Err(bad(format!(
            "the server chose cipher suite 0x{suite_id:04X}, which we did not offer"
        )));
    }
    let suite = CipherSuite::from_id(suite_id).ok_or_else(|| {
        bad(format!(
            "the server chose cipher suite 0x{suite_id:04X}; only 0xC02B and 0xC02C are supported"
        ))
    })?;
    let compression = r.u8()?;
    if compression != 0 {
        return Err(bad(format!(
            "the server chose compression method {compression}, only 0 (none) is accepted"
        )));
    }
    let extended_master_secret = parse_server_extensions(&mut r, profile, sent_server_name)?;
    r.finish()?;
    Ok(ServerHello {
        random,
        suite,
        extended_master_secret,
    })
}

/// Check the extensions the server echoes. Returns whether the extended master secret is on.
fn parse_server_extensions(
    r: &mut Reader<'_>,
    profile: Profile,
    sent_server_name: bool,
) -> Result<bool, TlsError> {
    if r.remaining() == 0 {
        return Ok(false);
    }
    let block = r.vec16()?;
    let mut exts = Reader::new(block, "the ServerHello extensions");
    let offered = offered_extensions(profile, sent_server_name);
    let mut seen: Vec<u16> = Vec::new();
    let mut ems = false;
    while exts.remaining() > 0 {
        let ext_type = exts.u16()?;
        let ext_body = exts.vec16()?;
        if seen.contains(&ext_type) {
            return Err(bad(format!(
                "the server sent extension 0x{ext_type:04X} twice"
            )));
        }
        seen.push(ext_type);
        match ext_type {
            // The 0x00FF signalling value is not an extension, but the answer to it is one
            // (RFC 5746): accept it, empty ("a first handshake"), in both profiles.
            EXT_RENEGOTIATION_INFO => {
                if ext_body != [0x00] {
                    return Err(bad(
                        "the server sent a renegotiation_info extension that is not empty",
                    ));
                }
            }
            EXT_EXTENDED_MASTER_SECRET if offered.contains(&ext_type) => {
                if !ext_body.is_empty() {
                    return Err(bad("the extended master secret extension must be empty"));
                }
                ems = true;
            }
            // Offered by us, so the server may echo them. Their content is not used: we only
            // ever use uncompressed points, and we never send heartbeats.
            EXT_EC_POINT_FORMATS | EXT_HEARTBEAT | EXT_SUPPORTED_GROUPS | EXT_SERVER_NAME
                if offered.contains(&ext_type) => {}
            _ => {
                return Err(bad(format!(
                    "the server sent extension 0x{ext_type:04X}, which we did not offer"
                )));
            }
        }
    }
    Ok(ems)
}
