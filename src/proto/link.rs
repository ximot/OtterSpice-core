//! Link handshake (no auth selection, mini header), see `spice/protocol.h`.

use rsa::{PublicKey, pkcs8::DecodePublicKey};
use sha1::Sha1;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{SpiceError, consts::*};

/// Size of `SpiceLinkMess` / `SpiceLinkReply` without caps.
const LINK_MESS_BYTES: usize = 18;
const LINK_REPLY_BYTES: usize = 4 + SPICE_TICKET_PUBKEY_BYTES + 12;
/// A link reply is a few hundred bytes; anything bigger is garbage.
const MAX_LINK_REPLY: u32 = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct LinkResult {
    /// The connection id this link was made with (the main channel sends 0 and learns
    /// the session id from `SPICE_MSG_MAIN_INIT`).
    pub connection_id: u32,
    pub server_common_caps: Vec<u32>,
    pub server_channel_caps: Vec<u32>,
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub async fn link<S>(
    s: &mut S,
    connection_id: u32,
    channel_type: u8,
    channel_id: u8,
    channel_caps: &[u32],
) -> Result<LinkResult, SpiceError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let common_caps = [1u32 << SPICE_COMMON_CAP_MINI_HEADER];
    let mut mess = Vec::with_capacity(34 + 4 * channel_caps.len());
    mess.extend_from_slice(&SPICE_MAGIC.to_le_bytes());
    mess.extend_from_slice(&SPICE_VERSION_MAJOR.to_le_bytes());
    mess.extend_from_slice(&SPICE_VERSION_MINOR.to_le_bytes());
    let size = (LINK_MESS_BYTES + 4 * (common_caps.len() + channel_caps.len())) as u32;
    mess.extend_from_slice(&size.to_le_bytes());
    mess.extend_from_slice(&connection_id.to_le_bytes());
    mess.extend_from_slice(&[channel_type, channel_id]);
    mess.extend_from_slice(&(common_caps.len() as u32).to_le_bytes());
    mess.extend_from_slice(&(channel_caps.len() as u32).to_le_bytes());
    mess.extend_from_slice(&(LINK_MESS_BYTES as u32).to_le_bytes());
    for c in common_caps.iter().chain(channel_caps) {
        mess.extend_from_slice(&c.to_le_bytes());
    }
    s.write_all(&mess).await?;
    s.flush().await?;

    let mut h = [0u8; 16];
    s.read_exact(&mut h).await?;
    if le32(&h, 0) != SPICE_MAGIC {
        return Err(SpiceError::BadMagic);
    }
    if le32(&h, 4) != SPICE_VERSION_MAJOR {
        return Err(SpiceError::Link(SPICE_LINK_ERR_VERSION_MISMATCH));
    }
    let size = le32(&h, 12);
    if size > MAX_LINK_REPLY {
        return Err(SpiceError::TooLarge);
    }
    let mut reply = vec![0; size as usize];
    s.read_exact(&mut reply).await?;
    // An error reply may be truncated; report its code before judging the length.
    if reply.len() >= 4 && le32(&reply, 0) != SPICE_LINK_ERR_OK {
        return Err(SpiceError::Link(le32(&reply, 0)));
    }
    if reply.len() < LINK_REPLY_BYTES {
        return Err(SpiceError::Malformed("short link reply"));
    }
    let pubkey = &reply[4..4 + SPICE_TICKET_PUBKEY_BYTES];
    let caps_at = 4 + SPICE_TICKET_PUBKEY_BYTES;
    let (n_common, n_chan, off) = (
        le32(&reply, caps_at) as usize,
        le32(&reply, caps_at + 4) as usize,
        le32(&reply, caps_at + 8) as usize,
    );
    // caps_offset counts from the start of SpiceLinkReply; u32 counts cannot overflow usize
    let caps_end = n_common
        .checked_add(n_chan)
        .and_then(|n| n.checked_mul(4))
        .and_then(|n| n.checked_add(off))
        .filter(|&end| off >= LINK_REPLY_BYTES && end <= reply.len())
        .ok_or(SpiceError::Malformed("bad link reply caps"))?;
    let caps: Vec<u32> = reply[off..caps_end]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    let (server_common_caps, server_channel_caps) = caps.split_at(n_common);

    // Without MINI_HEADER the server would use the 18-byte SpiceDataHeader and framing desyncs.
    if server_common_caps
        .first()
        .is_none_or(|w| w & (1 << SPICE_COMMON_CAP_MINI_HEADER) == 0)
    {
        return Err(SpiceError::Malformed("server lacks MINI_HEADER"));
    }

    // Ticketing is disabled on the Incus side, but the server still reads a ticket: an
    // encrypted empty password (just the NUL) works for both cases.
    let key =
        PublicKey::from_public_key_der(pubkey).map_err(|e| SpiceError::Crypto(e.to_string()))?;
    let ticket = key
        .oaep_encrypt::<Sha1>(&[0])
        .map_err(|e| SpiceError::Crypto(e.to_string()))?;
    if ticket.len() != SPICE_TICKET_BYTES {
        return Err(SpiceError::Crypto(format!(
            "ticket is {} bytes, expected {SPICE_TICKET_BYTES} (RSA key is not 1024 bits)",
            ticket.len()
        )));
    }
    s.write_all(&ticket).await?;
    s.flush().await?;

    let mut res = [0u8; 4];
    s.read_exact(&mut res).await?;
    match u32::from_le_bytes(res) {
        SPICE_LINK_ERR_OK => Ok(LinkResult {
            connection_id,
            server_common_caps: server_common_caps.to_vec(),
            server_channel_caps: server_channel_caps.to_vec(),
        }),
        e => Err(SpiceError::Link(e)),
    }
}
