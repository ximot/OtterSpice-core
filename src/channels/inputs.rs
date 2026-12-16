//! Inputs channel: keyboard and mouse (client mouse mode) as client messages, plus the channel's
//! own flow control for mouse position messages.
//!
//! Every message here follows spice-protocol `enums.h` (type numbers) and spice-common
//! `spice.proto` (layouts, packed, little-endian):
//!
//! | message | type | body |
//! |---|---|---|
//! | KEY_DOWN / KEY_UP | 101 / 102 | `code u32` |
//! | KEY_MODIFIERS | 103 | `modifiers u16` (flags: scroll 1, num 2, caps 4) |
//! | MOUSE_POSITION | 112 | `x u32, y u32, buttons_state u16, display_id u8` |
//! | MOUSE_PRESS / MOUSE_RELEASE | 113 / 114 | `button u8, buttons_state u16` |
//!
//! Flow control follows spice-gtk `channel-inputs.c`: the server sends MOUSE_MOTION_ACK after
//! every `SPICE_INPUT_MOTION_ACK_BUNCH` (4) position messages, and the client keeps at most
//! `2 * 4` unacknowledged. Further positions are held back (only the latest is kept) and go out
//! on the next ACK, or right before a button message. Not implemented: relative MOUSE_MOTION
//! (server mouse mode) and KEY_SCANCODE.

use super::common::Outgoing;
use crate::{
    keymap::{break_code, wire_code},
    proto::{SpiceError, consts::*},
};

/// `SPICE_KEYBOARD_MODIFIER_FLAGS_*` for [`InputsState::key_modifiers`].
pub const MODIFIER_SCROLL_LOCK: u16 = 1 << 0;
pub const MODIFIER_NUM_LOCK: u16 = 1 << 1;
pub const MODIFIER_CAPS_LOCK: u16 = 1 << 2;
const MODIFIER_MASK: u16 = 0x7;

/// `SpiceMouseButton`. UP and DOWN are the wheel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left = 1,
    Middle = 2,
    Right = 3,
    Up = 4,
    Down = 5,
    Side = 6,
    Extra = 7,
}

impl MouseButton {
    /// `SpiceMouseButtonMask` bit; the wheel has none, like in spice-gtk.
    fn mask(self) -> u16 {
        match self {
            MouseButton::Left => 1 << 0,
            MouseButton::Middle => 1 << 1,
            MouseButton::Right => 1 << 2,
            MouseButton::Up | MouseButton::Down => 0,
            MouseButton::Side => 1 << 5,
            MouseButton::Extra => 1 << 6,
        }
    }
}

fn out(ty: u16, body: Vec<u8>) -> Outgoing {
    Outgoing { ty, body }
}

/// KEY_DOWN for a make code from [`crate::keymap`] (`0x1E`, `0xE038`); `None` if it is not one
/// that may be sent.
pub fn key_down(scancode: u32) -> Option<Outgoing> {
    if scancode & 0x80 != 0 {
        return None;
    }
    let code = wire_code(scancode)?;
    Some(out(SPICE_MSGC_INPUTS_KEY_DOWN, code.to_le_bytes().to_vec()))
}

