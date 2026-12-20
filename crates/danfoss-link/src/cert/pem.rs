//! PEM text: writing it the way OpenSSL does, and cutting a text into its blocks.

use super::CertError;
use base64ct::{Base64, Encoding};
use elliptic_curve::zeroize::Zeroizing;

/// PEM text the way OpenSSL writes it: 64 characters per line, `\n` line ends, a final newline.
/// (Same as `pem_encode` in the Python `credentials.py`; the pairing hashes this text.)
pub fn pem_encode(label: &str, der: &[u8]) -> String {
    let b64 = Base64::encode_string(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        // Base64 is ASCII, so every chunk is valid UTF-8.
        out.push_str(core::str::from_utf8(line).expect("base64 is ascii"));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// Label and wiped-on-drop DER bytes of each block.
pub(crate) type SecretBlocks = Vec<(String, Zeroizing<Vec<u8>>)>;

/// All `-----BEGIN X----- ... -----END X-----` blocks of a text, in order, as (label, DER).
/// Text between the blocks is ignored. This mirrors `_pem_blocks` in the Python code, so a file
/// with an `EC PARAMETERS` block in front of the key still works.
///
/// The returned bytes are an ordinary `Vec`: use this for public data (certificates). Key files
/// go through [`load_private_key`](super::load_private_key), which wipes its buffers.
pub fn pem_blocks(text: &str) -> Result<Vec<(String, Vec<u8>)>, CertError> {
    Ok(secret_pem_blocks(text)?
        .into_iter()
        .map(|(label, der)| (label, der.to_vec()))
        .collect())
}

/// Like [`pem_blocks`], but the decoded bytes and the intermediate base64 text are wiped from
/// memory when dropped (for private keys).
pub(crate) fn secret_pem_blocks(text: &str) -> Result<SecretBlocks, CertError> {
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("-----BEGIN ") {
        let after = &rest[start + "-----BEGIN ".len()..];
        let label_end = after
            .find("-----")
            .ok_or_else(|| CertError::Pem("unterminated BEGIN line".into()))?;
        let label = &after[..label_end];
        if label.is_empty() || !label.bytes().all(|b| b.is_ascii_uppercase() || b == b' ') {
            return Err(CertError::Pem(format!("odd block label {label:?}")));
        }
        let body_start = &after[label_end + 5..];
        let end_marker = format!("-----END {label}-----");
        let end = body_start
            .find(&end_marker)
            .ok_or_else(|| CertError::Pem(format!("no END line for {label}")))?;
        let body: Zeroizing<String> =
            Zeroizing::new(body_start[..end].split_whitespace().collect());
        let der = Base64::decode_vec(&body)
            .map_err(|_| CertError::Pem(format!("malformed base64 in {label} block")))?;
        blocks.push((label.to_string(), Zeroizing::new(der)));
        rest = &body_start[end + end_marker.len()..];
    }
    Ok(blocks)
}
