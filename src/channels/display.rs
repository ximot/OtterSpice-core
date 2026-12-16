//! Display channel: surfaces, DRAW_FILL, DRAW_COPY and COPY_BITS, BITMAP and LZ_RGB images and
//! the pixmap cache. As a pure function: message bytes in, surfaces changed, nothing to send
//! back (the ACK/PING part is `common::handle`'s).
//!
//! Not implemented yet and therefore skipped (counted in [`DisplayStats`], never an error):
//! QUIC, GLZ, JPEG and other image types, palette bitmaps, masks, patterns, ROPs other than
//! PUT, streams and the other draw ops. Wire layouts: spice-common `spice.proto`.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use super::common::Outgoing;
use crate::{
    codecs::{CodecError, lz},
    proto::{SpiceError, consts::*},
    surface::{Area, Bgra, MAX_SURFACE_DIMENSION, Surface},
};

/// Pixels of the pixmap cache announced in DISPLAY_INIT: 64 MiB of 4-byte pixels, as spice-gtk.
pub const PIXMAP_CACHE_PIXELS: i64 = (64 << 20) / 4;
/// GLZ dictionary window announced in DISPLAY_INIT (unused until GLZ is decoded): 16 MiB.
pub const GLZ_WINDOW_PIXELS: i32 = (16 << 20) / 4;

// Message types, spice-protocol enums.h (`SPICE_MSG_DISPLAY_*`).
const MSG_MODE: u16 = 101;
const MSG_MARK: u16 = 102;
const MSG_RESET: u16 = 103;
const MSG_COPY_BITS: u16 = 104;
const MSG_INVAL_LIST: u16 = 105;
const MSG_INVAL_ALL_PIXMAPS: u16 = 106;
const MSG_INVAL_PALETTE: u16 = 107;
const MSG_INVAL_ALL_PALETTES: u16 = 108;
const MSG_DRAW_FILL: u16 = 302;
const MSG_DRAW_COPY: u16 = 304;
const MSG_SURFACE_CREATE: u16 = 314;
const MSG_SURFACE_DESTROY: u16 = 315;
const MSG_MONITORS_CONFIG: u16 = 317;

// `SpiceImageType`, `SpiceImageFlags`, `SpiceBitmapFmt`, `SpiceBitmapFlags`, ropd, brush, surface.
const IMAGE_BITMAP: u8 = 0;
const IMAGE_LZ_RGB: u8 = 101;
const IMAGE_FROM_CACHE: u8 = 103;
const IMAGE_FROM_CACHE_LOSSLESS: u8 = 106;
const FLAG_CACHE_ME: u8 = 1 << 0;
const FLAG_CACHE_REPLACE_ME: u8 = 1 << 2;
const BITMAP_16BIT: u8 = 6;
const BITMAP_24BIT: u8 = 7;
const BITMAP_32BIT: u8 = 8;
const BITMAP_RGBA: u8 = 9;
const BITMAP_PAL_FROM_CACHE: u8 = 1 << 1;
const BITMAP_TOP_DOWN: u8 = 1 << 2;
const ROP_PUT: u16 = 1 << 3;
const BRUSH_SOLID: u8 = 1;
const RESOURCE_PIXMAP: u8 = 1;
const SURFACE_FMT_32_ARGB: u32 = 96;
const SURFACE_FLAG_PRIMARY: u32 = 1;
/// Clip rectangles accepted per draw.
const MAX_CLIP_RECTS: usize = 1024;
/// Live surface ids, and bytes of pixels over all surfaces (the per-surface cap alone would
/// let a server create unlimited 256 MiB surfaces).
const MAX_SURFACES: usize = 1024;
const MAX_SURFACE_BYTES: u64 = 512 << 20;

