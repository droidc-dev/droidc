//! A session's states, and the order OpenXR lets them come in.

use crate::proto::Target;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Ready,
    Synchronized,
    Visible,
    Focused,
    Stopping,
    LossPending,
    Exiting,
}

/// Where a session is, and where the host and the app want it.
#[derive(Debug)]
pub struct Life {
    pub state: State,
    /// Between the app's `xrBeginSession` and its `xrEndSession`.
    pub running: bool,
    /// What the host last asked for; `None` until the user has answered.
    pub target: Option<Target>,
}

impl Default for Life {
    fn default() -> Self {
        Life {
            state: State::Idle,
            running: false,
            target: None,
        }
    }
}

impl Life {
    /// The states to tell the app about now, in order: one legal step at a time toward the
    /// target, stopping where the app has to act first (begin after `Ready`, end after `Stopping`).
    pub fn step(&mut self) -> Vec<State> {
        let mut told = Vec::new();
        while let Some(target) = self.target {
            let next = match (self.state, target) {
                (State::Idle, Target::Exit) => State::Exiting,
                (State::Idle, _) => State::Ready,
                // The user changed their mind before the app began: there is no way back from Ready.
                (State::Ready, Target::Exit) if !self.running => State::LossPending,
                (State::Ready, _) if self.running => State::Synchronized,
                (State::Synchronized, Target::Visible | Target::Focused) => State::Visible,
                (State::Synchronized, Target::Exit) => State::Stopping,
                (State::Visible, Target::Focused) => State::Focused,
                (State::Visible, Target::Hidden | Target::Exit) => State::Synchronized,
                (State::Focused, Target::Hidden | Target::Visible | Target::Exit) => State::Visible,
                (State::Stopping, _) if !self.running => State::Idle,
                _ => break,
            };
            self.state = next;
            told.push(next);
            if matches!(next, State::Exiting | State::LossPending) {
                break;
            }
        }
        told
    }

    /// Whether the app's frames reach the display.
    pub fn shown(&self) -> bool {
        matches!(self.state, State::Visible | State::Focused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use State::*;

    fn wanting(target: Target) -> Life {
        Life {
            target: Some(target),
            ..Life::default()
        }
    }

    #[test]
    fn nothing_moves_until_the_user_has_answered() {
        let mut l = Life::default();
        assert_eq!(l.step(), []);
    }

    #[test]
    fn a_session_the_user_starts_climbs_to_focused_and_back_down() {
        let mut l = wanting(Target::Focused);
        // The app has to begin before anything is shown.
        assert_eq!(l.step(), [Ready]);
        assert_eq!(l.step(), []);
        l.running = true;
        assert_eq!(l.step(), [Synchronized, Visible, Focused]);
        assert!(l.shown());
        // Selkie's controls come up: still drawn, no longer focused.
        l.target = Some(Target::Visible);
        assert_eq!(l.step(), [Visible]);
        // Back to panels, keep it running.
        l.target = Some(Target::Hidden);
        assert_eq!(l.step(), [Synchronized]);
        assert!(!l.shown());
        l.target = Some(Target::Focused);
        assert_eq!(l.step(), [Visible, Focused]);
        // Stop: down to Stopping, then it is the app's turn to end the session.
        l.target = Some(Target::Exit);
        assert_eq!(l.step(), [Visible, Synchronized, Stopping]);
        assert_eq!(l.step(), []);
        l.running = false;
        assert_eq!(l.step(), [Idle, Exiting]);
        assert_eq!(l.step(), []);
    }

    #[test]
    fn a_refused_session_exits_from_idle() {
        let mut l = wanting(Target::Exit);
        assert_eq!(l.step(), [Exiting]);
        assert_eq!(l.step(), []);
    }

    #[test]
    fn stopping_before_the_app_began_is_a_loss() {
        let mut l = wanting(Target::Hidden);
        assert_eq!(l.step(), [Ready]);
        l.target = Some(Target::Exit);
        assert_eq!(l.step(), [LossPending]);
        assert_eq!(l.step(), []);
    }

    #[test]
    fn hidden_runs_without_being_shown() {
        let mut l = wanting(Target::Hidden);
        l.step();
        l.running = true;
        assert_eq!(l.step(), [Synchronized]);
        assert!(!l.shown());
    }
}
