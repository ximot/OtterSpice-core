//! Cursor channel: shape, hot spot, visibility and the cursor cache. Pure function on bytes,
//! nothing is sent back (the ACK/PING part is `common::handle`'s).
//!
//! Layouts from spice-common `spice.proto` (`CursorChannel`, `Cursor`, `CursorHeader`), the
//! handling follows spice-gtk `channel-cursor.c`. Shapes are decoded for ALPHA and MONO;
//! COLOR4/8/16/24/32 cursors fall back to "no shape" (the default cursor), as do cursors above
//! [`MAX_CURSOR_DIMENSION`].

use std::{collections::HashMap, sync::Arc};

use super::common::le32;
use crate::proto::SpiceError;

// Message types, spice-protocol enums.h (`SPICE_MSG_CURSOR_*`).
const MSG_INIT: u16 = 101;
const MSG_RESET: u16 = 102;
const MSG_SET: u16 = 103;
const MSG_MOVE: u16 = 104;
const MSG_HIDE: u16 = 105;
const MSG_INVAL_ONE: u16 = 107;
const MSG_INVAL_ALL: u16 = 108;

// `SpiceCursorFlags` (bit masks) and `SpiceCursorType`.
const FLAG_NONE: u16 = 1 << 0;
const FLAG_CACHE_ME: u16 = 1 << 1;
const FLAG_FROM_CACHE: u16 = 1 << 2;
const TYPE_ALPHA: u8 = 0;
const TYPE_MONO: u8 = 1;

/// Larger cursors are not decoded; real ones are 16 to 128 pixels.
pub const MAX_CURSOR_DIMENSION: u16 = 256;
/// Cached cursors kept (the server's own cache is smaller and announces evictions).
const MAX_CACHED: usize = 256;

/// A decoded cursor image, BGRA, 4 bytes per pixel, rows top to bottom, pixels as received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    pub bgra: Arc<[u8]>,
}

#[derive(Debug, Default)]
pub struct CursorState {
    /// `None`: no cursor sent, or one this client does not decode (use the default cursor).
    pub shape: Option<CursorImage>,
    /// Hot spot of the current shape, capped to its size.
    pub hot: (u16, u16),
    pub visible: bool,
    /// Last position the server reported (INIT, SET, MOVE); only meaningful in server mouse mode.
    pub position: (i16, i16),
    /// `None` marks a cached cursor this client does not decode.
    cache: HashMap<u64, Option<CursorImage>>,
}

fn le16(b: &[u8], at: usize) -> Result<u16, SpiceError> {
    b.get(at..at + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or(SpiceError::Malformed("short cursor message"))
}

fn point16(b: &[u8]) -> Result<(i16, i16), SpiceError> {
    Ok((le16(b, 0)? as i16, le16(b, 2)? as i16))
}

/// Mono cursor to BGRA, spice-gtk `spice_mono_edge_highlight`: AND 0 / XOR 0 black, AND 0 /
/// XOR 1 white, AND 1 / XOR 0 transparent, AND 1 / XOR 1 (invert the screen) white, and when
/// the AND mask is all ones the non-inverted pixels touching an inverted one turn black so
/// the white stays visible.
fn mono_to_bgra(width: usize, height: usize, data: &[u8]) -> Result<Vec<u8>, SpiceError> {
    let bpl = width.div_ceil(8);
    let plane = bpl
        .checked_mul(height)
        .ok_or(SpiceError::Malformed("mono cursor too large"))?;
    let (and, xor) = data
        .get(..plane.saturating_mul(2))
        .map(|d| d.split_at(plane))
        .ok_or(SpiceError::Malformed("short mono cursor"))?;
    let bit = |m: &[u8], x: usize, y: usize| m[y * bpl + x / 8] & (0x80 >> (x % 8)) != 0;
    let and_ones = and.iter().all(|&b| b == 0xFF);
    let is_edge = |x: usize, y: usize| {
        if x == 0 || y == 0 || x == width - 1 || y == height - 1 {
            return false;
        }
        !bit(xor, x, y)
            && [
                (-1i8, -1i8),
                (0, -1),
                (1, -1),
                (-1, 0),
                (1, 0),
                (-1, 1),
                (0, 1),
                (1, 1),
            ]
            .iter()
            .any(|&(dx, dy)| {
                bit(
                    xor,
                    (x as isize + dx as isize) as usize,
                    (y as isize + dy as isize) as usize,
                )
            })
    };
    let mut bgra = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let px: [u8; 4] = if and_ones && is_edge(x, y) {
                [0, 0, 0, 255]
            } else {
                match (bit(and, x, y), bit(xor, x, y)) {
                    (true, false) => [0, 0, 0, 0],
                    (_, true) => [255, 255, 255, 255],
                    (false, false) => [0, 0, 0, 255],
                }
            };
            bgra.extend(px);
        }
    }
    Ok(bgra)
}

