//! A read-only walk over the controller's REST interface that saves what it answers.
//!
//! Used by the `survey` example. It records what the controller says to
//! every `GET` that the reference integration and the app are known to use.
//!
//! **It can only read.** The walk talks to the controller through one function, `Walk::get`,
//! which takes a path and nothing else and calls [`Client::get_raw`], which can only send a `GET`
//! without a body. The client is also required to be read-only ([`Walk::new`] refuses any other),
//! so [`Client::request`] would refuse a write too. A path given by the user is checked by
//! [`check_path`] (it must be under `/api/`, plain characters only).
//!
//! **What it does:**
//!
//! 1. the fixed documented paths ([`DOCUMENTED`]);
//! 2. per-id paths found in those answers (`/api/rooms/{id}` for each room);
//! 3. fixed paths that are only guesses ([`SPECULATIVE`]: the app has no request for them, or they
//!    are only known from a `PATCH`/`PUT`; a `GET` on them is harmless and shows what exists);
//! 4. per-id guesses (`/api/onoffdevices/{id}`, `/api/alarms/{id}`);
//! 5. the extra paths the user gave.
//!
//! One request at a time, a pause between requests, a limit on how many. An error status or a
//! message that is not JSON for one path is recorded and the walk goes on. When the connection
//! is lost (the client has already tried once with a fresh tunnel) the walk stops and says how
//! far it got.
//!
//! **What it saves** in the output directory, for request number `NNN`:
//!
//! * `NNN-<path>.json`: method, path, kind, status, headers, `cc_time`, elapsed time, size, and the
//!   body parsed as JSON;
//! * `NNN-<path>.raw`: the controller's message **exactly as received** (the JSON envelope, whose
//!   `content` is the body);
//! * `index.json`: every request in order with status and size.
//!
//! The files hold the controller's values (names, Wi-Fi, ...); they are not meant for a
//! log. What is printed on the terminal is only [`shape`](crate::shape::shape()).

use crate::client::{Client, RawAnswer};
use crate::error::Error;
use crate::shape::shape;
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Paths the reference integration reads with a `GET` (see this repository's `docs/protocol.md`).
pub const DOCUMENTED: &[&str] = &[
    "/api/system/info",
    "/api/system/status",
    "/api/system/apiversions",
    "/api/rooms",
    "/api/modes",
    "/api/alarms",
    "/api/onoffdevices",
    "/api/settings/temperature",
];

/// Paths that exist for a write (or are named in the app) but whose `GET` nobody has documented.
/// A `GET` is harmless; the answer (or a 404/405) tells what is there. Deliberately **not** here:
/// `/api/system/updatesoftware`, whose `GET` might do something (give it with `--path` if wanted).
pub const SPECULATIVE: &[&str] = &[
    "/api/zones",
    "/api/zones/living",
    "/api/modes/athome",
    "/api/modes/vacation",
    "/api/modes/pause",
    "/api/modes/boost",
    "/api/settings",
];

/// The most ids taken from one answer (a safety net; the request limit applies too).
const MAX_DISCOVERED: usize = 200;

/// Why a request is in the walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A path the reference reads.
    Documented,
    /// A path we only guess exists.
    Speculative,
    /// A path the user asked for.
    Extra,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Documented => "documented",
            Kind::Speculative => "speculative",
            Kind::Extra => "extra",
        }
    }
}

/// Settings of a walk.
#[derive(Debug, Clone)]
pub struct Options {
    /// Wait this long between two requests.
    pub pause: Duration,
    /// Send at most this many requests (the client's own retry of a dead tunnel is not counted).
    pub max_requests: usize,
    /// Visit only [`extra_paths`](Self::extra_paths).
    pub only_extra: bool,
    /// More paths to `GET`, checked by [`check_path`].
    pub extra_paths: Vec<String>,
    /// Replace the survey files already in the directory.
    pub overwrite: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            pause: Duration::from_millis(400),
            max_requests: 150,
            only_extra: false,
            extra_paths: Vec::new(),
            overwrite: false,
        }
    }
}

/// One line of `index.json`, and what the terminal shows (with [`shape`](Self::shape)).
#[derive(Debug, Clone)]
pub struct Visit {
    pub seq: usize,
    pub path: String,
    pub kind: Kind,
    /// The status the controller reported; `None` if there was no usable answer.
    pub status: Option<i64>,
    /// Bytes of the controller's message (0 if none came).
    pub size: usize,
    pub elapsed_ms: u128,
    /// A fresh tunnel was opened for this request.
    pub reconnected: bool,
    /// The body was JSON (an absent body is not).
    pub body_is_json: bool,
    /// What went wrong, if the request has no usable answer.
    pub error: Option<String>,
    /// The shape of the body: keys and types, no values ([`crate::shape`]).
    pub shape: String,
    /// The files written, relative to the directory.
    pub files: Vec<String>,
}

