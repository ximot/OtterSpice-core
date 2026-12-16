//! SPICE channel message handling as pure functions: bytes in, messages to send out.

pub mod common;
pub mod cursor;
pub mod display;
pub mod inputs;
pub mod main;
pub mod playback;

use crate::proto::consts::*;

/// Main channel caps: named caps so the server sends agent tokens and name/uuid as to a real
/// client.
pub const MAIN_CAPS: [u32; 1] =
    [(1 << SPICE_MAIN_CAP_NAME_AND_UUID) | (1 << SPICE_MAIN_CAP_AGENT_CONNECTED_TOKENS)];

/// Channel caps the client advertises when linking a channel of type `ty`. Only the display
/// has any; in particular playback advertises no `SPICE_PLAYBACK_CAP_OPUS`, so it stays RAW.
pub fn caps_for(ty: u8) -> &'static [u32] {
    const DISPLAY: [u32; 1] = [(1 << SPICE_DISPLAY_CAP_SIZED_STREAM)
        | (1 << SPICE_DISPLAY_CAP_MONITORS_CONFIG)
        | (1 << SPICE_DISPLAY_CAP_PREF_COMPRESSION)];
    match ty {
        SPICE_CHANNEL_MAIN => &MAIN_CAPS,
        SPICE_CHANNEL_DISPLAY => &DISPLAY,
        _ => &[],
    }
}
