//! The TLS 1.2 key schedule and the record cipher: the PRF (RFC 5246, section 5), the master
//! secret (section 8.1, and RFC 7627 for the extended form), the key block (section 6.3) and
//! AES-GCM record protection (RFC 5288, with the record format of RFC 5246, section 6.2.3.3).
//!
//! The client and the test server share these primitives; everything above them is written
//! twice, once for each side, so the two halves check each other.

use aes_gcm::{
    Aes128Gcm, Aes256Gcm,
    aead::{Aead, Payload},
};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256, Sha384};
use zeroize::Zeroizing;

/// The two cipher suites of this protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CipherSuite {
    /// `TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256`, 0xC02B.
    EcdheEcdsaAes128GcmSha256,
    /// `TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384`, 0xC02C.
    EcdheEcdsaAes256GcmSha384,
}

impl CipherSuite {
    /// The two bytes on the wire.
    pub fn id(self) -> u16 {
        match self {
            Self::EcdheEcdsaAes128GcmSha256 => 0xC02B,
            Self::EcdheEcdsaAes256GcmSha384 => 0xC02C,
        }
    }

    /// The suite with this wire id, if it is one of ours.
    pub fn from_id(id: u16) -> Option<Self> {
        match id {
            0xC02B => Some(Self::EcdheEcdsaAes128GcmSha256),
            0xC02C => Some(Self::EcdheEcdsaAes256GcmSha384),
            _ => None,
        }
    }

    /// Length of the AES key in bytes.
    pub(crate) fn key_len(self) -> usize {
        match self {
            Self::EcdheEcdsaAes128GcmSha256 => 16,
            Self::EcdheEcdsaAes256GcmSha384 => 32,
        }
    }

    /// The hash behind the PRF, the transcript hash and the Finished message.
    pub(crate) fn prf_hash(self) -> PrfHash {
        match self {
            Self::EcdheEcdsaAes128GcmSha256 => PrfHash::Sha256,
            Self::EcdheEcdsaAes256GcmSha384 => PrfHash::Sha384,
        }
    }
}

/// The hash of a cipher suite's PRF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrfHash {
    Sha256,
    Sha384,
}

/// `P_hash` of RFC 5246, section 5: `HMAC(secret, A(i) + seed)` blocks until `out` is full,
/// with `A(0) = seed` and `A(i) = HMAC(secret, A(i-1))`. `hmac` computes the HMAC of the
/// concatenation of the byte strings it is given, keyed with the secret.
fn p_hash(hmac: impl Fn(&[&[u8]]) -> Vec<u8>, seed: &[u8], out: &mut [u8]) {
    // The blocks are the secret output itself (master secret, key block), so they are wiped
    // when dropped, like `out` will be by its owner.
    let mut a = Zeroizing::new(hmac(&[seed]));
    let mut filled = 0;
    while filled < out.len() {
        let block = Zeroizing::new(hmac(&[&a, seed]));
        let n = block.len().min(out.len() - filled);
        out[filled..filled + n].copy_from_slice(&block[..n]);
        filled += n;
        a = Zeroizing::new(hmac(&[&a]));
    }
}

/// HMAC with a concrete hash, over the concatenation of `parts`.
macro_rules! hmac_with {
    ($hash:ty, $secret:expr, $parts:expr) => {{
        let mut mac = <Hmac<$hash> as KeyInit>::new_from_slice($secret)
            .expect("HMAC takes a key of any length");
        for part in $parts {
            mac.update(part);
        }
        mac.finalize().into_bytes().to_vec()
    }};
}

impl PrfHash {
    /// Hash `data` (used for the handshake transcript).
    pub(crate) fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha256 => Sha256::digest(data).to_vec(),
            Self::Sha384 => Sha384::digest(data).to_vec(),
        }
    }

    /// The TLS 1.2 PRF: `PRF(secret, label, seed) = P_hash(secret, label + seed)`.
    pub(crate) fn prf(self, secret: &[u8], label: &[u8], seed: &[u8], len: usize) -> Vec<u8> {
        let mut label_and_seed = Vec::with_capacity(label.len() + seed.len());
        label_and_seed.extend_from_slice(label);
        label_and_seed.extend_from_slice(seed);
        let mut out = vec![0u8; len];
        match self {
            Self::Sha256 => p_hash(|p| hmac_with!(Sha256, secret, p), &label_and_seed, &mut out),
            Self::Sha384 => p_hash(|p| hmac_with!(Sha384, secret, p), &label_and_seed, &mut out),
        }
        out
    }
}

