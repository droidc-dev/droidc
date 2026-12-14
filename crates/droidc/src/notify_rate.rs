//! Keeps `notify` lines under Android's posting budget (design/live-notifications.md, section 9).
//!
//! At most one `notify` per key per second, the last one winning, with two exceptions that go at
//! once: a key's first line, and a change of state (progress starting, ending, reaching 100 %, or
//! turning to an error). A progress update that moved by less than one percent is dropped.

use crate::notifications::{Notification, ProgressState};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The shortest time between two lines for one key.
pub const MIN_GAP: Duration = Duration::from_secs(1);
/// Keys remembered at most; the longest quiet ones go first.
const MAX_KEYS: usize = 512;

struct Entry {
    sent_at: Instant,
    sent: Notification,
    held: Option<Notification>,
}

/// Decides when each `notify` line goes out.
#[derive(Default)]
pub struct Coalescer {
    keys: HashMap<String, Entry>,
}

/// The progress bar's phase, for spotting a change of state.
fn phase(n: &Notification) -> (u8, bool) {
    match &n.progress {
        None => (0, false),
        Some(p) => (
            match p.state {
                ProgressState::Normal => 1,
                ProgressState::Paused => 2,
                ProgressState::Error => 3,
            },
            p.value.is_none(),
        ),
    }
}

fn finished(n: &Notification) -> bool {
    n.progress.as_ref().is_some_and(|p| p.value == Some(100))
}

/// Whether going from `old` to `new` is a state change that must not wait.
fn urgent(old: &Notification, new: &Notification) -> bool {
    phase(old) != phase(new) || finished(old) != finished(new)
}

/// `new` says nothing `old` didn't, apart from progress that moved by less than one percent.
fn same_as(old: &Notification, new: &Notification) -> bool {
    let (Some(o), Some(n)) = (&old.progress, &new.progress) else {
        return old == new;
    };
    if phase(old) != phase(new) {
        return false;
    }
    if let (Some(a), Some(b)) = (o.value, n.value) {
        if a.abs_diff(b) >= 1 {
            return false;
        }
    }
    let mut n2 = new.clone();
    n2.progress.clone_from(&old.progress);
    *old == n2
}

impl Coalescer {
    /// A notification arrived. Returns it when it should go to the host now; otherwise it is held (and
    /// replaces any earlier one held) for [`Coalescer::due`], or dropped as a repeat.
    pub fn offer(&mut self, n: Notification, now: Instant) -> Option<Notification> {
        if let Some(e) = self.keys.get_mut(&n.key) {
            if same_as(&e.sent, &n) {
                e.held = None;
                return None;
            }
            if !urgent(&e.sent, &n) && now.saturating_duration_since(e.sent_at) < MIN_GAP {
                e.held = Some(n);
                return None;
            }
            e.sent_at = now;
            e.sent = n.clone();
            e.held = None;
            return Some(n);
        }
        if self.keys.len() >= MAX_KEYS {
            self.make_room();
        }
        self.keys.insert(
            n.key.clone(),
            Entry {
                sent_at: now,
                sent: n.clone(),
                held: None,
            },
        );
        Some(n)
    }

    /// Held notifications whose second is up, oldest first.
    pub fn due(&mut self, now: Instant) -> Vec<Notification> {
        let mut out = Vec::new();
        for e in self.keys.values_mut() {
            if now.saturating_duration_since(e.sent_at) < MIN_GAP {
                continue;
            }
            if let Some(h) = e.held.take() {
                if !same_as(&e.sent, &h) {
                    out.push((e.sent_at, h.clone()));
                    e.sent_at = now;
                    e.sent = h;
                }
            }
        }
        out.sort_by_key(|(at, _)| *at);
        out.into_iter().map(|(_, n)| n).collect()
    }

    /// How long until something held is due, if anything is held.
    pub fn next_due(&self, now: Instant) -> Option<Duration> {
        self.keys
            .values()
            .filter(|e| e.held.is_some())
            .map(|e| (e.sent_at + MIN_GAP).saturating_duration_since(now))
            .min()
    }

