//! "Never two publishers": is another bridge publishing on the same topics?
//!
//! Every running bridge says `online` on `<prefix>/bridge/status` (retained), with the last will
//! `offline`, and before that writes its mark on `<prefix>/bridge/owner` (retained). While it
//! runs it sends its mark on `<prefix>/bridge/heartbeat` every [`HEARTBEAT`] (not retained). A
//! bridge that starts reads the status and the owner on a connection **without a last will**,
//! before it publishes anything:
//!
//! - The status is not `online` (or there is none): nobody else publishes. It goes ahead.
//! - The status is `online`: another bridge is running, or one ended without a last will (a
//!   broker that was restarted, a program of another kind). It publishes nothing and listens:
//!   - the status becomes `offline` (the other bridge stopped, or its last will came): it goes
//!     ahead;
//!   - a heartbeat with another mark, a state message of a room (`current`, `target`,
//!     `available`) or a live `online` on the status topic: another bridge is alive, and this one
//!     ends with an error ([`Rival::alive`]). A running bridge sends a heartbeat within
//!     [`HEARTBEAT`], so this comes within that time;
//!   - nothing but the retained status for [`WINDOW`]: the `online` is taken for a leftover, and
//!     it goes ahead.
//!
//! Only a bridge that goes ahead connects again with its last will. Once it has gone ahead it
//! never checks again: a bridge that starts after it hears its heartbeat.

use std::time::Duration;

use tokio::time::Instant;

use crate::ids::Naming;

/// How often a running bridge sends its mark on the heartbeat topic.
pub const HEARTBEAT: Duration = Duration::from_secs(30);

/// How long a retained `online` must be quiet before it is taken for a leftover: three
/// heartbeats.
pub const WINDOW: Duration = Duration::from_secs(3 * HEARTBEAT.as_secs());

/// The check before the first publish. See the module docs.
#[derive(Debug)]
pub struct Rival {
    status_topic: String,
    heartbeat_topic: String,
    /// The mark this instance will write; a heartbeat with it is not another bridge.
    own_mark: String,
    /// Another bridge seems to be there.
    waiting: bool,
    /// The last sign of it (the start, a state message, a live `online`, a heartbeat).
    last_sign: Instant,
    /// The mark of the other bridge: from its heartbeat, else from the owner topic at the start.
    other_mark: Option<String>,
    cleared: bool,
    /// Another bridge was heard while the retained `online` was being checked.
    alive: bool,
}

impl Rival {
    /// `own_mark`: what this instance writes on the owner and heartbeat topics.
    /// `retained_status` and `retained_owner`: what the broker held on the status and owner
    /// topics at the start.
    #[must_use]
    pub fn new(
        now: Instant,
        naming: &Naming,
        own_mark: &str,
        retained_status: Option<&[u8]>,
        retained_owner: Option<&[u8]>,
    ) -> Self {
        let waiting = retained_status == Some(b"online".as_slice());
        Self {
            status_topic: naming.status_topic(),
            heartbeat_topic: naming.heartbeat_topic(),
            own_mark: own_mark.to_owned(),
            waiting,
            last_sign: now,
            other_mark: retained_owner.map(|mark| String::from_utf8_lossy(mark).into_owned()),
            cleared: !waiting,
            alive: false,
        }
    }

    /// A message that was published while the bridge listened (not a retained one), before it
    /// went ahead. `parts` are the topic's parts after the prefix.
    pub fn heard(&mut self, topic: &str, parts: &[&str], payload: &[u8], now: Instant) {
        if self.cleared {
            return;
        }
        if topic == self.heartbeat_topic {
            let mark = String::from_utf8_lossy(payload);
            if mark != self.own_mark {
                self.other_mark = Some(mark.into_owned());
                self.last_sign = now;
                self.alive = true;
            }
            return;
        }
        if topic == self.status_topic {
            match payload {
                b"online" => {
                    self.waiting = true;
                    self.last_sign = now;
                    self.alive = true;
                }
                b"offline" => self.waiting = false,
                _ => {}
            }
            return;
        }
        if let [_room, "current" | "target" | "available"] = parts {
            self.last_sign = now;
            self.alive = true;
        }
    }

    /// Why the bridge waits, if it does. Once this has said `None` it always does.
    pub fn present(&mut self, now: Instant) -> Option<String> {
        if self.cleared {
            return None;
        }
        if !self.waiting || now.saturating_duration_since(self.last_sign) >= WINDOW {
            self.cleared = true;
            return None;
        }
        Some(format!(
            "{} says `online`: another bridge may publish on these topics{}; waiting for its \
             heartbeat, until it says `offline`, or until its topics have been quiet for {} s",
            self.status_topic,
            self.mark_text(),
            WINDOW
                .saturating_sub(now.saturating_duration_since(self.last_sign))
                .as_secs()
        ))
    }