/// DISPLAY_INIT (`SPICE_MSGC_DISPLAY_INIT`, 101): `SpiceMsgcDisplayInit`, packed:
/// pixmap_cache_id u8, pixmap_cache_size i64 (pixels), glz_dictionary_id u8,
/// glz_dictionary_window_size i32 (pixels).
pub fn display_init() -> Outgoing {
    let mut body = vec![1u8];
    body.extend(PIXMAP_CACHE_PIXELS.to_le_bytes());
    body.push(1);
    body.extend(GLZ_WINDOW_PIXELS.to_le_bytes());
    Outgoing {
        ty: SPICE_MSGC_DISPLAY_INIT,
        body,
    }
}

/// PREFERRED_COMPRESSION (`SPICE_MSGC_DISPLAY_PREFERRED_COMPRESSION`, 103): body is one
/// `image_compression` byte. Asking for LZ keeps the server from choosing GLZ, QUIC or JPEG,
/// which this client does not decode.
pub fn preferred_compression_lz() -> Outgoing {
    Outgoing {
        ty: SPICE_MSGC_DISPLAY_PREFERRED_COMPRESSION,
        body: vec![SPICE_IMAGE_COMPRESSION_LZ],
    }
}

/// What the client sends right after linking the display channel: DISPLAY_INIT, then
/// PREFERRED_COMPRESSION(LZ) when the server advertised `SPICE_DISPLAY_CAP_PREF_COMPRESSION`
/// in its display channel caps (`LinkResult::server_channel_caps`), as spice-gtk does.
pub fn display_start(server_caps: &[u32]) -> Vec<Outgoing> {
    let mut out = vec![display_init()];
    if server_caps
        .first()
        .is_some_and(|w| w & (1 << SPICE_DISPLAY_CAP_PREF_COMPRESSION) != 0)
    {
        out.push(preferred_compression_lz());
    }
    out
}

/// What was received but not drawn, for debugging a session that looks wrong.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DisplayStats {
    /// Display messages of an unhandled type: `type -> count`.
    pub skipped_messages: BTreeMap<u16, u32>,
    /// Images of an undecoded `SpiceImageType` (QUIC, GLZ, JPEG, ...): `type -> count`.
    pub skipped_images: BTreeMap<u8, u32>,
    /// Draws skipped for another reason: `mask`, `rop`, `brush`, `bitmap_format`, `cache_miss`,
    /// `no_surface`, `copy_bits_source`.
    pub skipped_other: BTreeMap<&'static str, u32>,
}

impl DisplayStats {
    fn other(&mut self, why: &'static str) {
        *self.skipped_other.entry(why).or_default() += 1;
    }

    /// Counts a skipped draw; the draw itself then ends successfully.
    fn skip(&mut self, why: &'static str) -> Result<(), SpiceError> {
        self.other(why);
        Ok(())
    }
}

/// The client side pixmap cache (`SPICE_IMAGE_FLAGS_CACHE_ME` / `FROM_CACHE`), least recently
/// used first out once the pixel budget from DISPLAY_INIT is exceeded.
#[derive(Debug)]
pub struct ImageCaches {
    pub stats: DisplayStats,
    capacity: u64,
    used: u64,
    seq: u64,
    images: HashMap<u64, (u64, Arc<Bgra>)>,
    by_age: BTreeMap<u64, u64>,
}

impl Default for ImageCaches {
    fn default() -> Self {
        Self::with_capacity_pixels(PIXMAP_CACHE_PIXELS as u64)
    }
}

impl ImageCaches {
    pub fn with_capacity_pixels(capacity: u64) -> Self {
        ImageCaches {
            stats: DisplayStats::default(),
            capacity,
            used: 0,
            seq: 0,
            images: HashMap::new(),
            by_age: BTreeMap::new(),
        }
    }

    fn remove(&mut self, id: u64) {
        if let Some((age, img)) = self.images.remove(&id) {
            self.by_age.remove(&age);
            self.used -= img.width as u64 * img.height as u64;
        }
    }