/// What a `Cursor` field says.
enum Parsed {
    /// Flags NONE: no cursor.
    NoCursor,
    /// FROM_CACHE for an id the cache does not hold.
    CacheMiss,
    /// A cursor type (or size) this client does not decode: use the default cursor.
    Undecoded,
    Image(CursorImage),
}

impl CursorState {
    /// Parses a `Cursor` at the start of `b` and caches it if asked to. Returns the hot spot
    /// (capped to the cursor size, as spice-gtk) with the result; `self` is only touched
    /// through the cache, so a malformed message changes no visible state.
    fn parse_cursor(&mut self, b: &[u8]) -> Result<(Parsed, (u16, u16)), SpiceError> {
        let flags = le16(b, 0)?;
        if flags & FLAG_NONE != 0 {
            return Ok((Parsed::NoCursor, (0, 0)));
        }
        // CursorHeader: unique u64, type u8, width u16, height u16, hot_spot_x u16, hot_spot_y u16
        let unique = u64::from(le32(b, 2)?) | u64::from(le32(b, 6)?) << 32;
        let ty = *b
            .get(10)
            .ok_or(SpiceError::Malformed("short cursor header"))?;
        let (width, height) = (le16(b, 11)?, le16(b, 13)?);
        let hot = (le16(b, 15)?.min(width), le16(b, 17)?.min(height));
        let data = &b[19..];
        if flags & FLAG_FROM_CACHE != 0 {
            let parsed = match self.cache.get(&unique) {
                Some(Some(img)) => Parsed::Image(img.clone()),
                Some(None) => Parsed::Undecoded,
                None => Parsed::CacheMiss,
            };
            return Ok((parsed, hot));
        }
        let (w, h) = (usize::from(width), usize::from(height));
        let bgra = if width > MAX_CURSOR_DIMENSION || height > MAX_CURSOR_DIMENSION {
            None
        } else {
            match ty {
                TYPE_ALPHA => Some(
                    data.get(..w * h * 4)
                        .ok_or(SpiceError::Malformed("short alpha cursor"))?
                        .to_vec(),
                ),
                TYPE_MONO => Some(mono_to_bgra(w, h, data)?),
                _ => None,
            }
        };
        let image = bgra.map(|v| CursorImage {
            width,
            height,
            bgra: v.into(),
        });
        // An undecoded cursor is cached as such, so a later FROM_CACHE keeps the default cursor.
        if flags & FLAG_CACHE_ME != 0
            && (self.cache.len() < MAX_CACHED || self.cache.contains_key(&unique))
        {
            self.cache.insert(unique, image.clone());
        }
        Ok((image.map_or(Parsed::Undecoded, Parsed::Image), hot))
    }

    fn set_cursor(&mut self, b: &[u8], at: usize, visible: bool) -> Result<(), SpiceError> {
        let (parsed, hot) =
            self.parse_cursor(b.get(at..).ok_or(SpiceError::Malformed("short cursor"))?)?;
        self.hot = hot;
        // A missing cursor or cache miss hides it, like spice-gtk; the default cursor is shown.
        let (shape, visible) = match parsed {
            Parsed::NoCursor | Parsed::CacheMiss => (None, false),
            Parsed::Undecoded => (None, visible),
            Parsed::Image(img) => (Some(img), visible),
        };
        self.shape = shape;
        self.visible = visible;
        Ok(())
    }
}

/// Cursor channel messages (type >= 101); base messages go through `common::handle`.
pub fn handle_cursor(msg: (u16, &[u8]), st: &mut CursorState) -> Result<(), SpiceError> {
    let (ty, b) = msg;
    match ty {
        MSG_INIT => {
            // position Point16, trail_length u16, trail_frequency u16, visible u8, Cursor
            st.position = point16(b)?;
            let visible = *b.get(8).ok_or(SpiceError::Malformed("short CURSOR_INIT"))? != 0;
            st.cache.clear();
            st.set_cursor(b, 9, visible)?;
        }
        MSG_SET => {
            // position Point16, visible u8, Cursor
            st.position = point16(b)?;
            let visible = *b.get(4).ok_or(SpiceError::Malformed("short CURSOR_SET"))? != 0;
            st.set_cursor(b, 5, visible)?;
        }
        MSG_MOVE => st.position = point16(b)?,
        MSG_HIDE => st.visible = false,
        MSG_RESET => {
            st.cache.clear();
            st.shape = None;
            st.hot = (0, 0);
            st.visible = false;
        }
        MSG_INVAL_ONE => {
            let id = u64::from(le32(b, 0)?) | u64::from(le32(b, 4)?) << 32;
            st.cache.remove(&id);
        }
        MSG_INVAL_ALL => st.cache.clear(),
        _ => {}
    }
    Ok(())
}