/// The 48-byte master secret from the pre-master secret. With the extended master secret
/// (RFC 7627) the seed is the hash of the handshake so far (`session_hash`), otherwise the two
/// random values.
pub(crate) fn master_secret(
    hash: PrfHash,
    premaster: &[u8],
    seed: MasterSeed<'_>,
) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(match seed {
        MasterSeed::Randoms {
            client_random,
            server_random,
        } => {
            let mut s = client_random.to_vec();
            s.extend_from_slice(server_random);
            hash.prf(premaster, b"master secret", &s, 48)
        }
        MasterSeed::SessionHash(session_hash) => {
            hash.prf(premaster, b"extended master secret", session_hash, 48)
        }
    })
}

/// What the master secret is computed from.
pub(crate) enum MasterSeed<'a> {
    /// The classic: `client_random + server_random`.
    Randoms {
        client_random: &'a [u8],
        server_random: &'a [u8],
    },
    /// The extended master secret: the hash of the handshake up to ClientKeyExchange.
    SessionHash(&'a [u8]),
}

/// The four values cut from the key block: a write key and a 4-byte implicit IV per direction.
pub(crate) struct KeyBlock {
    pub client_key: Zeroizing<Vec<u8>>,
    pub server_key: Zeroizing<Vec<u8>>,
    pub client_iv: [u8; 4],
    pub server_iv: [u8; 4],
}

/// Expand the master secret into the key block (RFC 5246, section 6.3). Note the seed order:
/// `server_random + client_random`, the opposite of the master secret.
pub(crate) fn key_block(
    suite: CipherSuite,
    master: &[u8],
    client_random: &[u8],
    server_random: &[u8],
) -> KeyBlock {
    let key_len = suite.key_len();
    let mut seed = server_random.to_vec();
    seed.extend_from_slice(client_random);
    let block = Zeroizing::new(suite.prf_hash().prf(
        master,
        b"key expansion",
        &seed,
        2 * (key_len + 4),
    ));
    let iv = |from: usize| {
        [
            block[from],
            block[from + 1],
            block[from + 2],
            block[from + 3],
        ]
    };
    KeyBlock {
        client_key: Zeroizing::new(block[..key_len].to_vec()),
        server_key: Zeroizing::new(block[key_len..2 * key_len].to_vec()),
        client_iv: iv(2 * key_len),
        server_iv: iv(2 * key_len + 4),
    }
}

/// The 12 bytes of a Finished message (RFC 5246, section 7.4.9).
pub(crate) fn finished_verify_data(
    hash: PrfHash,
    master: &[u8],
    label: &[u8],
    transcript: &[u8],
) -> Vec<u8> {
    hash.prf(master, label, &hash.digest(transcript), 12)
}

/// Length of the explicit nonce that starts every encrypted record.
pub(crate) const EXPLICIT_NONCE_LEN: usize = 8;
/// Length of the GCM authentication tag that ends every encrypted record.
pub(crate) const TAG_LEN: usize = 16;

enum Gcm {
    Aes128(Box<Aes128Gcm>),
    Aes256(Box<Aes256Gcm>),
}

/// One direction of record protection: a key, the 4-byte implicit IV from the key block and the
/// record sequence number (which is also used as the explicit nonce of the records we write).
pub(crate) struct RecordCipher {
    gcm: Gcm,
    iv: [u8; 4],
    seq: u64,
}

/// What can go wrong sealing or opening a record.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RecordCryptoError {
    /// The sequence number has reached its last value; one more record would repeat a nonce.
    SequenceExhausted,
    /// The record is too short to hold the nonce and the tag.
    TooShort,
    /// The authentication tag does not match.
    BadTag,
}

