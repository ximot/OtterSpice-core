//! Messages every channel handles the same way: SET_ACK, PING and the ACK window.

use crate::proto::{SpiceError, consts::*};

/// A client message to send: type and body (framing is `proto::write_msg`'s job).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub ty: u16,
    pub body: Vec<u8>,
}

/// Per-channel ACK window, as spice-gtk counts it: 0 means no window announced yet.
/// A SET_ACK with `window == 0` therefore turns ACKs off again (still answered with ACK_SYNC),
/// exactly like spice-gtk, whose countdown is skipped while it is 0.
#[derive(Debug, Default)]
pub struct AckState {
    window: u32,
    remaining: u32,
}

pub(crate) fn le32(b: &[u8], at: usize) -> Result<u32, SpiceError> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
        .ok_or(SpiceError::Malformed("short message"))
}

/// Call for every message received on a channel, before the channel's own handler.
/// PING answers PONG (same id and timestamp), SET_ACK answers ACK_SYNC and (re)starts the
/// window, and every `window`-th message gets an ACK.
pub fn handle(msg: (u16, &[u8]), ack: &mut AckState) -> Result<Vec<Outgoing>, SpiceError> {
    let (ty, body) = msg;
    let mut out = Vec::new();
    if ack.remaining > 0 {
        ack.remaining -= 1;
        if ack.remaining == 0 {
            out.push(Outgoing {
                ty: SPICE_MSGC_ACK,
                body: vec![],
            });
            ack.remaining = ack.window;
        }
    }
    match ty {
        SPICE_MSG_SET_ACK => {
            let generation = le32(body, 0)?;
            ack.window = le32(body, 4)?;
            ack.remaining = ack.window;
            out.push(Outgoing {
                ty: SPICE_MSGC_ACK_SYNC,
                body: generation.to_le_bytes().to_vec(),
            });
        }
        SPICE_MSG_PING => {
            // SpiceMsgPing: id u32, timestamp u64, then padding that is not echoed
            let head = body.get(..12).ok_or(SpiceError::Malformed("short PING"))?;
            out.push(Outgoing {
                ty: SPICE_MSGC_PONG,
                body: head.to_vec(),
            });
        }
        _ => {}
    }
    Ok(out)
}
