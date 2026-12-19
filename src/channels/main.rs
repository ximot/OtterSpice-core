//! Main channel: session setup, mouse mode and the guest agent handshake.

use super::common::{Outgoing, le32};
use crate::{
    agent::Agent,
    proto::{SpiceError, consts::*},
};

/// What the client tells the server it can buffer from the agent: spice-gtk sends `~0`
/// (no limit) and so do we, which means agent data needs no AGENT_TOKEN replies.
pub const CLIENT_AGENT_TOKENS: u32 = u32::MAX;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MainState {
    pub session_id: u32,
    /// `(channel_type, channel_id)` from CHANNELS_LIST.
    pub channels: Vec<(u8, u8)>,
    pub mouse_mode: u32,
    /// The guest agent: connection, tokens, clipboard and monitors config.
    pub agent: Agent,
}

fn out(ty: u16, body: Vec<u8>) -> Outgoing {
    Outgoing { ty, body }
}

/// AGENT_START. The announce that follows goes through `Agent`'s queue, which holds it back
/// until the server has granted a token.
fn agent_start() -> Outgoing {
    out(
        SPICE_MSGC_MAIN_AGENT_START,
        CLIENT_AGENT_TOKENS.to_le_bytes().to_vec(),
    )
}

/// Main-channel specific messages (type >= 101); base messages go through `common::handle`.
pub fn handle_main(msg: (u16, &[u8]), st: &mut MainState) -> Result<Vec<Outgoing>, SpiceError> {
    let (ty, b) = msg;
    let mut res = Vec::new();
    match ty {
        SPICE_MSG_MAIN_INIT => {
            // session_id, display_channels_hint, supported_mouse_modes, current_mouse_mode,
            // agent_connected, agent_tokens, multi_media_time, ram_hint
            st.session_id = le32(b, 0)?;
            let supported = le32(b, 8)?;
            st.mouse_mode = le32(b, 12)?;
            let (connected, tokens) = (le32(b, 16)? != 0, le32(b, 20)?);
            res.push(out(SPICE_MSGC_MAIN_ATTACH_CHANNELS, vec![]));
            if supported & u32::from(SPICE_MOUSE_MODE_CLIENT) != 0 {
                res.push(out(
                    SPICE_MSGC_MAIN_MOUSE_MODE_REQUEST,
                    SPICE_MOUSE_MODE_CLIENT.to_le_bytes().to_vec(),
                ));
            }
            st.agent.on_init(connected, tokens);
            if connected {
                res.push(agent_start());
            }
        }
        SPICE_MSG_MAIN_CHANNELS_LIST => {
            let n = le32(b, 0)? as usize;
            let list = n
                .checked_mul(2)
                .and_then(|len| b.get(4..4usize.checked_add(len)?))
                .ok_or(SpiceError::Malformed("short CHANNELS_LIST"))?;
            // a (type, id) listed twice is linked once
            let mut seen = std::collections::HashSet::new();
            st.channels = list
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| (c[0], c[1]))
                .filter(|c| seen.insert(*c))
                .collect();
        }
        SPICE_MSG_MAIN_MOUSE_MODE => {
            // supported_modes u16, current_mode u16
            let m = b
                .get(0..4)
                .ok_or(SpiceError::Malformed("short MOUSE_MODE"))?;
            let (supported, cur) = (u16::from_le_bytes([m[0], m[1]]), u16::from_le_bytes([m[2], m[3]]));
            st.mouse_mode = u32::from(cur);
            // Client mode often appears only once the guest agent starts, after INIT.
            if supported & SPICE_MOUSE_MODE_CLIENT != 0 && cur != SPICE_MOUSE_MODE_CLIENT {
                res.push(out(
                    SPICE_MSGC_MAIN_MOUSE_MODE_REQUEST,
                    SPICE_MOUSE_MODE_CLIENT.to_le_bytes().to_vec(),
                ));
            }
        }
        SPICE_MSG_MAIN_AGENT_CONNECTED => {
            st.agent.on_connected(None);
            res.push(agent_start());
        }
        SPICE_MSG_MAIN_AGENT_CONNECTED_TOKENS => {
            st.agent.on_connected(Some(le32(b, 0)?));
            res.push(agent_start());
        }
        SPICE_MSG_MAIN_AGENT_DISCONNECTED => st.agent.on_disconnected(),
        SPICE_MSG_MAIN_AGENT_TOKEN => st.agent.add_tokens(le32(b, 0)?),
        SPICE_MSG_MAIN_AGENT_DATA => st.agent.on_data(b),
        _ => {}
    }
    // Whatever the agent has queued (the announce, replies, a token just granted) goes out now.
    res.extend(st.agent.flush());
    Ok(res)
}