    fn clear(&mut self) {
        self.images.clear();
        self.by_age.clear();
        self.used = 0;
    }

    fn get(&mut self, id: u64) -> Option<Arc<Bgra>> {
        let (age, img) = self.images.get_mut(&id)?;
        self.by_age.remove(age);
        self.seq += 1;
        *age = self.seq;
        self.by_age.insert(self.seq, id);
        Some(img.clone())
    }

    fn insert(&mut self, id: u64, img: Arc<Bgra>) {
        self.remove(id);
        let px = img.width as u64 * img.height as u64;
        if px > self.capacity {
            return;
        }
        while self.used + px > self.capacity {
            let Some((_, oldest)) = self.by_age.pop_first() else {
                break;
            };
            if let Some((_, old)) = self.images.remove(&oldest) {
                self.used -= old.width as u64 * old.height as u64;
            }
        }
        self.seq += 1;
        self.used += px;
        self.by_age.insert(self.seq, id);
        self.images.insert(id, (self.seq, img));
    }
}

/// Bounds-checked little-endian reader over a message body.
struct Cur<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Cur<'a> {
    fn at(b: &'a [u8], p: usize) -> Result<Self, SpiceError> {
        if p > b.len() {
            return Err(SpiceError::Malformed("offset outside the message"));
        }
        Ok(Cur { b, p })
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], SpiceError> {
        let end = self.p.checked_add(n).filter(|&e| e <= self.b.len());
        let s = &self.b[self.p..end.ok_or(SpiceError::Malformed("short display message"))?];
        self.p += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, SpiceError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, SpiceError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, SpiceError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn i32(&mut self) -> Result<i32, SpiceError> {
        Ok(self.u32()? as i32)
    }
    fn u64(&mut self) -> Result<u64, SpiceError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    /// `SpiceRect` (top, left, bottom, right).
    fn rect(&mut self) -> Result<Area, SpiceError> {
        let (top, left, bottom, right) = (self.i32()?, self.i32()?, self.i32()?, self.i32()?);
        Ok(Area {
            left: left as i64,
            top: top as i64,
            right: right as i64,
            bottom: bottom as i64,
        })
    }
}

/// `SpiceMsgDisplayBase`: surface id, box, clip.
struct Base {
    surface: u32,
    bx: Area,
    clip: Option<Vec<Area>>,
}

fn base(c: &mut Cur) -> Result<Base, SpiceError> {
    let surface = c.u32()?;
    let bx = c.rect()?;
    let clip = match c.u8()? {
        0 => None,
        1 => {
            let n = c.u32()? as usize;
            // the count is checked against the bytes present before anything is allocated
            if n > MAX_CLIP_RECTS || n > (c.b.len() - c.p) / 16 {
                return Err(SpiceError::Malformed("clip rectangles beyond the message"));
            }
            Some((0..n).map(|_| c.rect()).collect::<Result<_, _>>()?)
        }
        _ => return Err(SpiceError::Malformed("bad clip type")),
    };
    Ok(Base { surface, bx, clip })
}

fn codec_err(e: CodecError) -> SpiceError {
    match e {
        CodecError::Malformed(m) | CodecError::Unsupported(m) => SpiceError::Malformed(m),
    }
}

fn check_dimensions(w: u32, h: u32) -> Result<(), SpiceError> {
    if w == 0 || h == 0 || w > MAX_SURFACE_DIMENSION || h > MAX_SURFACE_DIMENSION {
        return Err(SpiceError::Malformed("image dimensions out of range"));
    }
    Ok(())
}

