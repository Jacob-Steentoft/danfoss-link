//! The wire recorder: every byte sent and received on every TCP connection this library opens,
//! below TLS, written to one file as JSON lines. Off unless asked for
//! ([`RelayOptions::wire_record`](crate::RelayOptions::wire_record)).
//!
//! Records the unencrypted TLS handshake and routing bytes, so a refused connection or failed
//! pairing can be read afterwards ([`diag`](crate::diag) turns the file into a timeline:
//! `cargo run --example show_record -- FILE`).
//!
//! # The file
//!
//! One JSON object per line, each written and flushed the moment it happens (a crash or Ctrl-C
//! loses nothing that had happened before it):
//!
//! ```text
//! {"t":0.012,"conn":"control","peer":"127.0.0.1:14443","event":"connect","detail":""}
//! {"t":0.013,"conn":"control","peer":"127.0.0.1:14443","dir":"out","hex":"1603010..."}
//! {"t":0.020,"conn":"control","peer":"127.0.0.1:14443","dir":"in","hex":"160303..."}
//! {"t":0.900,"conn":"router-1","peer":"10.0.0.5:443","event":"error","detail":"read: ..."}
//! ```
//!
//! * `t`: seconds since the recorder was created, to the millisecond.
//! * `conn`: `control` (the connection to the relay; `control-2`... if there is another one) or
//!   `router-1`, `router-2`... (the routed connections, in the order they were opened).
//! * `dir`: `out` is what we sent, `in` is what we received. `hex` is those bytes.
//! * `event` is `connect`, `eof` (the peer closed its side), `shutdown` (we closed ours),
//!   `close` (our end was dropped) or `error`; `detail` says more.
//!
//! # What is in it
//!
//! **No secrets that an eavesdropper on the network would not see too.** The handshake of TLS 1.2
//! is in the clear: the file holds our client certificate (public: it holds our public key and
//! name, not the private key), the other side's certificate, the key-exchange public values and
//! the routing token the relay gave us (which the router sees; it is only good for one call). After
//! the TLS handshake the file only holds ciphertext, which is useless without the session keys,
//! and those are never written. The private key, the pairing code and the PACE password never
//! pass through here in the clear. Even so: the file says who talked to whom and when, so keep
//! it private, like the credentials. On Unix it is created readable by its owner only.
//!
//! # It does not change the traffic
//!
//! [`WireStream`] passes every read and write straight through to the socket and looks at the
//! bytes only after the socket has accepted or delivered them, so what is sent, in which pieces
//! and when, is exactly what it would be without the recorder.

use std::fs::File;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Which kind of connection is being opened (it decides the name in the record).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnKind {
    /// The control connection to the vendor's relay.
    Control,
    /// A routed connection to a router (and through it the controller).
    Router,
}

struct Shared {
    path: PathBuf,
    file: Mutex<File>,
    start: Instant,
    controls: AtomicU32,
    routers: AtomicU32,
}

/// The recording file. Cheap to clone; all clones write to the same file. See the
/// [module documentation](self).
#[derive(Clone)]
pub struct WireRecorder {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for WireRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireRecorder")
            .field("path", &self.shared.path)
            .finish()
    }
}

impl WireRecorder {
    /// Create the file. It must not exist yet: a record of an earlier run is evidence and is never
    /// overwritten. On Unix the file is private to its owner (mode 0600).
    pub fn create(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                io::Error::new(
                    e.kind(),
                    format!(
                        "{} exists already; a record is never overwritten, choose another name",
                        path.display()
                    ),
                )
            } else {
                e
            }
        })?;
        let recorder = Self {
            shared: Arc::new(Shared {
                path: path.to_owned(),
                file: Mutex::new(file),
                start: Instant::now(),
                controls: AtomicU32::new(0),
                routers: AtomicU32::new(0),
            }),
        };
        recorder.line(
            "recorder",
            "",
            r#""event":"start","detail":"danfoss-link wire record, format 1""#,
        );
        Ok(recorder)
    }

    /// Where the file is.
    pub fn path(&self) -> &Path {
        &self.shared.path
    }

    /// The name the next connection of this kind gets in the record.
    pub fn name_for(&self, kind: ConnKind) -> String {
        match kind {
            ConnKind::Control => match self.shared.controls.fetch_add(1, Ordering::Relaxed) {
                0 => "control".to_owned(),
                n => format!("control-{}", n + 1),
            },
            ConnKind::Router => {
                format!(
                    "router-{}",
                    self.shared.routers.fetch_add(1, Ordering::Relaxed) + 1
                )
            }
        }
    }

    /// Record a connection that is now open, and return the stream that records its bytes.
    pub fn wrap(&self, tcp: TcpStream, name: &str) -> WireStream {
        let peer = tcp
            .peer_addr()
            .map_or_else(|_| "?".to_owned(), |a| a.to_string());
        let rec = ConnRecord {
            recorder: self.clone(),
            conn: name.to_owned(),
            peer,
        };
        rec.event("connect", "");
        WireStream {
            tcp,
            rec: Some(rec),
        }
    }

    /// Record that a connection could not be opened.
    pub fn connect_failed(&self, name: &str, target: &str, why: &str) {
        self.line(
            name,
            target,
            &format!(
                r#""event":"error","detail":{}"#,
                json_string(&format!("TCP connect failed: {why}"))
            ),
        );
    }

    /// Write one line now. `rest` is the part after `peer`.
    fn line(&self, conn: &str, peer: &str, rest: &str) {
        let millis = self.shared.start.elapsed().as_millis();
        let line = format!(
            "{{\"t\":{}.{:03},\"conn\":{},\"peer\":{},{}}}\n",
            millis / 1000,
            millis % 1000,
            json_string(conn),
            json_string(peer),
            rest
        );
        let mut file = self
            .shared
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // `File` is not buffered, so this is in the operating system when it returns. A failing
        // disk must not break the connection being recorded: say so once and carry on.
        if let Err(e) = file.write_all(line.as_bytes()) {
            tracing::warn!(
                "the wire record {} cannot be written: {e}",
                self.shared.path.display()
            );
        }
    }
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).expect("a string is always JSON")
}

