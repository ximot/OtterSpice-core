//! Main channel: session setup, mouse mode and the guest agent handshake.

use super::common::{Outgoing, le32};
use crate::proto::{SpiceError, consts::*};

/// What the client tells the server it can buffer from the agent: spice-gtk sends `~0`
/// (no limit) and so do we, which means agent data needs no AGENT_TOKEN replies.
pub const CLIENT_AGENT_TOKENS: u32 = u32::MAX;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MainState {
    pub session_id: u32,
    /// `(channel_type, channel_id)` from CHANNELS_LIST.
    pub channels: Vec<(u8, u8)>,
    pub mouse_mode: u32,
    pub agent_connected: bool,
    /// Tokens the server granted for client-to-agent data.
    pub agent_tokens: u32,
}

fn out(ty: u16, body: Vec<u8>) -> Outgoing {
    Outgoing { ty, body }
}

/// AGENT_START, then our ANNOUNCE_CAPABILITIES (`request = 1`: the agent answers with its own).
/// Wire layout: `VDAgentMessage { protocol, type, opaque u64, size }` followed by
/// `VDAgentAnnounceCapabilities { request, caps[] }`. It spends one token, well within the grant.
fn agent_start() -> Vec<Outgoing> {
    let caps = [
        VD_AGENT_CAP_MONITORS_CONFIG,
        VD_AGENT_CAP_CLIPBOARD_BY_DEMAND,
        VD_AGENT_CAP_CLIPBOARD_SELECTION,
    ]
    .iter()
    .fold(0u32, |m, c| m | 1 << c);
    let mut body = Vec::new();
    body.extend(VD_AGENT_PROTOCOL.to_le_bytes());
    body.extend(VD_AGENT_ANNOUNCE_CAPABILITIES.to_le_bytes());
    body.extend(0u64.to_le_bytes());
    body.extend(8u32.to_le_bytes());
    body.extend(1u32.to_le_bytes());
    body.extend(caps.to_le_bytes());
    vec![
        out(
            SPICE_MSGC_MAIN_AGENT_START,
            CLIENT_AGENT_TOKENS.to_le_bytes().to_vec(),
        ),
        out(SPICE_MSGC_MAIN_AGENT_DATA, body),
    ]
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
            st.agent_connected = le32(b, 16)? != 0;
            st.agent_tokens = le32(b, 20)?;
            res.push(out(SPICE_MSGC_MAIN_ATTACH_CHANNELS, vec![]));
            if supported & u32::from(SPICE_MOUSE_MODE_CLIENT) != 0 {
                res.push(out(
                    SPICE_MSGC_MAIN_MOUSE_MODE_REQUEST,
                    SPICE_MOUSE_MODE_CLIENT.to_le_bytes().to_vec(),
                ));
            }
            if st.agent_connected {
                res.extend(agent_start());
            }
        }
        SPICE_MSG_MAIN_CHANNELS_LIST => {
            let n = le32(b, 0)? as usize;
            let list = n
                .checked_mul(2)
                .and_then(|len| b.get(4..4usize.checked_add(len)?))
                .ok_or(SpiceError::Malformed("short CHANNELS_LIST"))?;
            st.channels = list
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| (c[0], c[1]))
                .collect();
        }
        SPICE_MSG_MAIN_MOUSE_MODE => {
            // supported_modes u16, current_mode u16
            let cur = b
                .get(2..4)
                .ok_or(SpiceError::Malformed("short MOUSE_MODE"))?;
            st.mouse_mode = u32::from(u16::from_le_bytes([cur[0], cur[1]]));
        }
        SPICE_MSG_MAIN_AGENT_CONNECTED => {
            st.agent_connected = true;
            res.extend(agent_start());
        }
        SPICE_MSG_MAIN_AGENT_CONNECTED_TOKENS => {
            st.agent_connected = true;
            st.agent_tokens = le32(b, 0)?;
            res.extend(agent_start());
        }
        SPICE_MSG_MAIN_AGENT_DISCONNECTED => st.agent_connected = false,
        SPICE_MSG_MAIN_AGENT_TOKEN => st.agent_tokens = st.agent_tokens.saturating_add(le32(b, 0)?),
        _ => {}
    }
    Ok(res)
}
