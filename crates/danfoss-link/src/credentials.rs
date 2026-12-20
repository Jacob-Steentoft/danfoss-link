//! What we keep after pairing: who we are and which controller we talk to.
//!
//! One JSON file, version 1, with five things:
//!
//! * our certificate and private key (PEM, the same text the Danfoss app and the Python
//!   integration write);
//! * the controller's **peer ID** (the Subject Key Identifier of its certificate, 20 bytes, written
//!   as `aa:bb:...` like the Python integration stores it; this is what the relay routes calls by);
//! * the controller's **whole public key** (`SubjectPublicKeyInfo`, as PEM). The Python
//!   integration does not keep this; this file does, so every later connection can insist on
//!   talking to the same controller key that answered the pairing code.
//!
//! The private key is secret: the file is written with mode 0600 on Unix, replaced atomically (a
//! temporary file next to it, then a rename), and `Debug` never prints the key.
//!
//! The format is this crate's own: it is neither the Python integration's config entry nor the app
//! export that `docs/exported-credentials.md` of Ole-JH/ha-danfoss-link describes.

use crate::cert::{CertError, Identity, PeerCertificate, parse_spki, pem_blocks, spki_to_pem};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use zeroize::Zeroizing;

/// The version this code writes and reads.
pub const FORMAT_VERSION: u64 = 1;
const FORMAT_NAME: &str = "danfoss-link-credentials";

/// A controller's peer ID: 20 bytes, the Subject Key Identifier of its certificate.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PeerId([u8; 20]);

impl PeerId {
    pub fn from_bytes(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }

    /// The text the relay is told: `aa:bb:...` in lowercase.
    pub fn to_colon_hex(&self) -> String {
        crate::cert::colon_hex(&self.0)
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_colon_hex())
    }
}

impl fmt::Debug for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PeerId({})", self.to_colon_hex())
    }
}

impl FromStr for PeerId {
    type Err = CredentialsError;

    /// Accepts what the Python's `normalize_peer_id` accepts: colons, underscores, dashes,
    /// spaces or nothing between the bytes, any case, optional quotes. It must be 20 bytes.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let digits: String = text
            .trim()
            .trim_matches('"')
            .chars()
            .filter(|c| !matches!(c, ':' | '_' | '-') && !c.is_whitespace())
            .collect();
        let bad = || {
            CredentialsError::Format(format!(
                "the peer ID must be 20 bytes of hex (like e7:af:...), not {text:?}"
            ))
        };
        let bytes = hex::decode(&digits).map_err(|_| bad())?;
        Ok(Self(bytes.try_into().map_err(|_| bad())?))
    }
}

/// What can go wrong with the credentials file.
#[derive(Debug, thiserror::Error)]
pub enum CredentialsError {
    #[error("cannot read or write the credentials file {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the credentials file is not usable: {0}")]
    Format(String),
    #[error(
        "the credentials file has version {found}, but this program understands only version {FORMAT_VERSION}"
    )]
    Version { found: u64 },
    #[error("the credentials contain a bad certificate or key: {0}")]
    Certificate(#[from] CertError),
}

/// This client's identity and the controller it is paired with.
#[derive(Clone)]
pub struct Credentials {
    identity: Arc<Identity>,
    controller_peer_id: PeerId,
    controller_spki: Vec<u8>,
}

impl fmt::Debug for Credentials {
    // Never the key: only who we are and who the controller is.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("our_peer_id", &self.identity.peer_id())
            .field("controller_peer_id", &self.controller_peer_id)
            .field("private_key", &"(hidden)")
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
struct FileOut<'a> {
    format: &'static str,
    version: u64,
    certificate: &'a str,
    private_key: &'a str,
    controller_peer_id: &'a str,
    controller_public_key: &'a str,
}

#[derive(Deserialize)]
struct FileIn {
    format: String,
    certificate: String,
    private_key: String,
    controller_peer_id: String,
    controller_public_key: String,
}

impl Credentials {
    /// Put the pieces together. `controller_spki` is the DER of the controller's
    /// `SubjectPublicKeyInfo`; it must be a valid brainpoolP320r1 key.
    pub fn new(
        identity: Arc<Identity>,
        controller_peer_id: PeerId,
        controller_spki: Vec<u8>,
    ) -> Result<Self, CredentialsError> {
        parse_spki(&controller_spki)?;
        Ok(Self {
            identity,
            controller_peer_id,
            controller_spki,
        })
    }

