//! Constants copied from spice-protocol (`spice/protocol.h`, `spice/enums.h`,
//! `spice/macros.h`), https://gitlab.freedesktop.org/spice/spice-protocol,
//! licensed under the BSD 3-clause license (Copyright (C) 2009 Red Hat, Inc.).
//! Only what the link handshake and framing need; add more as channels are implemented.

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