/// `SpiceBitmap` after the descriptor: pixels converted to top-down BGRA with alpha 0xff for
/// formats without alpha. `Ok(None)` for formats not decoded (palettes, 1/4/8 bit, A8).
fn decode_bitmap(
    c: &mut Cur,
    w: u32,
    h: u32,
    stats: &mut DisplayStats,
) -> Result<Option<Bgra>, SpiceError> {
    let (fmt, flags) = (c.u8()?, c.u8()?);
    let (x, y, stride) = (c.u32()?, c.u32()?, c.u32()?);
    // palette: an id when it comes from the cache, otherwise an offset
    if flags & BITMAP_PAL_FROM_CACHE != 0 {
        c.u64()?;
    } else {
        c.u32()?;
    }
    let bpp = match fmt {
        BITMAP_16BIT => 2,
        BITMAP_24BIT => 3,
        BITMAP_32BIT | BITMAP_RGBA => 4,
        _ => {
            stats.other("bitmap_format");
            return Ok(None);
        }
    };
    if (x, y) != (w, h) {
        return Err(SpiceError::Malformed(
            "bitmap size differs from its descriptor",
        ));
    }
    let row = w as usize * bpp;
    if (stride as usize) < row {
        return Err(SpiceError::Malformed("bitmap stride too small"));
    }
    // the pixel data must be in the message: that bounds the allocation below
    let data = c.take(stride as usize * h as usize)?;
    let mut pixels = vec![0u8; w as usize * h as usize * 4];
    for (i, out) in pixels.chunks_exact_mut(w as usize * 4).enumerate() {
        let src_row = if flags & BITMAP_TOP_DOWN != 0 {
            i
        } else {
            h as usize - 1 - i
        };
        let src = &data[src_row * stride as usize..][..row];
        for (o, s) in out
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src.chunks_exact(bpp))
        {
            match fmt {
                BITMAP_32BIT => o.copy_from_slice(&[s[0], s[1], s[2], 0xff]),
                BITMAP_RGBA => o.copy_from_slice(s),
                BITMAP_24BIT => o.copy_from_slice(&[s[0], s[1], s[2], 0xff]),
                _ => {
                    // 0555 little endian
                    let p = u16::from_le_bytes([s[0], s[1]]) as u32;
                    let ch = |v: u32| ((v << 3) | (v >> 2)) as u8;
                    o.copy_from_slice(&[ch(p & 31), ch(p >> 5 & 31), ch(p >> 10 & 31), 0xff]);
                }
            }
        }
    }
    Ok(Some(Bgra {
        width: w,
        height: h,
        pixels,
    }))
}

/// The `SpiceImage` at `off`, decoded (and cached when it asks for it). `Ok(None)` when it is
/// of a kind not handled here; that is counted in the stats.
fn read_image(
    b: &[u8],
    off: usize,
    caches: &mut ImageCaches,
) -> Result<Option<Arc<Bgra>>, SpiceError> {
    let mut c = Cur::at(b, off)?;
    let (id, ty, flags, w, h) = (c.u64()?, c.u8()?, c.u8()?, c.u32()?, c.u32()?);
    let img = match ty {
        IMAGE_FROM_CACHE | IMAGE_FROM_CACHE_LOSSLESS => {
            return Ok(match caches.get(id) {
                Some(i) => Some(i),
                None => {
                    caches.stats.other("cache_miss");
                    None
                }
            });
        }
        IMAGE_BITMAP => {
            check_dimensions(w, h)?;
            decode_bitmap(&mut c, w, h, &mut caches.stats)?
        }
        IMAGE_LZ_RGB => {
            check_dimensions(w, h)?;
            let size = c.u32()? as usize;
            let stream = c.take(size)?;
            // refuse sizes the stream cannot possibly produce before allocating them
            if w as u64 * h as u64 > (size as u64 + 1) * lz::MAX_PIXELS_PER_BYTE {
                return Err(SpiceError::Malformed(
                    "LZ image larger than its data can produce",
                ));
            }
            let mut pixels = vec![0u8; w as usize * h as usize * 4];
            lz::decode_lz(stream, &mut pixels, w, h).map_err(codec_err)?;
            Some(Bgra {
                width: w,
                height: h,
                pixels,
            })
        }
        other => {
            *caches.stats.skipped_images.entry(other).or_default() += 1;
            None
        }
    };
    let Some(img) = img.map(Arc::new) else {
        return Ok(None);
    };
    if flags & (FLAG_CACHE_ME | FLAG_CACHE_REPLACE_ME) != 0 {
        caches.insert(id, img.clone());
    }
    Ok(Some(img))
}