    /// Our certificate and key.
    pub fn identity(&self) -> &Arc<Identity> {
        &self.identity
    }

    /// The controller's peer ID, which the relay routes calls by.
    pub fn controller_peer_id(&self) -> PeerId {
        self.controller_peer_id
    }

    /// The controller's `SubjectPublicKeyInfo` (DER), which every tunnel is pinned to.
    pub fn controller_spki(&self) -> &[u8] {
        &self.controller_spki
    }

    /// The file's content, as JSON text. It contains the private key: handle with care.
    pub fn to_json(&self) -> Zeroizing<String> {
        let cert = self.identity.cert_pem();
        let key = self.identity.key_pem();
        let peer_id = self.controller_peer_id.to_colon_hex();
        let spki = spki_to_pem(&self.controller_spki);
        let out = FileOut {
            format: FORMAT_NAME,
            version: FORMAT_VERSION,
            certificate: &cert,
            private_key: &key,
            controller_peer_id: &peer_id,
            controller_public_key: &spki,
        };
        Zeroizing::new(serde_json::to_string_pretty(&out).expect("plain strings always serialise"))
    }

    /// Read the file's content. Checks the version, that the key belongs to the certificate and
    /// that the controller's key is a good brainpoolP320r1 key.
    pub fn from_json(text: &str) -> Result<Self, CredentialsError> {
        let value: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| CredentialsError::Format(format!("not valid JSON ({e})")))?;
        let version = value
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| CredentialsError::Format("there is no \"version\" number".into()))?;
        if version != FORMAT_VERSION {
            return Err(CredentialsError::Version { found: version });
        }
        let file: FileIn =
            serde_json::from_value(value).map_err(|e| CredentialsError::Format(e.to_string()))?;
        if file.format != FORMAT_NAME {
            return Err(CredentialsError::Format(format!(
                "this is not a {FORMAT_NAME} file"
            )));
        }
        let key_pem = Zeroizing::new(file.private_key);
        let identity = Identity::from_pem(&file.certificate, &key_pem)?;
        let peer_id: PeerId = file.controller_peer_id.parse()?;
        let spki = pem_blocks(&file.controller_public_key)?
            .into_iter()
            .find(|(label, _)| label == "PUBLIC KEY")
            .ok_or_else(|| {
                CredentialsError::Format(
                    "the controller's public key has no PUBLIC KEY block".into(),
                )
            })?
            .1;
        Self::new(Arc::new(identity), peer_id, spki)
    }

    /// Read a credentials file.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CredentialsError> {
        let path = path.as_ref();
        let io = |source| CredentialsError::Io {
            path: path.to_owned(),
            source,
        };
        warn_if_readable_by_others(path);
        let text = Zeroizing::new(std::fs::read_to_string(path).map_err(io)?);
        Self::from_json(&text)
    }

    /// Write a credentials file: to a temporary file next to it (created with mode 0600 on
    /// Unix), flushed to disk, then renamed over the target, so a crash never leaves half a file.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), CredentialsError> {
        self.write(path.as_ref(), true)
    }

    /// Like [`save`](Self::save), but never replaces a file: if `path` exists (even if it appears
    /// while this runs) nothing is changed and the error is `AlreadyExists`.
    pub fn save_new(&self, path: impl AsRef<Path>) -> Result<(), CredentialsError> {
        self.write(path.as_ref(), false)
    }

    fn write(&self, path: &Path, replace: bool) -> Result<(), CredentialsError> {
        let io = |source| CredentialsError::Io {
            path: path.to_owned(),
            source,
        };
        let json = self.to_json();
        let dir = path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = path
            .file_name()
            .ok_or_else(|| CredentialsError::Format("the path has no file name".into()))?;
        let mut random = [0u8; 6];
        getrandom::fill(&mut random).map_err(|e| io(std::io::Error::other(e.to_string())))?;
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(name);
        tmp_name.push(format!(".{}.tmp", hex::encode(random)));
        let tmp = dir.join(tmp_name);

        let result = (|| -> std::io::Result<()> {
            let mut file = create_private(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);
            if replace {
                std::fs::rename(&tmp, path)
            } else {
                // A hard link fails if the target exists, and appears whole or not at all.
                match std::fs::hard_link(&tmp, path) {
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
                    Err(_) => {
                        // No hard links here (some file systems): create it exclusively instead.
                        let mut target = create_private(path)?;
                        let written = target
                            .write_all(json.as_bytes())
                            .and_then(|()| target.sync_all());
                        if written.is_err() {
                            drop(target);
                            let _ = std::fs::remove_file(path);
                        }
                        written
                    }
                    Ok(()) => Ok(()),
                }
            }
        })();
        // (After a successful rename the temporary name is gone already; otherwise it is cleaned up.)
        let _ = std::fs::remove_file(&tmp);
        if let Err(e) = result {
            return Err(io(e));
        }
        Ok(())
    }

    /// Check a certificate presented by the controller against what we keep: its public key info
    /// must be exactly ours, and its key identifier our peer ID. (The TLS layer checks the first
    /// when it is given the key as a pin; the second is checked here.)
    pub fn matches_controller(&self, presented: &PeerCertificate) -> bool {
        presented.spki_der() == self.controller_spki
            && presented.peer_id() == self.controller_peer_id.to_colon_hex()
    }
}

