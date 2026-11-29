//! The host's input method (the Android keyboard, through Selkie's compositor) typing into the
//! session.
//!
//! Mutter's RemoteDesktop API doesn't say which guest text field has focus, so the bridge can't
//! hand the session's own text fields to the host's input method. Instead it binds the host's
//! `zwp_text_input_v3` and keeps it enabled while its window has keyboard focus. Each `done`
//! applies the pending `delete_surrounding_text` as BackSpace and Delete presses, then types the
//! `commit_string` with `NotifyKeyboardKeysym`, one keysym per character (see [`keysym`]).
//!
//! The field reports no surrounding text and no cursor rectangle, so the host's input method
//! knows it can't show composing text (Selkie then has the keyboard send each key as typed), and
//! any `preedit_string` is ignored. Mutter types a keysym only when the session's keyboard layout
//! has it (#252 covers the rest).

use super::State;
use wayland_client::protocol::wl_seat;
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self, ZwpTextInputV3},
};

/// XKB keysyms (`xkbcommon-keysyms.h`).
pub(super) const BACKSPACE: u32 = 0xff08;
pub(super) const DELETE: u32 = 0xffff;
pub(super) const RETURN: u32 = 0xff0d;

/// The most presses one `delete_surrounding_text` turns into, so a bad length can't erase a page.
const MAX_DELETE: u32 = 256;

/// The host's text input, one per host seat.
#[derive(Default)]
pub(super) struct HostTextInput {
    pub(super) manager: Option<ZwpTextInputManagerV3>,
    inputs: Vec<ZwpTextInputV3>,
    pending: Pending,
}

/// What the input method sent since the last `done`.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Pending {
    pub(super) delete_before: u32,
    pub(super) delete_after: u32,
    pub(super) commit: Option<String>,
}

impl HostTextInput {
    /// Creates the text input for `seat` (once the manager is bound).
    pub(super) fn add_seat(&mut self, seat: &wl_seat::WlSeat, qh: &QueueHandle<State>) {
        if let Some(m) = &self.manager {
            self.inputs.push(m.get_text_input(seat, qh, ()));
        }
    }
}

/// The keysym that types `c`, if any: Latin-1 as is, characters with a legacy keysym as that
/// keysym (what keymaps list, so Mutter finds them), other characters as Unicode keysyms
/// (`0x01000000 + code point`). A line break is Return; other control characters type nothing.
pub(super) fn keysym(c: char) -> Option<u32> {
    match c {
        '\n' | '\r' => return Some(RETURN),
        '\t' => return Some(0xff09),
        c if c.is_control() => return None,
        _ => {}
    }
    let k = u32::from(xkeysym::Keysym::from_char(c));
    (k != 0).then_some(k)
}

/// The keysyms to press, in order, for one `done`.
pub(super) fn keys(p: &Pending) -> Vec<u32> {
    let mut out = Vec::new();
    out.extend(std::iter::repeat_n(
        BACKSPACE,
        p.delete_before.min(MAX_DELETE) as usize,
    ));
    out.extend(std::iter::repeat_n(
        DELETE,
        p.delete_after.min(MAX_DELETE) as usize,
    ));
    if let Some(t) = &p.commit {
        out.extend(t.chars().filter_map(keysym));
    }
    out
}

impl Dispatch<ZwpTextInputManagerV3, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpTextInputManagerV3,
        _: <ZwpTextInputManagerV3 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpTextInputV3, ()> for State {
    fn event(
        st: &mut Self,
        ti: &ZwpTextInputV3,
        ev: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_text_input_v3::Event;
        match ev {
            Event::Enter { .. } => {
                st.text.pending = Pending::default();
                ti.enable();
                ti.set_content_type(
                    zwp_text_input_v3::ContentHint::None,
                    zwp_text_input_v3::ContentPurpose::Normal,
                );
                ti.commit();
            }
            Event::Leave { .. } => {
                st.text.pending = Pending::default();
                ti.disable();
                ti.commit();
            }
            Event::CommitString { text } => st.text.pending.commit = text,
            Event::DeleteSurroundingText {
                before_length,
                after_length,
            } => {
                st.text.pending.delete_before = before_length;
                st.text.pending.delete_after = after_length;
            }
            Event::Done { .. } => {
                let p = std::mem::take(&mut st.text.pending);
                for k in keys(&p) {
                    st.remote.notify("NotifyKeyboardKeysym", &(k, true));
                    st.remote.notify("NotifyKeyboardKeysym", &(k, false));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_become_keysyms() {
        assert_eq!(keysym('a'), Some(0x61));
        assert_eq!(keysym('A'), Some(0x41));
        assert_eq!(keysym('é'), Some(0xe9), "Latin-1 is its own keysym");
        assert_eq!(keysym('€'), Some(0x20ac), "EuroSign, as keymaps list it");
        assert_eq!(keysym('ж'), Some(0x6d6), "Cyrillic_zhe");
        assert_eq!(keysym('😀'), Some(0x0100_0000 + 0x1f600));
        assert_eq!(keysym('\n'), Some(RETURN));
        assert_eq!(keysym('\t'), Some(0xff09));
        assert_eq!(keysym('\u{7}'), None);
    }

    #[test]
    fn deletes_come_before_the_text() {
        let p = Pending {
            delete_before: 2,
            delete_after: 1,
            commit: Some("hi!".into()),
        };
        assert_eq!(
            keys(&p),
            vec![BACKSPACE, BACKSPACE, DELETE, 0x68, 0x69, 0x21]
        );
        assert_eq!(keys(&Pending::default()), Vec::<u32>::new());
    }

    #[test]
    fn a_huge_delete_is_capped() {
        let p = Pending {
            delete_before: u32::MAX,
            ..Pending::default()
        };
        assert_eq!(keys(&p).len(), MAX_DELETE as usize);
    }
}