/// What one connection writes to the record.
struct ConnRecord {
    recorder: WireRecorder,
    conn: String,
    peer: String,
}

impl ConnRecord {
    fn event(&self, event: &str, detail: &str) {
        self.recorder.line(
            &self.conn,
            &self.peer,
            &format!(
                r#""event":{},"detail":{}"#,
                json_string(event),
                json_string(detail)
            ),
        );
    }

    fn data(&self, dir: &str, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.recorder.line(
            &self.conn,
            &self.peer,
            &format!(r#""dir":"{dir}","hex":"{}""#, hex::encode(bytes)),
        );
    }
}

/// A TCP connection that, if a recorder was given, records what passes through it. Without one it
/// is a plain [`TcpStream`].
pub struct WireStream {
    tcp: TcpStream,
    rec: Option<ConnRecord>,
}

impl WireStream {
    /// A stream that records nothing.
    pub fn plain(tcp: TcpStream) -> Self {
        Self { tcp, rec: None }
    }

    /// The address of the other end.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.tcp.peer_addr()
    }
}

impl Drop for WireStream {
    fn drop(&mut self) {
        if let Some(rec) = &self.rec {
            rec.event("close", "our end of the connection was dropped");
        }
    }
}

impl AsyncRead for WireStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let had_room = buf.remaining() > 0;
        let this = &mut *self;
        let r = Pin::new(&mut this.tcp).poll_read(cx, buf);
        if let Some(rec) = &this.rec {
            match &r {
                Poll::Ready(Ok(())) => {
                    let new = &buf.filled()[before..];
                    if !new.is_empty() {
                        rec.data("in", new);
                    } else if had_room {
                        rec.event("eof", "the peer closed its side of the connection");
                    }
                }
                Poll::Ready(Err(e)) => rec.event("error", &format!("read: {e}")),
                Poll::Pending => {}
            }
        }
        r
    }
}

impl AsyncWrite for WireStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let r = Pin::new(&mut this.tcp).poll_write(cx, buf);
        if let Some(rec) = &this.rec {
            match &r {
                Poll::Ready(Ok(n)) => rec.data("out", &buf[..*n]),
                Poll::Ready(Err(e)) => rec.event("error", &format!("write: {e}")),
                Poll::Pending => {}
            }
        }
        r
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let r = Pin::new(&mut this.tcp).poll_write_vectored(cx, bufs);
        if let Some(rec) = &this.rec {
            match &r {
                Poll::Ready(Ok(n)) => {
                    let mut left = *n;
                    for b in bufs {
                        let take = left.min(b.len());
                        rec.data("out", &b[..take]);
                        left -= take;
                    }
                }
                Poll::Ready(Err(e)) => rec.event("error", &format!("write: {e}")),
                Poll::Pending => {}
            }
        }
        r
    }

    fn is_write_vectored(&self) -> bool {
        self.tcp.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let r = Pin::new(&mut this.tcp).poll_shutdown(cx);
        if let (Some(rec), Poll::Ready(result)) = (&this.rec, &r) {
            match result {
                Ok(()) => rec.event("shutdown", "we closed our side of the connection"),
                Err(e) => rec.event("error", &format!("shutdown: {e}")),
            }
        }
        r
    }
}

/// Open a TCP connection to `host:port` (limited by `limit`), recorded if there is a recorder.
/// The error is a sentence.
pub(crate) async fn tcp_connect(
    host: &str,
    port: u16,
    limit: Duration,
    recorder: Option<(&WireRecorder, ConnKind)>,
) -> Result<WireStream, String> {
    let result = match timeout(limit, TcpStream::connect((host, port))).await {
        Err(_) => Err("the connection attempt timed out".to_owned()),
        Ok(Err(e)) => Err(format!("cannot connect: {e}")),
        Ok(Ok(s)) => {
            let _ = s.set_nodelay(true);
            Ok(s)
        }
    };
    match (result, recorder) {
        (Ok(tcp), Some((rec, kind))) => Ok(rec.wrap(tcp, &rec.name_for(kind))),
        (Ok(tcp), None) => Ok(WireStream::plain(tcp)),
        (Err(e), Some((rec, kind))) => {
            rec.connect_failed(&rec.name_for(kind), &format!("{host}:{port}"), &e);
            Err(e)
        }
        (Err(e), None) => Err(e),
    }
}