/// How a walk ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every planned path was visited.
    Finished,
    /// The request limit was reached; `unvisited` paths were planned and left out.
    CapReached { unvisited: usize },
    /// The connection was lost and could not be re-opened; what is left was not visited.
    Stopped { why: String, unvisited: usize },
}

/// What a walk did.
#[derive(Debug, Clone)]
pub struct Report {
    pub visits: Vec<Visit>,
    pub outcome: Outcome,
}

/// Is this an acceptable extra path? Under `/api/`, plain characters, no `..`, no query.
pub fn check_path(path: &str) -> Result<(), String> {
    if !path.starts_with("/api/") {
        return Err(format!("{path:?} does not start with /api/"));
    }
    if path.len() > 200 {
        return Err("a path longer than 200 characters".into());
    }
    if path.contains("..") || path.contains("//") {
        return Err(format!("{path:?} has .. or //"));
    }
    if !path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'))
    {
        return Err(format!(
            "{path:?} has a character other than letters, digits, / _ - ."
        ));
    }
    Ok(())
}

/// Does the directory already hold survey files?
pub fn has_survey_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    if !dir.exists() {
        return Ok(found);
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if is_survey_file(&entry.file_name().to_string_lossy()) {
            found.push(entry.path());
        }
    }
    Ok(found)
}

fn is_survey_file(name: &str) -> bool {
    if name == "index.json" {
        return true;
    }
    let b = name.as_bytes();
    b.len() > 5
        && b[..3].iter().all(u8::is_ascii_digit)
        && b[3] == b'-'
        && (name.ends_with(".json") || name.ends_with(".raw"))
}