/// KEY_UP for the same make code (the break code is derived here).
pub fn key_up(scancode: u32) -> Option<Outgoing> {
    if scancode & 0x80 != 0 {
        return None;
    }
    wire_code(scancode)?; // a make code that could be sent at all
    let code = wire_code(break_code(scancode))?;
    Some(out(SPICE_MSGC_INPUTS_KEY_UP, code.to_le_bytes().to_vec()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Position {
    x: u32,
    y: u32,
    display_id: u8,
}

#[derive(Debug, Default)]
pub struct InputsState {
    /// Lock state the server reported (INIT, KEY_MODIFIERS): `MODIFIER_*` flags.
    pub modifiers: u16,
    /// `SpiceMouseButtonMask` of the buttons held.
    buttons: u16,
    /// Position messages sent and not yet acknowledged (spice-gtk `motion_count`).
    unacked: u32,
    /// Latest position held back by flow control.
    pending: Option<Position>,
}

impl InputsState {
    /// KEY_MODIFIERS: tell the guest the host's lock state (Caps Lock) when taking focus.
    /// `None` for bits outside the three lock flags.
    pub fn key_modifiers(&self, flags: u16) -> Option<Outgoing> {
        (flags & !MODIFIER_MASK == 0).then(|| {
            out(
                SPICE_MSGC_INPUTS_KEY_MODIFIERS,
                flags.to_le_bytes().to_vec(),
            )
        })
    }

    fn position_msg(&mut self, p: Position) -> Outgoing {
        self.unacked += 1;
        let mut body = Vec::with_capacity(11);
        body.extend(p.x.to_le_bytes());
        body.extend(p.y.to_le_bytes());
        body.extend(self.buttons.to_le_bytes());
        body.push(p.display_id);
        out(SPICE_MSGC_INPUTS_MOUSE_POSITION, body)
    }

    /// Sends the held-back position, if any.
    fn flush_pending(&mut self) -> Option<Outgoing> {
        let p = self.pending.take()?;
        Some(self.position_msg(p))
    }

    /// MOUSE_POSITION (client mouse mode). Returns nothing while the server owes too many ACKs;
    /// the latest such position is sent later.
    pub fn mouse_position(&mut self, x: u32, y: u32, display_id: u8) -> Vec<Outgoing> {
        self.pending = Some(Position { x, y, display_id });
        if self.unacked < 2 * SPICE_INPUT_MOTION_ACK_BUNCH {
            self.flush_pending().into_iter().collect()
        } else {
            Vec::new()
        }
    }

    fn button(&mut self, ty: u16, button: MouseButton, pressed: Option<bool>) -> Vec<Outgoing> {
        match pressed {
            Some(true) => self.buttons |= button.mask(),
            Some(false) => self.buttons &= !button.mask(),
            None => {}
        }
        let mut res: Vec<Outgoing> = self.flush_pending().into_iter().collect();
        let mut body = vec![button as u8];
        body.extend(self.buttons.to_le_bytes());
        res.push(out(ty, body));
        res
    }

    /// MOUSE_PRESS; a held-back position goes out first, with the new button state.
    pub fn mouse_press(&mut self, button: MouseButton) -> Vec<Outgoing> {
        self.button(SPICE_MSGC_INPUTS_MOUSE_PRESS, button, Some(true))
    }

    /// MOUSE_RELEASE.
    pub fn mouse_release(&mut self, button: MouseButton) -> Vec<Outgoing> {
        self.button(SPICE_MSGC_INPUTS_MOUSE_RELEASE, button, Some(false))
    }

    /// One wheel notch: PRESS and RELEASE of UP or DOWN (the button mask is unchanged).
    pub fn wheel(&mut self, up: bool) -> Vec<Outgoing> {
        let b = if up {
            MouseButton::Up
        } else {
            MouseButton::Down
        };
        let mut res = self.button(SPICE_MSGC_INPUTS_MOUSE_PRESS, b, None);
        res.extend(self.button(SPICE_MSGC_INPUTS_MOUSE_RELEASE, b, None));
        res
    }
}

/// Inputs-specific server messages (type >= 101); base messages go through `common::handle`.
/// MOUSE_MOTION_ACK frees one bunch of the position budget and sends the held-back position.
pub fn handle_inputs(msg: (u16, &[u8]), st: &mut InputsState) -> Result<Vec<Outgoing>, SpiceError> {
    let (ty, b) = msg;
    let modifiers = |b: &[u8]| {
        b.get(..2)
            .map(|m| u16::from_le_bytes([m[0], m[1]]))
            .ok_or(SpiceError::Malformed("short inputs modifiers"))
    };
    match ty {
        SPICE_MSG_INPUTS_INIT | SPICE_MSG_INPUTS_KEY_MODIFIERS => {
            st.modifiers = modifiers(b)?;
            Ok(Vec::new())
        }
        SPICE_MSG_INPUTS_MOUSE_MOTION_ACK => {
            st.unacked = st.unacked.saturating_sub(SPICE_INPUT_MOTION_ACK_BUNCH);
            Ok(st.flush_pending().into_iter().collect())
        }
        _ => Ok(Vec::new()),
    }
}
