//! Constants copied from spice-protocol (`spice/protocol.h`, `spice/enums.h`,
//! `spice/macros.h`), https://gitlab.freedesktop.org/spice/spice-protocol,
//! licensed under the BSD 3-clause license (Copyright (C) 2009 Red Hat, Inc.).
//! Only what the link handshake, framing and implemented channels need; add more as needed.
//! Agent protocol: `spice/vd_agent.h` (same license).
//! Message layouts: `spice.proto` of spice-common (https://gitlab.freedesktop.org/spice/spice-common).

/// `SPICE_MAGIC_CONST("REDQ")`: the four bytes `REDQ` in memory order, read as little-endian.
pub const SPICE_MAGIC: u32 = u32::from_le_bytes(*b"REDQ");
pub const SPICE_VERSION_MAJOR: u32 = 2;
pub const SPICE_VERSION_MINOR: u32 = 2;

/// `SPICE_TICKET_KEY_PAIR_LENGTH / 8`: size of `SpiceLinkEncryptedTicket`.
pub const SPICE_TICKET_BYTES: usize = 1024 / 8;
/// `SPICE_TICKET_PUBKEY_BYTES` (`SPICE_TICKET_KEY_PAIR_LENGTH / 8 + 34`).
pub const SPICE_TICKET_PUBKEY_BYTES: usize = SPICE_TICKET_BYTES + 34;

/// `SPICE_COMMON_CAP_*` bit indices.
pub const SPICE_COMMON_CAP_MINI_HEADER: u32 = 3;

/// `SPICE_LINK_ERR_OK`.
pub const SPICE_LINK_ERR_OK: u32 = 0;
/// `SPICE_LINK_ERR_VERSION_MISMATCH`.
pub const SPICE_LINK_ERR_VERSION_MISMATCH: u32 = 4;
/// `SPICE_LINK_ERR_PERMISSION_DENIED`.
pub const SPICE_LINK_ERR_PERMISSION_DENIED: u32 = 7;

/// `SPICE_CHANNEL_MAIN`.
pub const SPICE_CHANNEL_MAIN: u8 = 1;
/// `SPICE_CHANNEL_DISPLAY`.
pub const SPICE_CHANNEL_DISPLAY: u8 = 2;
/// `SPICE_CHANNEL_INPUTS`.
pub const SPICE_CHANNEL_INPUTS: u8 = 3;
/// `SPICE_CHANNEL_CURSOR`.
pub const SPICE_CHANNEL_CURSOR: u8 = 4;
/// `SPICE_CHANNEL_PLAYBACK`.
pub const SPICE_CHANNEL_PLAYBACK: u8 = 5;

/// Base channel, server to client (`SPICE_MSG_*`).
pub const SPICE_MSG_SET_ACK: u16 = 3;
pub const SPICE_MSG_PING: u16 = 4;
/// Base channel, client to server (`SPICE_MSGC_*`).
pub const SPICE_MSGC_ACK_SYNC: u16 = 1;
pub const SPICE_MSGC_ACK: u16 = 2;
pub const SPICE_MSGC_PONG: u16 = 3;

/// Main channel, server to client (`SPICE_MSG_MAIN_*`).
pub const SPICE_MSG_MAIN_INIT: u16 = 103;
pub const SPICE_MSG_MAIN_CHANNELS_LIST: u16 = 104;
pub const SPICE_MSG_MAIN_MOUSE_MODE: u16 = 105;
pub const SPICE_MSG_MAIN_AGENT_CONNECTED: u16 = 107;
pub const SPICE_MSG_MAIN_AGENT_DISCONNECTED: u16 = 108;
pub const SPICE_MSG_MAIN_AGENT_DATA: u16 = 109;
pub const SPICE_MSG_MAIN_AGENT_TOKEN: u16 = 110;
pub const SPICE_MSG_MAIN_AGENT_CONNECTED_TOKENS: u16 = 115;
/// Main channel, client to server (`SPICE_MSGC_MAIN_*`).
pub const SPICE_MSGC_MAIN_ATTACH_CHANNELS: u16 = 104;
pub const SPICE_MSGC_MAIN_MOUSE_MODE_REQUEST: u16 = 105;
pub const SPICE_MSGC_MAIN_AGENT_START: u16 = 106;
pub const SPICE_MSGC_MAIN_AGENT_DATA: u16 = 107;

/// `SPICE_MAIN_CAP_*` bit indices.
pub const SPICE_MAIN_CAP_NAME_AND_UUID: u32 = 1;
pub const SPICE_MAIN_CAP_AGENT_CONNECTED_TOKENS: u32 = 2;