/// Make the directory ready: create it, refuse if it has survey files (unless `overwrite`, which
/// deletes exactly those files and nothing else).
pub fn prepare_dir(dir: &Path, overwrite: bool) -> Result<(), String> {
    let existing =
        has_survey_files(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    if !existing.is_empty() {
        if !overwrite {
            return Err(format!(
                "{} already holds {} survey file(s); use --overwrite to replace them, or another directory",
                dir.display(),
                existing.len()
            ));
        }
        for f in existing {
            std::fs::remove_file(&f).map_err(|e| format!("cannot remove {}: {e}", f.display()))?;
        }
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

fn slug(path: &str) -> String {
    let s: String = path
        .trim_matches('/')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let s = s.trim_matches('-');
    if s.is_empty() {
        "root".into()
    } else {
        s.into()
    }
}

struct Planned {
    path: String,
    kind: Kind,
}

/// A running walk.
pub struct Walk {
    client: Client,
    dir: PathBuf,
    options: Options,
    visits: Vec<Visit>,
    seen: HashSet<String>,
    per_id_documented: Vec<String>,
    per_id_speculative: Vec<String>,
}

impl Walk {
    /// A walk over `client`, saving into `dir` (which must exist; see [`prepare_dir`]).
    /// The client must be read-only.
    pub fn new(client: Client, dir: PathBuf, options: Options) -> Result<Self, String> {
        if !client.is_read_only() {
            return Err("the survey needs a read-only client".into());
        }
        for p in &options.extra_paths {
            check_path(p)?;
        }
        Ok(Self {
            client,
            dir,
            options,
            visits: Vec::new(),
            seen: HashSet::new(),
            per_id_documented: Vec::new(),
            per_id_speculative: Vec::new(),
        })
    }

    /// **The only place a request leaves this module**: a path in, an answer out, through
    /// [`Client::get_raw`], which sends a `GET` without a body and nothing else.
    async fn get(&mut self, path: &str) -> Result<RawAnswer, Error> {
        self.client.get_raw(path).await
    }

    /// Run the walk. `progress` is called after every request, in order.
    pub async fn run(mut self, mut progress: impl FnMut(&Visit)) -> (Report, Client) {
        let mut stopped: Option<String> = None;
        let mut capped = false;
        let mut stages: VecDeque<u8> = if self.options.only_extra {
            VecDeque::from([5])
        } else {
            VecDeque::from([1, 2, 3, 4, 5])
        };
        let mut leftover = 0usize;
        'stages: while let Some(stage) = stages.pop_front() {
            let mut queue: VecDeque<Planned> = match stage {
                1 => DOCUMENTED
                    .iter()
                    .map(|p| planned(p, Kind::Documented))
                    .collect(),
                2 => std::mem::take(&mut self.per_id_documented)
                    .into_iter()
                    .map(|p| Planned {
                        path: p,
                        kind: Kind::Documented,
                    })
                    .collect(),
                3 => SPECULATIVE
                    .iter()
                    .map(|p| planned(p, Kind::Speculative))
                    .collect(),
                4 => std::mem::take(&mut self.per_id_speculative)
                    .into_iter()
                    .map(|p| Planned {
                        path: p,
                        kind: Kind::Speculative,
                    })
                    .collect(),
                _ => self
                    .options
                    .extra_paths
                    .iter()
                    .map(|p| planned(p, Kind::Extra))
                    .collect(),
            };
            while let Some(item) = queue.pop_front() {
                if !self.seen.insert(item.path.clone()) {
                    continue;
                }
                if self.visits.len() >= self.options.max_requests {
                    capped = true;
                    leftover = 1 + queue.len() + self.later(&stages);
                    break 'stages;
                }
                if !self.visits.is_empty() {
                    tokio::time::sleep(self.options.pause).await;
                }
                let (visit, content, lost) = self.visit_one(&item).await;
                if lost {
                    stopped = visit.error.clone();
                }
                if let Some(content) = &content {
                    self.discover(&item.path, visit.status, content);
                }
                progress(&visit);
                self.visits.push(visit);
                self.write_index();
                if lost {
                    leftover = queue.len() + self.later(&stages);
                    break 'stages;
                }
            }
        }
        let outcome = if let Some(why) = stopped {
            Outcome::Stopped {
                why,
                unvisited: leftover,
            }
        } else if capped {
            Outcome::CapReached {
                unvisited: leftover,
            }
        } else {
            Outcome::Finished
        };
        self.write_index();
        (
            Report {
                visits: self.visits,
                outcome,
            },
            self.client,
        )
    }

    /// How many paths the steps still to come would visit, as far as known now.
    fn later(&self, stages: &VecDeque<u8>) -> usize {
        self.per_id_documented.len()
            + self.per_id_speculative.len()
            + stages
                .iter()
                .map(|s| match s {
                    3 => SPECULATIVE.len(),
                    5 => self.options.extra_paths.len(),
                    _ => 0,
                })
                .sum::<usize>()
    }

    /// Ask for one path, save the files, and return the visit, the parsed body, and whether the
    /// connection is lost (no answer and not just a malformed one).
    async fn visit_one(&mut self, item: &Planned) -> (Visit, Option<Value>, bool) {
        let seq = self.visits.len() + 1;
        let tunnels_before = self.client.tunnels_opened();
        let started = Instant::now();
        let answer = self.get(&item.path).await;
        let elapsed_ms = started.elapsed().as_millis();
        let reconnected = self.client.tunnels_opened() != tunnels_before;
        let base = format!("{seq:03}-{}", slug(&item.path));
        let mut visit = Visit {
            seq,
            path: item.path.clone(),
            kind: item.kind,
            status: None,
            size: 0,
            elapsed_ms,
            reconnected,
            body_is_json: false,
            error: None,
            shape: String::new(),
            files: Vec::new(),
        };
        let mut meta = json!({
            "method": "GET",
            "path": item.path,
            "kind": item.kind.as_str(),
            "elapsed_ms": elapsed_ms as u64,
            "reconnected": reconnected,
        });
        let mut lost = false;
        let content = match answer {
            Ok(a) => {
                let envelope = a.envelope();
                let data = envelope
                    .as_ref()
                    .and_then(|e| e.get("data"))
                    .and_then(|d| d.get("data"));
                visit.status = a.status;
                visit.size = a.frame.len();
                visit.body_is_json = a.content.is_some();
                visit.shape = match &a.content {
                    Some(c) => shape(c),
                    None => "(no body)".into(),
                };
                meta["status"] = json!(a.status);
                meta["size_bytes"] = json!(a.frame.len());
                meta["envelope_repaired"] = json!(a.repaired);
                meta["cc_time"] = envelope
                    .as_ref()
                    .and_then(|e| e.get("cc_time"))
                    .cloned()
                    .unwrap_or(Value::Null);
                meta["status_description"] = data
                    .and_then(|d| d.get("statusDescription"))
                    .cloned()
                    .unwrap_or(Value::Null);
                meta["headers"] = data
                    .and_then(|d| d.get("headers"))
                    .cloned()
                    .unwrap_or(Value::Null);
                meta["body"] = a.content.clone().unwrap_or(Value::Null);
                meta["body_present"] = json!(a.content.is_some());
                let raw_name = format!("{base}.raw");
                self.write_file(&raw_name, &a.frame, &mut visit);
                a.content
            }
            Err(e) => {
                let text = e.to_string();
                // Text that is not a usable message is one path's problem; anything else means
                // the connection is gone (the client has already tried a fresh tunnel once).
                lost = !matches!(e, Error::Protocol(_));
                visit.error = Some(if lost {
                    text
                } else {
                    format!("malformed answer: {text}")
                });
                meta["status"] = Value::Null;
                meta["error"] = json!(visit.error);
                None
            }
        };
        let json_name = format!("{base}.json");
        let text = serde_json::to_vec_pretty(&meta).expect("a JSON value serialises");
        self.write_file(&json_name, &text, &mut visit);
        (visit, content, lost)
    }

    fn write_file(&self, name: &str, bytes: &[u8], visit: &mut Visit) {
        match std::fs::write(self.dir.join(name), bytes) {
            Ok(()) => visit.files.push(name.to_owned()),
            Err(e) => {
                // Not fatal to the walk, but never silent.
                let note = format!("could not write {name}: {e}");
                visit.error = Some(match visit.error.take() {
                    Some(old) => format!("{old}; {note}"),
                    None => note,
                });
            }
        }
    }

    /// Plan per-id paths from what a path answered.
    fn discover(&mut self, path: &str, status: Option<i64>, content: &Value) {
        if !matches!(status, Some(200..=299)) {
            return;
        }
        let ids = |v: &Value| -> Vec<i64> {
            v.as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|i| i.get("id").and_then(Value::as_i64))
                        .filter(|id| *id >= 0)
                        .take(MAX_DISCOVERED)
                        .collect()
                })
                .unwrap_or_default()
        };
        match path {
            "/api/rooms" => self.per_id_documented.extend(
                ids(content)
                    .into_iter()
                    .map(|id| format!("/api/rooms/{id}")),
            ),
            "/api/onoffdevices" => self.per_id_speculative.extend(
                ids(content)
                    .into_iter()
                    .map(|id| format!("/api/onoffdevices/{id}")),
            ),
            "/api/alarms" => self.per_id_speculative.extend(
                ids(content)
                    .into_iter()
                    .map(|id| format!("/api/alarms/{id}")),
            ),
            _ => {}
        }
    }

    fn write_index(&self) {
        let entries: Vec<Value> = self
            .visits
            .iter()
            .map(|v| {
                json!({
                    "seq": v.seq,
                    "method": "GET",
                    "path": v.path,
                    "kind": v.kind.as_str(),
                    "status": v.status,
                    "size_bytes": v.size,
                    "elapsed_ms": v.elapsed_ms as u64,
                    "reconnected": v.reconnected,
                    "body_is_json": v.body_is_json,
                    "error": v.error,
                    "files": v.files,
                })
            })
            .collect();
        let index = json!({"requests": entries});
        let text = serde_json::to_vec_pretty(&index).expect("a JSON value serialises");
        if let Err(e) = std::fs::write(self.dir.join("index.json"), text) {
            tracing::warn!("could not write index.json: {e}");
        }
    }
}

fn planned(path: &str, kind: Kind) -> Planned {
    Planned {
        path: path.to_owned(),
        kind,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_checked() {
        for ok in [
            "/api/rooms",
            "/api/rooms/3",
            "/api/system/apiversions",
            "/api/a-b_c.d",
        ] {
            check_path(ok).unwrap();
        }
        for bad in [
            "api/rooms",
            "/rooms",
            ":8000/api/rooms",
            "/api/../x",
            "/api//x",
            "/api/rooms?x=1",
            "/api/rooms#a",
            "/api/room s",
            "/api/rooms\n",
            "/api/ä",
            "http://x/api/rooms",
        ] {
            assert!(check_path(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn survey_files_are_recognised() {
        assert!(is_survey_file("index.json"));
        assert!(is_survey_file("001-api-rooms.json"));
        assert!(is_survey_file("012-api-rooms-3.raw"));
        assert!(!is_survey_file("credentials.json"));
        assert!(!is_survey_file("notes.txt"));
        assert!(!is_survey_file("01-x.json"));
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("/api/rooms/3"), "api-rooms-3");
        assert_eq!(slug("/"), "root");
    }
}