    /// The notification went away: forget it, and whatever was held for it.
    pub fn close(&mut self, key: &str) {
        self.keys.remove(key);
    }

    /// Drops the keys with nothing held, longest quiet first, until there is room.
    fn make_room(&mut self) {
        let mut quiet: Vec<(Instant, String)> = self
            .keys
            .iter()
            .filter(|(_, e)| e.held.is_none())
            .map(|(k, e)| (e.sent_at, k.clone()))
            .collect();
        quiet.sort();
        let count = quiet.len().min(MAX_KEYS / 4 + 1);
        for (_, k) in quiet.into_iter().take(count) {
            self.keys.remove(&k);
        }
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::Progress;

    fn note(key: &str, body: &str, progress: Option<(Option<u8>, ProgressState)>) -> Notification {
        let mut n = Notification::new(key, "T");
        n.body = body.into();
        n.progress = progress.map(|(value, state)| Progress { value, state });
        n
    }

    fn pct(key: &str, v: u8) -> Notification {
        note(key, "", Some((Some(v), ProgressState::Normal)))
    }

    #[test]
    fn the_first_line_for_a_key_goes_at_once() {
        let mut c = Coalescer::default();
        let t = Instant::now();
        assert!(c.offer(note("a", "1", None), t).is_some());
        assert!(c.offer(note("b", "1", None), t).is_some());
    }

    #[test]
    fn a_hundred_updates_in_a_second_make_at_most_two_lines() {
        let mut c = Coalescer::default();
        let t = Instant::now();
        let mut lines = 0;
        for i in 0..100 {
            let at = t + Duration::from_millis(i * 9);
            lines += usize::from(c.offer(note("a", &i.to_string(), None), at).is_some());
        }
        lines += c.due(t + Duration::from_millis(999)).len();
        assert_eq!(lines, 1, "the first goes, the rest wait out the second");
        let due = c.due(t + MIN_GAP);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].body, "99", "the last one wins");
        assert!(c.due(t + MIN_GAP * 3).is_empty());
    }

    #[test]
    fn the_second_is_measured_from_the_last_line_sent() {
        let mut c = Coalescer::default();
        let t = Instant::now();
        assert!(c.offer(note("a", "1", None), t).is_some());
        let just_short = t + MIN_GAP - Duration::from_millis(1);
        assert!(c.offer(note("a", "2", None), just_short).is_none());
        assert!(c.due(just_short).is_empty());
        assert_eq!(c.next_due(just_short), Some(Duration::from_millis(1)));
        // Exactly a second later it goes, straight from offer too.
        let mut d = Coalescer::default();
        assert!(d.offer(note("a", "1", None), t).is_some());
        assert!(d.offer(note("a", "2", None), t + MIN_GAP).is_some());
        assert_eq!(c.due(t + MIN_GAP).len(), 1);
        assert_eq!(c.next_due(t + MIN_GAP), None);
    }

    #[test]
    fn progress_moves_under_one_percent_are_dropped() {
        let mut c = Coalescer::default();
        let t = Instant::now();
        assert!(c.offer(pct("a", 10), t).is_some());
        // The same value again, even long after.
        assert!(c.offer(pct("a", 10), t + MIN_GAP * 5).is_none());
        assert!(c.due(t + MIN_GAP * 6).is_empty());
        // One percent later is news, once its second is up.
        assert!(c.offer(pct("a", 11), t + MIN_GAP * 6).is_some());
        // A new value held, then the progress comes back to what was sent: nothing to say.
        assert!(c.offer(pct("a", 15), t + MIN_GAP * 6).is_none());
        assert!(c.offer(pct("a", 11), t + MIN_GAP * 6).is_none());
        assert!(c.due(t + MIN_GAP * 8).is_empty());
    }

    #[test]
    fn other_changes_with_the_same_progress_are_news() {
        let mut c = Coalescer::default();
        let t = Instant::now();
        let mut a = pct("a", 10);
        assert!(c.offer(a.clone(), t).is_some());
        a.body = "now with text".into();
        assert!(c.offer(a, t + MIN_GAP).is_some());
    }

    #[test]
    fn a_change_of_state_never_waits() {
        let mut c = Coalescer::default();
        let t = Instant::now();
        assert!(c.offer(pct("a", 50), t).is_some());
        // Reaching 100 %.
        assert!(c.offer(pct("a", 100), t).is_some());
        // Leaving it again (a new run on the same key).
        assert!(c.offer(pct("a", 1), t).is_some());
        // An error.
        let err = note("a", "", Some((Some(1), ProgressState::Error)));
        assert!(c.offer(err, t).is_some());
        // Paused.
        let paused = note("a", "", Some((Some(1), ProgressState::Paused)));
        assert!(c.offer(paused, t).is_some());
        // Indeterminate, and back.
        let indet = note("a", "", Some((None, ProgressState::Normal)));
        assert!(c.offer(indet, t).is_some());
        assert!(c.offer(pct("a", 2), t).is_some());
        // Progress ending without 100 %.
        assert!(c.offer(note("a", "done", None), t).is_some());
        // And starting.
        assert!(c.offer(pct("a", 3), t).is_some());
        // An ordinary step inside the second is held.
        assert!(c.offer(pct("a", 4), t).is_none());
    }

    #[test]
    fn a_state_change_replaces_what_was_held() {
        let mut c = Coalescer::default();
        let t = Instant::now();
        assert!(c.offer(pct("a", 10), t).is_some());
        assert!(c.offer(pct("a", 20), t).is_none());
        let done = c.offer(pct("a", 100), t).unwrap();
        assert_eq!(done.progress.unwrap().value, Some(100));
        assert!(c.due(t + MIN_GAP * 2).is_empty(), "nothing stale is left");
    }

    #[test]
    fn closing_cancels_what_was_held() {
        let mut c = Coalescer::default();
        let t = Instant::now();
        assert!(c.offer(note("a", "1", None), t).is_some());
        assert!(c.offer(note("a", "2", None), t).is_none());
        assert_eq!(c.len(), 1);
        c.close("a");
        assert!(c.is_empty());
        assert!(c.due(t + MIN_GAP * 2).is_empty());
        assert_eq!(c.next_due(t), None);
        // A later notification under the key is a new one.
        assert!(c.offer(note("a", "3", None), t + MIN_GAP * 2).is_some());
    }

    #[test]
    fn keys_are_independent_and_due_lines_come_oldest_first() {
        let mut c = Coalescer::default();
        let t = Instant::now();
        assert!(c
            .offer(note("late", "1", None), t + Duration::from_millis(300))
            .is_some());
        assert!(c.offer(note("early", "1", None), t).is_some());
        assert!(c
            .offer(note("late", "2", None), t + Duration::from_millis(400))
            .is_none());
        assert!(c
            .offer(note("early", "2", None), t + Duration::from_millis(400))
            .is_none());
        let due = c.due(t + Duration::from_millis(1400));
        let keys: Vec<_> = due.iter().map(|n| n.key.as_str()).collect();
        assert_eq!(keys, ["early", "late"]);
        assert_eq!(due[0].body, "2");
    }

    #[test]
    fn the_key_table_is_bounded() {
        let mut c = Coalescer::default();
        let t = Instant::now();
        for i in 0..(MAX_KEYS * 3) {
            let at = t + Duration::from_millis(u64::try_from(i).unwrap());
            c.offer(note(&format!("k{i}"), "", None), at);
        }
        assert!(c.len() <= MAX_KEYS, "{}", c.len());
        // A key with something held is kept while others go.
        let mut c = Coalescer::default();
        c.offer(note("held", "1", None), t);
        c.offer(note("held", "2", None), t);
        for i in 0..(MAX_KEYS * 2) {
            c.offer(note(&format!("k{i}"), "", None), t + Duration::from_secs(1));
        }
        assert!(c
            .due(t + Duration::from_secs(2))
            .iter()
            .any(|n| n.key == "held"));
    }
}