#[cfg(unix)]
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(unix)]
fn warn_if_readable_by_others(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path)
        && meta.permissions().mode() & 0o077 != 0
    {
        tracing::warn!(
            "the credentials file {} can be read by other users (it holds a private key); \
             run chmod 600 on it",
            path.display()
        );
    }
}

#[cfg(not(unix))]
fn warn_if_readable_by_others(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::rand_core::UnwrapErr;
    use std::time::SystemTime;

    pub(crate) fn sample() -> Credentials {
        let mut rng = UnwrapErr(getrandom::SysRng);
        let ours = Identity::generate(&mut rng, "Me", SystemTime::now()).unwrap();
        let cc = Identity::generate(&mut rng, "CC", SystemTime::now()).unwrap();
        let spki = cc.certificate().spki_der().to_vec();
        let id: PeerId = cc.certificate().peer_id().parse().unwrap();
        Credentials::new(Arc::new(ours), id, spki).unwrap()
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let mut random = [0u8; 4];
        getrandom::fill(&mut random).unwrap();
        let dir = std::env::temp_dir().join(format!("danfoss-link-{tag}-{}", hex::encode(random)));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn peer_id_parsing() {
        let want = "e7:af:e3:00:01:02:03:04:05:06:07:08:09:0a:0b:0c:0d:0e:0f:10";
        for text in [
            want.to_string(),
            want.to_uppercase(),
            want.replace(':', "_"),
            want.replace(':', ""),
            format!("  \"{want}\" "),
        ] {
            assert_eq!(text.parse::<PeerId>().unwrap().to_string(), want, "{text}");
        }
        assert!("e7:af".parse::<PeerId>().is_err());
        assert!("zz".repeat(20).parse::<PeerId>().is_err());
        assert!("aa".repeat(21).parse::<PeerId>().is_err());
    }

    #[test]
    fn round_trip_through_json() {
        let c = sample();
        let back = Credentials::from_json(&c.to_json()).unwrap();
        assert_eq!(back.controller_peer_id(), c.controller_peer_id());
        assert_eq!(back.controller_spki(), c.controller_spki());
        assert_eq!(back.identity().cert_pem(), c.identity().cert_pem());
        assert_eq!(
            back.identity().key().to_be_bytes()[..],
            c.identity().key().to_be_bytes()[..]
        );
        // the file says what it is
        let text = c.to_json();
        assert!(text.contains("\"version\": 1"));
        assert!(text.contains("BEGIN PUBLIC KEY"));
        assert!(text.contains("EC PRIVATE KEY"));
    }

    #[test]
    fn debug_does_not_show_the_key() {
        let c = sample();
        let shown = format!("{c:?} {:#?}", c.identity());
        let key_pem = c.identity().key_pem();
        let key_b64: String = key_pem
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect();
        assert!(!shown.contains(&key_b64[..20]));
        assert!(!shown.contains("PRIVATE KEY"));
        assert!(!shown.contains(&hex::encode(c.identity().key().to_be_bytes().as_slice())));
        assert!(shown.contains("hidden"));
    }

    #[test]
    fn file_round_trip_and_permissions() {
        let dir = temp_dir("cred");
        let path = dir.join("cc.json");
        let c = sample();
        c.save(&path).unwrap();
        let back = Credentials::load(&path).unwrap();
        assert_eq!(back.controller_spki(), c.controller_spki());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Writing again replaces the file and leaves no temporary file behind.
        let other = sample();
        other.save(&path).unwrap();
        assert_eq!(
            Credentials::load(&path).unwrap().controller_spki(),
            other.controller_spki()
        );
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_new_never_replaces_and_a_foreign_or_cut_file_is_refused() {
        let dir = temp_dir("cred-new");
        let path = dir.join("cc.json");
        let (first, second) = (sample(), sample());
        first.save_new(&path).unwrap();
        let err = second.save_new(&path).unwrap_err();
        assert!(
            matches!(&err, CredentialsError::Io { source, .. } if source.kind() == std::io::ErrorKind::AlreadyExists),
            "{err}"
        );
        assert_eq!(
            Credentials::load(&path).unwrap().controller_spki(),
            first.controller_spki(),
            "the first file is untouched"
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "no temporary file left"
        );

        // A file cut off in the middle, and one that is JSON of some other program.
        let text = first.to_json();
        for cut in [0, 1, text.len() / 2, text.len() - 2] {
            std::fs::write(&path, &text[..cut]).unwrap();
            assert!(
                matches!(Credentials::load(&path), Err(CredentialsError::Format(_))),
                "cut at {cut}"
            );
        }
        let foreign = text.replace("danfoss-link-credentials", "something-else");
        assert!(matches!(
            Credentials::from_json(&foreign),
            Err(CredentialsError::Format(m)) if m.contains("not a")
        ));
        // None of the messages contain the key.
        let key = first.identity().key_pem();
        let body: String = key.lines().filter(|l| !l.starts_with("-----")).collect();
        for cut in [1, text.len() / 2] {
            let e = Credentials::from_json(&text[..cut])
                .unwrap_err()
                .to_string();
            assert!(!e.contains(&body[..20]), "{e}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_save_leaves_the_old_file() {
        let dir = temp_dir("cred-fail");
        let path = dir.join("cc.json");
        let c = sample();
        c.save(&path).unwrap();
        // A directory in the way of the target: the rename fails, the temporary file is cleaned up.
        let blocked = dir.join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("x"), b"x").unwrap();
        assert!(c.save(&blocked).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        assert!(Credentials::load(&path).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn clear_errors() {
        let c = sample();
        let good = c.to_json();
        let io = Credentials::load("/nonexistent/dir/cc.json").unwrap_err();
        assert!(io.to_string().contains("cannot read"), "{io}");
        assert!(matches!(
            Credentials::from_json("nope"),
            Err(CredentialsError::Format(_))
        ));
        assert!(matches!(
            Credentials::from_json("{}"),
            Err(CredentialsError::Format(_))
        ));
        let v2 = good.replace("\"version\": 1", "\"version\": 2");
        assert!(matches!(
            Credentials::from_json(&v2),
            Err(CredentialsError::Version { found: 2 })
        ));
        // a key that does not belong to the certificate
        let other = sample();
        let mut value: serde_json::Value = serde_json::from_str(&good).unwrap();
        value["private_key"] = serde_json::Value::String(other.identity().key_pem().to_string());
        let err = Credentials::from_json(&value.to_string()).unwrap_err();
        assert!(
            matches!(err, CredentialsError::Certificate(CertError::KeyMismatch)),
            "{err}"
        );
        // a controller key that is not a key
        let mut value: serde_json::Value = serde_json::from_str(&good).unwrap();
        value["controller_public_key"] =
            "-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----\n".into();
        assert!(Credentials::from_json(&value.to_string()).is_err());
    }

    #[test]
    fn matches_controller_checks_key_and_id() {
        let c = sample();
        let mut rng = UnwrapErr(getrandom::SysRng);
        let stranger = Identity::generate(&mut rng, "CC", SystemTime::now()).unwrap();
        assert!(!c.matches_controller(stranger.certificate()));
    }
}
