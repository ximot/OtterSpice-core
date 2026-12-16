//! LZ image decoder (`SPICE_IMAGE_TYPE_LZ_RGB`), RGB16, RGB24, RGB32 and RGBA streams.
//!
//! Ported from spice-common (https://gitlab.freedesktop.org/spice/spice-common):
//! `common/lz.c` (`lz_decode_begin`, `lz_decode`) and `common/lz_decompress_tmpl.c`,
//! Copyright (C) 2009 Red Hat, Inc. and/or its affiliates, LGPL-2.1-or-later (this crate's
//! licence too). That code incorporates work by Ariya Hidayat (QuickLZ-derived,
//! MIT-style licence): "Permission is hereby granted, free of charge, to any person obtaining
//! a copy of this software ... The above copyright notice and this permission notice shall be
//! included in all copies or substantial portions of the Software."
//! Copyright (C) 2005-2007 Ariya Hidayat (ariya@kde.org).
//!
//! Differences from the C code: errors are values, never aborts; palette (PLT) and alpha-only
//! (A8, XXXA) streams are refused; the output is always top-down BGRA with 8-bit alpha, so
//! RGB16/RGB24/RGB32 get alpha 0xff and a bottom-up stream is flipped here.

use super::CodecError;

const LZ_MAGIC: u32 = 0x2020_5a4c;
const LZ_VERSION: u32 = 0x0001_0001;
/// `LZ_MAX_IMAGE_DIMENSION`.
const MAX_DIMENSION: u32 = 16384;
const MAX_COPY: u32 = 32;
const MAX_DISTANCE: u64 = 8191;
const HEADER_LEN: usize = 28;

const TYPE_RGB16: u32 = 6;
const TYPE_RGB24: u32 = 7;
const TYPE_RGB32: u32 = 8;
const TYPE_RGBA: u32 = 9;

/// Upper bound of decoded pixels per input byte: a reference grows by at most 255 per extra
/// length byte. Lets callers refuse "bombs" before allocating the output.
pub const MAX_PIXELS_PER_BYTE: u64 = 260;

struct Reader<'a> {
    d: &'a [u8],
    p: usize,
}

impl Reader<'_> {
    fn u8(&mut self) -> Result<u8, CodecError> {
        let b = *self
            .d
            .get(self.p)
            .ok_or(CodecError::Malformed("lz: no more bytes"))?;
        self.p += 1;
        Ok(b)
    }
    fn be32(&mut self) -> Result<u32, CodecError> {
        Ok(u32::from_be_bytes([
            self.u8()?,
            self.u8()?,
            self.u8()?,
            self.u8()?,
        ]))
    }
}

/// Reads one literal pixel of the compressed stream into a BGRA pixel.
type Literal = fn(&mut Reader, &mut [u8]) -> Result<(), CodecError>;

fn lit_rgb(r: &mut Reader, px: &mut [u8]) -> Result<(), CodecError> {
    px.copy_from_slice(&[r.u8()?, r.u8()?, r.u8()?, 0xff]);
    Ok(())
}

fn lit_rgb16(r: &mut Reader, px: &mut [u8]) -> Result<(), CodecError> {
    // two bytes, big endian 0RRRRRGG GGGBBBBB, expanded like `lz_rgb16_to_rgb32_decompress`
    let hi = r.u8()? as u32;
    let lo = r.u8()? as u32;
    let g = ((hi << 6 | lo >> 2) & !0x07) as u8;
    px[0] = (lo << 3 | (lo >> 2) & 0x07) as u8;
    px[1] = g | g >> 5;
    px[2] = ((hi << 1) & !0x07 | (hi >> 4) & 0x07) as u8;
    px[3] = 0xff;
    Ok(())
}

fn lit_alpha(r: &mut Reader, px: &mut [u8]) -> Result<(), CodecError> {
    px[3] = r.u8()?;
    Ok(())
}