/// `SPICE_MOUSE_MODE_CLIENT`.
pub const SPICE_MOUSE_MODE_CLIENT: u16 = 1 << 1;

/// Display channel: `SPICE_MSG_DISPLAY_DRAW_COPY` and `SPICE_MSGC_DISPLAY_INIT`.
pub const SPICE_MSG_DISPLAY_DRAW_COPY: u16 = 304;
pub const SPICE_MSGC_DISPLAY_INIT: u16 = 101;
pub const SPICE_MSGC_DISPLAY_PREFERRED_COMPRESSION: u16 = 103;
/// `SPICE_IMAGE_COMPRESSION_LZ` (INVALID 0, OFF, AUTO_GLZ, AUTO_LZ, QUIC, GLZ, LZ).
pub const SPICE_IMAGE_COMPRESSION_LZ: u8 = 6;

/// Playback channel: `SPICE_MSG_PLAYBACK_MODE` and `SPICE_AUDIO_DATA_MODE_*`.
pub const SPICE_MSG_PLAYBACK_DATA: u16 = 101;
pub const SPICE_MSG_PLAYBACK_MODE: u16 = 102;
pub const SPICE_MSG_PLAYBACK_START: u16 = 103;
pub const SPICE_MSG_PLAYBACK_STOP: u16 = 104;
pub const SPICE_AUDIO_DATA_MODE_RAW: u8 = 1;

/// Inputs channel, server to client (`SPICE_MSG_INPUTS_*`).
pub const SPICE_MSG_INPUTS_INIT: u16 = 101;
pub const SPICE_MSG_INPUTS_KEY_MODIFIERS: u16 = 102;
pub const SPICE_MSG_INPUTS_MOUSE_MOTION_ACK: u16 = 111;
/// Inputs channel, client to server (`SPICE_MSGC_INPUTS_*`; KEY_SCANCODE 104 and MOUSE_MOTION
/// 111 are not used: client mouse mode only, one key per message).
pub const SPICE_MSGC_INPUTS_KEY_DOWN: u16 = 101;
pub const SPICE_MSGC_INPUTS_KEY_UP: u16 = 102;
pub const SPICE_MSGC_INPUTS_KEY_MODIFIERS: u16 = 103;
pub const SPICE_MSGC_INPUTS_MOUSE_POSITION: u16 = 112;
pub const SPICE_MSGC_INPUTS_MOUSE_PRESS: u16 = 113;
pub const SPICE_MSGC_INPUTS_MOUSE_RELEASE: u16 = 114;
/// `SPICE_INPUT_MOTION_ACK_BUNCH` (`spice/protocol.h`): the server acks every 4th motion message.
pub const SPICE_INPUT_MOTION_ACK_BUNCH: u32 = 4;

/// `SPICE_DISPLAY_CAP_*` bit indices.
pub const SPICE_DISPLAY_CAP_SIZED_STREAM: u32 = 0;
pub const SPICE_DISPLAY_CAP_MONITORS_CONFIG: u32 = 1;
pub const SPICE_DISPLAY_CAP_PREF_COMPRESSION: u32 = 6;

/// Guest agent protocol (`spice/vd_agent.h`): `VD_AGENT_PROTOCOL`, the chunk limit, the
/// `VD_AGENT_*` message types, clipboard types and selections, and the `VD_AGENT_CAP_*` bit
/// indices used.
pub const VD_AGENT_PROTOCOL: u32 = 1;
pub const VD_AGENT_MAX_DATA_SIZE: usize = 2048;
pub const VD_AGENT_MONITORS_CONFIG: u32 = 2;
pub const VD_AGENT_CLIPBOARD: u32 = 4;
pub const VD_AGENT_ANNOUNCE_CAPABILITIES: u32 = 6;
pub const VD_AGENT_CLIPBOARD_GRAB: u32 = 7;
pub const VD_AGENT_CLIPBOARD_REQUEST: u32 = 8;
pub const VD_AGENT_CLIPBOARD_RELEASE: u32 = 9;
pub const VD_AGENT_CLIPBOARD_NONE: u32 = 0;
pub const VD_AGENT_CLIPBOARD_UTF8_TEXT: u32 = 1;
pub const VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD: u8 = 0;
pub const VD_AGENT_CAP_MONITORS_CONFIG: u32 = 1;
pub const VD_AGENT_CAP_CLIPBOARD_BY_DEMAND: u32 = 5;
pub const VD_AGENT_CAP_CLIPBOARD_SELECTION: u32 = 6;