fn draw_fill(
    b: &[u8],
    surfaces: &mut HashMap<u32, Surface>,
    stats: &mut DisplayStats,
) -> Result<(), SpiceError> {
    let mut c = Cur::at(b, 0)?;
    let base = base(&mut c)?;
    let color = match c.u8()? {
        BRUSH_SOLID => c.u32()?,
        _ => return stats.skip("brush"),
    };
    let rop = c.u16()?;
    c.take(1 + 8)?; // mask flags, pos
    let mask_bitmap = c.u32()?;
    if rop != ROP_PUT {
        return stats.skip("rop");
    }
    if mask_bitmap != 0 {
        return stats.skip("mask");
    }
    match surfaces.get_mut(&base.surface) {
        // xRGB / ARGB little endian is B, G, R, A in memory (alpha is dropped on xRGB surfaces)
        Some(s) => s.fill(base.bx, base.clip.as_deref(), color.to_le_bytes()),
        None => stats.other("no_surface"),
    }
    Ok(())
}

fn draw_copy(
    b: &[u8],
    surfaces: &mut HashMap<u32, Surface>,
    caches: &mut ImageCaches,
) -> Result<(), SpiceError> {
    let mut c = Cur::at(b, 0)?;
    let base = base(&mut c)?;
    let src_off = c.u32()? as usize;
    let area = c.rect()?;
    let rop = c.u16()?;
    c.take(1)?; // scale mode: nearest neighbour whatever it says
    c.take(1 + 8)?; // mask flags, pos
    let mask_bitmap = c.u32()?;
    // decode (and cache) the image even when the draw is skipped: later draws may refer to it
    let Some(img) = read_image(b, src_off, caches)? else {
        return Ok(());
    };
    if rop != ROP_PUT {
        return caches.stats.skip("rop");
    }
    if mask_bitmap != 0 {
        return caches.stats.skip("mask");
    }
    if area.left < 0
        || area.top < 0
        || area.right > img.width as i64
        || area.bottom > img.height as i64
    {
        return Err(SpiceError::Malformed("src_area outside the image"));
    }
    match surfaces.get_mut(&base.surface) {
        Some(s) => s.blit(base.bx, base.clip.as_deref(), &img, area),
        None => caches.stats.other("no_surface"),
    }
    Ok(())
}

fn copy_bits(
    b: &[u8],
    surfaces: &mut HashMap<u32, Surface>,
    stats: &mut DisplayStats,
) -> Result<(), SpiceError> {
    let mut c = Cur::at(b, 0)?;
    let base = base(&mut c)?;
    let (sx, sy) = (c.i32()? as i64, c.i32()? as i64);
    let Some(s) = surfaces.get_mut(&base.surface) else {
        return stats.skip("no_surface");
    };
    let src = Area {
        left: sx,
        top: sy,
        right: sx + base.bx.width(),
        bottom: sy + base.bx.height(),
    };
    // a copy of the source first, so overlapping moves are right
    match s.extract(src) {
        Some(img) => {
            let all = Area {
                left: 0,
                top: 0,
                right: img.width as i64,
                bottom: img.height as i64,
            };
            s.blit(base.bx, base.clip.as_deref(), &img, all);
        }
        None => stats.other("copy_bits_source"),
    }
    Ok(())
}