/// `FNAME(decompress)` of lz_decompress_tmpl.c over BGRA pixels. `len_bias` is the fix-up of
/// the reference length (1 for RGB24/32, 2 for RGB16, 3 for the alpha stream); `alpha_only`
/// makes references copy just the alpha byte.
fn decompress(
    r: &mut Reader,
    out: &mut [u8],
    len_bias: u64,
    alpha_only: bool,
    literal: Literal,
) -> Result<(), CodecError> {
    let size = out.len() / 4;
    let mut op = 0usize;
    loop {
        let ctrl = r.u8()? as u32;
        if ctrl >= MAX_COPY {
            let mut len = (ctrl >> 5) as u64 - 1;
            let mut ofs = ((ctrl & 31) << 8) as u64;
            if len == 7 - 1 {
                loop {
                    let code = r.u8()?;
                    len += code as u64;
                    if code != 255 {
                        break;
                    }
                }
            }
            let code = r.u8()?;
            ofs += code as u64;
            // match from 16-bit distance
            if code == 255 && ofs - code as u64 == 31 << 8 {
                ofs = (r.u8()? as u64) << 8;
                ofs += r.u8()? as u64;
                ofs += MAX_DISTANCE;
            }
            len += len_bias;
            ofs += 1;
            if len > (size - op) as u64 || ofs > op as u64 {
                return Err(CodecError::Malformed("lz: reference out of bounds"));
            }
            let (len, ofs) = (len as usize, ofs as usize);
            for i in op..op + len {
                let from = (i - ofs) * 4;
                if alpha_only {
                    out[i * 4 + 3] = out[from + 3];
                } else {
                    out.copy_within(from..from + 4, i * 4);
                }
            }
            op += len;
        } else {
            let count = ctrl as usize + 1;
            if count > size - op {
                return Err(CodecError::Malformed("lz: copy out of bounds"));
            }
            for px in out[op * 4..(op + count) * 4].as_chunks_mut::<4>().0 {
                literal(r, px)?;
            }
            op += count;
        }
        if op >= size {
            return Ok(());
        }
    }
}

/// Decodes an LZ stream (header included) of `width` x `height` pixels into `out`, top-down
/// BGRA (`width * height * 4` bytes). The header must agree with `width`/`height`.
pub fn decode_lz(data: &[u8], out: &mut [u8], width: u32, height: u32) -> Result<(), CodecError> {
    let mut r = Reader { d: data, p: 0 };
    if data.len() < HEADER_LEN {
        return Err(CodecError::Malformed("lz: short header"));
    }
    if r.be32()? != LZ_MAGIC {
        return Err(CodecError::Malformed("lz: bad magic"));
    }
    if r.be32()? != LZ_VERSION {
        return Err(CodecError::Malformed("lz: bad version"));
    }
    let ty = r.be32()?;
    let (w, h, stride) = (r.be32()?, r.be32()?, r.be32()?);
    let top_down = r.be32()? != 0;
    let bytes_per_pixel = match ty {
        TYPE_RGB16 => 2,
        TYPE_RGB24 => 3,
        TYPE_RGB32 | TYPE_RGBA => 4,
        1..=5 | 10 | 11 => return Err(CodecError::Unsupported("lz: palette or alpha-only image")),
        _ => return Err(CodecError::Malformed("lz: invalid image type")),
    };
    if w == 0 || w > MAX_DIMENSION || h == 0 || h > MAX_DIMENSION {
        return Err(CodecError::Malformed("lz: invalid dimensions"));
    }
    if (w, h) != (width, height) || stride != w * bytes_per_pixel {
        return Err(CodecError::Malformed(
            "lz: header differs from the image descriptor",
        ));
    }
    let n = w as usize * h as usize * 4;
    let out = out
        .get_mut(..n)
        .ok_or(CodecError::Malformed("lz: output buffer too small"))?;
    match ty {
        TYPE_RGB16 => decompress(&mut r, out, 2, false, lit_rgb16)?,
        TYPE_RGB24 | TYPE_RGB32 => decompress(&mut r, out, 1, false, lit_rgb)?,
        _ => {
            decompress(&mut r, out, 1, false, lit_rgb)?;
            decompress(&mut r, out, 3, true, lit_alpha)?;
        }
    }
    if r.p != data.len() {
        return Err(CodecError::Malformed("lz: trailing data after the stream"));
    }
    if !top_down {
        let row = w as usize * 4;
        for y in 0..h as usize / 2 {
            let (a, b) = out.split_at_mut((h as usize - 1 - y) * row);
            a[y * row..(y + 1) * row].swap_with_slice(&mut b[..row]);
        }
    }
    Ok(())
}