impl RecordCipher {
    pub(crate) fn new(suite: CipherSuite, key: &[u8], iv: [u8; 4]) -> Self {
        let gcm = match suite {
            CipherSuite::EcdheEcdsaAes128GcmSha256 => Gcm::Aes128(Box::new(
                Aes128Gcm::new_from_slice(key).expect("the key block gives a 16-byte key"),
            )),
            CipherSuite::EcdheEcdsaAes256GcmSha384 => Gcm::Aes256(Box::new(
                Aes256Gcm::new_from_slice(key).expect("the key block gives a 32-byte key"),
            )),
        };
        Self { gcm, iv, seq: 0 }
    }

    /// The next sequence number to use.
    #[cfg(test)]
    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }

    /// Jump to a given sequence number (tests of the wrap-around rule only).
    #[cfg(test)]
    pub(crate) fn set_seq(&mut self, seq: u64) {
        self.seq = seq;
    }

    /// `seq || type || version 0x0303 || plaintext length`: the authenticated header.
    fn additional_data(seq: u64, content_type: u8, plaintext_len: usize) -> [u8; 13] {
        let mut aad = [0u8; 13];
        aad[..8].copy_from_slice(&seq.to_be_bytes());
        aad[8] = content_type;
        aad[9..11].copy_from_slice(&0x0303u16.to_be_bytes());
        aad[11..].copy_from_slice(
            &u16::try_from(plaintext_len)
                .unwrap_or(u16::MAX)
                .to_be_bytes(),
        );
        aad
    }

    fn nonce(&self, explicit: &[u8; 8]) -> [u8; 12] {
        let mut n = [0u8; 12];
        n[..4].copy_from_slice(&self.iv);
        n[4..].copy_from_slice(explicit);
        n
    }

    /// Encrypt with an explicit sequence number, without advancing ours. The result is
    /// `explicit nonce || ciphertext || tag`. (The test server uses this to replay a record.)
    pub(crate) fn seal_at(&self, seq: u64, content_type: u8, plaintext: &[u8]) -> Vec<u8> {
        let explicit = seq.to_be_bytes();
        let aad = Self::additional_data(seq, content_type, plaintext.len());
        let nonce = self.nonce(&explicit);
        let payload = Payload {
            msg: plaintext,
            aad: &aad,
        };
        let sealed = match &self.gcm {
            Gcm::Aes128(c) => c.encrypt(&nonce.into(), payload),
            Gcm::Aes256(c) => c.encrypt(&nonce.into(), payload),
        }
        .expect("AES-GCM encryption of a record cannot fail");
        let mut out = Vec::with_capacity(EXPLICIT_NONCE_LEN + sealed.len());
        out.extend_from_slice(&explicit);
        out.extend_from_slice(&sealed);
        out
    }

    /// Encrypt the next record and advance the sequence number. The last sequence number
    /// (2^64 - 1) is never used: the counter must never wrap.
    pub(crate) fn seal(
        &mut self,
        content_type: u8,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, RecordCryptoError> {
        if self.seq == u64::MAX {
            return Err(RecordCryptoError::SequenceExhausted);
        }
        let out = self.seal_at(self.seq, content_type, plaintext);
        self.seq += 1;
        Ok(out)
    }

    /// Decrypt the next record (`explicit nonce || ciphertext || tag`) and advance the sequence
    /// number. The sequence number in the authenticated header is our own count, not what the
    /// record claims, so a replayed or reordered record fails the tag check.
    pub(crate) fn open(
        &mut self,
        content_type: u8,
        fragment: &[u8],
    ) -> Result<Vec<u8>, RecordCryptoError> {
        if self.seq == u64::MAX {
            return Err(RecordCryptoError::SequenceExhausted);
        }
        if fragment.len() < EXPLICIT_NONCE_LEN + TAG_LEN {
            return Err(RecordCryptoError::TooShort);
        }
        let (explicit, sealed) = fragment.split_at(EXPLICIT_NONCE_LEN);
        let explicit: [u8; 8] = explicit.try_into().expect("split at 8");
        let aad = Self::additional_data(self.seq, content_type, sealed.len() - TAG_LEN);
        let nonce = self.nonce(&explicit);
        let payload = Payload {
            msg: sealed,
            aad: &aad,
        };
        let plaintext = match &self.gcm {
            Gcm::Aes128(c) => c.decrypt(&nonce.into(), payload),
            Gcm::Aes256(c) => c.decrypt(&nonce.into(), payload),
        }
        .map_err(|_| RecordCryptoError::BadTag)?;
        self.seq += 1;
        Ok(plaintext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }

    // The TLS 1.2 PRF test vectors that circulate on the IETF TLS mailing list (Dec 2008,
    // "TLS 1.2 PRF test vectors", SHA-256, and later the SHA-384 set that goes with them). Both
    // were also reproduced with `openssl kdf TLS1-PRF` (OpenSSL 3.5.9) with the label in front of
    // the seed. The label is "test label".

    #[test]
    fn prf_sha256_known_answer() {
        let secret = unhex("9bbe436ba940f017b17652849a71db35");
        let seed = unhex("a0ba9f936cda311827a6f796ffd5198c");
        let expected = unhex(
            "e3f229ba727be17b8d122620557cd453c2aab21d07c3d495329b52d4e61edb5a6b301791e90d35c9c9a46b4e14baf9af\
             0fa022f7077def17abfd3797c0564bab4fbc91666e9def9b97fce34f796789baa48082d122ee42c5a72e5a5110fff701\
             87347b66",
        );
        assert_eq!(
            PrfHash::Sha256.prf(&secret, b"test label", &seed, 100),
            expected
        );
    }

    #[test]
    fn prf_sha384_known_answer() {
        let secret = unhex("b80b733d6ceefcdc71566ea48e5567df");
        let seed = unhex("cd665cf6a8447dd6ff8b27555edb7465");
        let expected = unhex(
            "7b0c18e9ced410ed1804f2cfa34a336a1c14dffb4900bb5fd7942107e81c83cde9ca0faa60be9fe34f82b1233c9146a0\
             e534cb400fed2700884f9dc236f80edd8bfa961144c9e8d792eca722a7b32fc3d416d473ebc2c5fd4abfdad05d918425\
             9b5bf8cd4d90fa0d31e2dec479e4f1a26066f2eea9a69236a3e52655c9e9aee691c8f3a26854308d5eaa3be85e099070\
             3d73e56f",
        );
        assert_eq!(
            PrfHash::Sha384.prf(&secret, b"test label", &seed, 148),
            expected
        );
    }

    // The next tests use inputs that are easy to reproduce (bytes counting up) and expected values
    // made with `openssl kdf TLS1-PRF` (OpenSSL 3.5.9), one command per value, the seed being
    // label || ... exactly as RFC 5246 says. Example for the key block of the SHA-384 suite:
    //   openssl kdf -keylen 72 -kdfopt digest:SHA384 -kdfopt hexsecret:<master> \
    //       -kdfopt hexseed:<"key expansion" in hex><server random><client random> TLS1-PRF

    fn counting(from: u8, n: usize) -> Vec<u8> {
        (0..n).map(|i| from + i as u8).collect()
    }

    #[test]
    fn key_block_known_answers_for_both_suites() {
        let master = counting(0, 48);
        let client_random = counting(0x40, 32);
        let server_random = counting(0x80, 32);

        let k = key_block(
            CipherSuite::EcdheEcdsaAes128GcmSha256,
            &master,
            &client_random,
            &server_random,
        );
        let block = unhex(
            "a1c8bdbce8830007e5719b5f9764ae0c42c3a103d08d01b711b292bfd1f332473e5667ef1f21ed64",
        );
        assert_eq!(&k.client_key[..], &block[..16]);
        assert_eq!(&k.server_key[..], &block[16..32]);
        assert_eq!(k.client_iv, block[32..36]);
        assert_eq!(k.server_iv, block[36..40]);

        let k = key_block(
            CipherSuite::EcdheEcdsaAes256GcmSha384,
            &master,
            &client_random,
            &server_random,
        );
        let block = unhex(
            "c01fa61789f58022d722461abcb5df04cf985a08f0d461ab4d544db598b8531903c0472368c11f6751efc2d81d6b896d\
             8db6be95536abb42a66b015259cf7264092ed6c52036945c",
        );
        assert_eq!(&k.client_key[..], &block[..32]);
        assert_eq!(&k.server_key[..], &block[32..64]);
        assert_eq!(k.client_iv, block[64..68]);
        assert_eq!(k.server_iv, block[68..72]);
    }

    #[test]
    fn suites_use_the_right_hash_and_key_length() {
        assert_eq!(
            CipherSuite::EcdheEcdsaAes128GcmSha256.prf_hash(),
            PrfHash::Sha256
        );
        assert_eq!(
            CipherSuite::EcdheEcdsaAes256GcmSha384.prf_hash(),
            PrfHash::Sha384
        );
        assert_eq!(CipherSuite::EcdheEcdsaAes128GcmSha256.key_len(), 16);
        assert_eq!(CipherSuite::EcdheEcdsaAes256GcmSha384.key_len(), 32);
        assert_eq!(
            CipherSuite::from_id(0xC02B),
            Some(CipherSuite::EcdheEcdsaAes128GcmSha256)
        );
        assert_eq!(
            CipherSuite::from_id(0xC02C),
            Some(CipherSuite::EcdheEcdsaAes256GcmSha384)
        );
        assert_eq!(CipherSuite::from_id(0xC02F), None);
    }

    #[test]
    fn master_secret_known_answers_plain_and_extended() {
        let premaster = counting(100, 40);
        let client_random = counting(0x40, 32);
        let server_random = counting(0x80, 32);
        let randoms = || MasterSeed::Randoms {
            client_random: &client_random,
            server_random: &server_random,
        };
        let want = |hex: &str| unhex(hex);
        assert_eq!(
            master_secret(PrfHash::Sha256, &premaster, randoms()).to_vec(),
            want(
                "a1736152458eca637d181fb309c4c340df107953feda4d6e9e5c05a9bddbad67f49f2cf82e114165d28a87c771a92590"
            )
        );
        assert_eq!(
            master_secret(PrfHash::Sha384, &premaster, randoms()).to_vec(),
            want(
                "81d26bcc68ccea04437f9de23ecf40d4e9cfe0d69066a7b152f14f160c58be215e67d45437ef4de16bb46f42bc78415c"
            )
        );
        // extended: the seed is SHA-256 / SHA-384 of the bytes "session hash"
        let h256 = PrfHash::Sha256.digest(b"session hash");
        let h384 = PrfHash::Sha384.digest(b"session hash");
        assert_eq!(
            master_secret(PrfHash::Sha256, &premaster, MasterSeed::SessionHash(&h256)).to_vec(),
            want(
                "7ba5ade323fa8bd7b0e39d3bfae8ab2d6ac76ef837c8138b082d3616fc0a1543a95ce60c2cb873433309a4ad2aa07c33"
            )
        );
        assert_eq!(
            master_secret(PrfHash::Sha384, &premaster, MasterSeed::SessionHash(&h384)).to_vec(),
            want(
                "2aa73f9163366723ba8a8c9b5a96710fb9f027210fe4ae95ab784218c6a976640f4d8057a42a843ad0356c70ef249bc8"
            )
        );
    }

    #[test]
    fn finished_known_answers() {
        let master = counting(0, 48);
        assert_eq!(
            finished_verify_data(
                PrfHash::Sha256,
                &master,
                b"server finished",
                b"handshake transcript"
            ),
            unhex("1df4f8b1b8d0db436b921928")
        );
        assert_eq!(
            finished_verify_data(
                PrfHash::Sha384,
                &master,
                b"server finished",
                b"handshake transcript"
            ),
            unhex("60d15258b3fb6ed6554d8242")
        );
    }

    #[test]
    fn the_two_hashes_give_different_output() {
        let a = PrfHash::Sha256.prf(b"k", b"l", b"s", 32);
        let b = PrfHash::Sha384.prf(b"k", b"l", b"s", 32);
        assert_ne!(a, b);
    }

    // The next two vectors were made with Node.js `crypto` (OpenSSL's AES-GCM), following the
    // record format of RFC 5246 section 6.2.3.3 and RFC 5288 by hand: nonce = 4-byte IV ||
    // 8-byte sequence number, additional data = seq || type || 03 03 || plaintext length.

    #[test]
    fn aes128_gcm_record_known_answer() {
        let key = unhex("000102030405060708090a0b0c0d0e0f");
        let mut c = RecordCipher::new(
            CipherSuite::EcdheEcdsaAes128GcmSha256,
            &key,
            [0xa1, 0xb2, 0xc3, 0xd4],
        );
        c.set_seq(5);
        let sealed = c.seal(23, b"GET / HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(
            sealed,
            unhex(
                "00000000000000051a3208a503a996d0d673c542c8a810107b44289406f154ea5a84e928bc1aac1cbac7"
            )
        );
        assert_eq!(c.seq(), 6);
        let mut d = RecordCipher::new(
            CipherSuite::EcdheEcdsaAes128GcmSha256,
            &key,
            [0xa1, 0xb2, 0xc3, 0xd4],
        );
        d.set_seq(5);
        assert_eq!(d.open(23, &sealed).unwrap(), b"GET / HTTP/1.1\r\n\r\n");
    }

    #[test]
    fn aes256_gcm_record_known_answer() {
        let key = unhex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f");
        let mut c = RecordCipher::new(
            CipherSuite::EcdheEcdsaAes256GcmSha384,
            &key,
            [0xa1, 0xb2, 0xc3, 0xd4],
        );
        c.set_seq(0x0102030405);
        let sealed = c
            .seal(22, &unhex("1400000c000102030405060708090a0b"))
            .unwrap();
        assert_eq!(
            sealed,
            unhex(
                "00000001020304054992282521b9cfd6146cf0b5cc7a5e111d42bb32d002c3aabc212c347a3767f0"
            )
        );
    }

    #[test]
    fn a_record_does_not_open_as_another_type_or_sequence() {
        let key = [7u8; 16];
        let mut w = RecordCipher::new(CipherSuite::EcdheEcdsaAes128GcmSha256, &key, [1, 2, 3, 4]);
        let sealed = w.seal(23, b"hello").unwrap();
        let mut r = RecordCipher::new(CipherSuite::EcdheEcdsaAes128GcmSha256, &key, [1, 2, 3, 4]);
        assert_eq!(r.open(22, &sealed), Err(RecordCryptoError::BadTag));
        r.set_seq(1);
        assert_eq!(r.open(23, &sealed), Err(RecordCryptoError::BadTag));
        r.set_seq(0);
        assert_eq!(r.open(23, &sealed).unwrap(), b"hello");
    }

    #[test]
    fn sequence_number_never_wraps() {
        let key = [7u8; 16];
        let mut w = RecordCipher::new(CipherSuite::EcdheEcdsaAes128GcmSha256, &key, [1, 2, 3, 4]);
        w.set_seq(u64::MAX - 1);
        assert!(w.seal(23, b"last").is_ok());
        assert_eq!(w.seal(23, b"x"), Err(RecordCryptoError::SequenceExhausted));
        let mut r = RecordCipher::new(CipherSuite::EcdheEcdsaAes128GcmSha256, &key, [1, 2, 3, 4]);
        r.set_seq(u64::MAX);
        assert_eq!(
            r.open(23, &[0u8; 30]),
            Err(RecordCryptoError::SequenceExhausted)
        );
    }

    #[test]
    fn short_records_are_refused() {
        let mut r = RecordCipher::new(CipherSuite::EcdheEcdsaAes128GcmSha256, &[0u8; 16], [0; 4]);
        assert_eq!(r.open(23, &[0u8; 23]), Err(RecordCryptoError::TooShort));
    }
}