/// Creates (or replaces) surface `id`, after checking the id count and the total pixel
/// budget, both before anything is allocated.
fn insert_surface(
    surfaces: &mut HashMap<u32, Surface>,
    id: u32,
    w: u32,
    h: u32,
    has_alpha: bool,
    primary: bool,
) -> Result<(), SpiceError> {
    if !surfaces.contains_key(&id) && surfaces.len() >= MAX_SURFACES {
        return Err(SpiceError::Malformed("too many surfaces"));
    }
    if w > MAX_SURFACE_DIMENSION || h > MAX_SURFACE_DIMENSION {
        return Err(SpiceError::Malformed("surface too large"));
    }
    let others: u64 = surfaces
        .iter()
        .filter(|(k, _)| **k != id)
        .map(|(_, s)| s.pixels.len() as u64)
        .sum();
    if others + w as u64 * h as u64 * 4 > MAX_SURFACE_BYTES {
        return Err(SpiceError::Malformed("surfaces exceed the memory budget"));
    }
    // the old surface goes first, so both never sit in memory together
    surfaces.remove(&id);
    let mut s = Surface::new(w, h, has_alpha)?;
    s.primary = primary;
    surfaces.insert(id, s);
    Ok(())
}

fn surface_create(b: &[u8], surfaces: &mut HashMap<u32, Surface>) -> Result<(), SpiceError> {
    let mut c = Cur::at(b, 0)?;
    let (id, w, h, fmt, flags) = (c.u32()?, c.u32()?, c.u32()?, c.u32()?, c.u32()?);
    let has_alpha = fmt == SURFACE_FMT_32_ARGB;
    insert_surface(
        surfaces,
        id,
        w,
        h,
        has_alpha,
        flags & SURFACE_FLAG_PRIMARY != 0,
    )
}

fn inval_list(b: &[u8], caches: &mut ImageCaches) -> Result<(), SpiceError> {
    // SpiceResourceList: count u16, then count x { type u8, id u64 }
    let mut c = Cur::at(b, 0)?;
    let n = c.u16()? as usize;
    let list = c.take(n * 9)?;
    for r in list.as_chunks::<9>().0 {
        if r[0] == RESOURCE_PIXMAP {
            caches.remove(u64::from_le_bytes(r[1..9].try_into().unwrap()));
        }
    }
    Ok(())
}

/// Handles one display channel message (`msg` is type and body). Types up to 100 belong to
/// `common::handle`. Unknown or unsupported messages are counted in `caches.stats` and
/// skipped; a damaged message is an `Err`. Never replies: the result is empty.
pub fn handle_display(
    msg: (u16, &[u8]),
    surfaces: &mut HashMap<u32, Surface>,
    caches: &mut ImageCaches,
) -> Result<Vec<Outgoing>, SpiceError> {
    let (ty, b) = msg;
    match ty {
        ..=100 | MSG_MARK | MSG_INVAL_PALETTE | MSG_INVAL_ALL_PALETTES | MSG_MONITORS_CONFIG => {}
        MSG_MODE => {
            // pre-surface servers: x_res, y_res, bits describe the primary surface 0
            let mut c = Cur::at(b, 0)?;
            let (w, h, _bits) = (c.u32()?, c.u32()?, c.u32()?);
            insert_surface(surfaces, 0, w, h, false, true)?;
        }
        MSG_RESET => {
            surfaces.clear();
            caches.clear();
        }
        MSG_COPY_BITS => copy_bits(b, surfaces, &mut caches.stats)?,
        MSG_INVAL_LIST => inval_list(b, caches)?,
        MSG_INVAL_ALL_PIXMAPS => caches.clear(),
        MSG_DRAW_FILL => draw_fill(b, surfaces, &mut caches.stats)?,
        MSG_DRAW_COPY => draw_copy(b, surfaces, caches)?,
        MSG_SURFACE_CREATE => surface_create(b, surfaces)?,
        MSG_SURFACE_DESTROY => {
            surfaces.remove(&Cur::at(b, 0)?.u32()?);
        }
        _ => *caches.stats.skipped_messages.entry(ty).or_default() += 1,
    }
    Ok(Vec::new())
}