    /// Why the bridge must not start: another bridge was heard publishing on these topics
    /// before this one went ahead. `None` once it has gone ahead.
    #[must_use]
    pub fn alive(&self) -> Option<String> {
        (self.alive && !self.cleared).then(|| {
            format!(
                "another bridge is running on the topics of {}{}: this one does not start. \
                 Stop the other one, or give this one another TOPIC_PREFIX",
                self.status_topic,
                self.mark_text()
            )
        })
    }

    fn mark_text(&self) -> String {
        self.other_mark
            .as_deref()
            .map_or_else(String::new, |mark| format!(" (its mark: `{mark}`)"))
    }

    /// The bridge went ahead.
    #[must_use]
    pub fn cleared(&self) -> bool {
        self.cleared
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rival(now: Instant, status: Option<&[u8]>) -> Rival {
        Rival::new(
            now,
            &Naming::default(),
            "this 00000000",
            status,
            Some(b"another"),
        )
    }

    #[test]
    fn nothing_retained_or_offline_is_free_to_go() {
        let now = Instant::now();
        assert_eq!(rival(now, None).present(now), None);
        assert_eq!(rival(now, Some(b"offline")).present(now), None);
    }

    #[test]
    fn a_retained_online_waits_and_then_is_stale() {
        let now = Instant::now();
        let mut waiting = rival(now, Some(b"online"));
        let why = waiting.present(now).expect("stands back");
        assert!(why.contains("another"), "{why}");
        assert!(
            waiting
                .present(now + WINDOW - Duration::from_secs(1))
                .is_some()
        );
        assert_eq!(waiting.present(now + WINDOW), None);
        assert!(waiting.cleared());
    }

    #[test]
    fn state_messages_of_rooms_show_another_bridge_and_offline_ends_the_wait() {
        let now = Instant::now();
        let mut waiting = rival(now, Some(b"online"));
        // Commands are not signs of a publisher.
        waiting.heard(
            "danfoss/kitchen/set",
            &["kitchen", "set"],
            b"22",
            now + Duration::from_secs(60),
        );
        assert_eq!(waiting.alive(), None);
        let later = now + Duration::from_secs(300);
        waiting.heard(
            "danfoss/kitchen/current",
            &["kitchen", "current"],
            b"20.5",
            later,
        );
        let why = waiting.alive().expect("another bridge is alive");
        assert!(
            why.contains("another") && why.contains("TOPIC_PREFIX"),
            "{why}"
        );
        assert!(waiting.present(now + WINDOW).is_some());

        let mut waiting = rival(now, Some(b"online"));
        waiting.heard(
            "danfoss/bridge/status",
            &["bridge", "status"],
            b"online",
            now,
        );
        assert!(waiting.alive().is_some(), "a live online");

        let mut waiting = rival(now, Some(b"online"));
        waiting.heard(
            "danfoss/bridge/status",
            &["bridge", "status"],
            b"offline",
            now,
        );
        assert_eq!(waiting.present(now), None);
    }

    #[test]
    fn once_gone_ahead_it_never_waits_or_refuses() {
        let now = Instant::now();
        let mut free = rival(now, None);
        assert_eq!(free.present(now), None);
        free.heard(
            "danfoss/bridge/status",
            &["bridge", "status"],
            b"online",
            now,
        );
        assert_eq!(free.present(now), None);
        assert_eq!(free.alive(), None);
    }

    #[test]
    fn a_heartbeat_with_another_mark_shows_another_bridge() {
        let now = Instant::now();
        let mut waiting = rival(now, Some(b"online"));
        waiting.heard(
            "danfoss/bridge/heartbeat",
            &["bridge", "heartbeat"],
            b"this 00000000",
            now,
        );
        assert_eq!(waiting.alive(), None, "its own mark");
        waiting.heard(
            "danfoss/bridge/heartbeat",
            &["bridge", "heartbeat"],
            b"other 12345678",
            now + Duration::from_secs(20),
        );
        let why = waiting.alive().expect("another bridge is alive");
        assert!(why.contains("other 12345678"), "{why}");
    }

    #[test]
    fn a_room_named_bridge_is_still_a_room() {
        let now = Instant::now();
        let mut waiting = rival(now, Some(b"online"));
        waiting.heard("danfoss/bridge/current", &["bridge", "current"], b"21", now);
        assert!(waiting.alive().is_some());
    }
}
