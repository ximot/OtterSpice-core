//! Display surfaces: BGRA, 8 bits per channel, top-down. Surfaces without alpha
//! (`SPICE_SURFACE_FMT_32_xRGB`) always hold alpha 0xff, so the buffer can be shown as
//! `premultipliedFirst | byteOrder32Little`.

use crate::proto::SpiceError;

/// Largest surface edge accepted from the server (a surface is at most 8192 x 8192 x 4 bytes).
pub const MAX_SURFACE_DIMENSION: u32 = 8192;

/// A pixel rectangle: `x`/`y` of the top left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// An edge-based rectangle in signed 64-bit, so wire values (i32) can never overflow.
/// Left/top inclusive, right/bottom exclusive, as on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Area {
    pub left: i64,
    pub top: i64,
    pub right: i64,
    pub bottom: i64,
}

impl Area {
    pub fn width(&self) -> i64 {
        self.right - self.left
    }
    pub fn height(&self) -> i64 {
        self.bottom - self.top
    }
    fn intersect(&self, o: &Area) -> Option<Area> {
        let a = Area {
            left: self.left.max(o.left),
            top: self.top.max(o.top),
            right: self.right.min(o.right),
            bottom: self.bottom.min(o.bottom),
        };
        (a.width() > 0 && a.height() > 0).then_some(a)
    }
}

/// A decoded image: top-down BGRA, `width * height * 4` bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bgra {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

#[derive(Debug)]
pub struct Surface {
    pub width: u32,
    pub height: u32,
    /// Bytes per row (`width * 4`).
    pub stride: u32,
    pub pixels: Vec<u8>,
    /// `SPICE_SURFACE_FLAGS_PRIMARY`.
    pub primary: bool,
    has_alpha: bool,
    dirty: Option<Rect>,
}

impl Surface {
    /// New surface, opaque black (or transparent when `has_alpha`). The size is checked
    /// before anything is allocated.
    pub fn new(width: u32, height: u32, has_alpha: bool) -> Result<Surface, SpiceError> {
        if width > MAX_SURFACE_DIMENSION || height > MAX_SURFACE_DIMENSION {
            return Err(SpiceError::Malformed("surface too large"));
        }
        let mut pixels = vec![0u8; width as usize * height as usize * 4];
        if !has_alpha {
            pixels
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .for_each(|p| p[3] = 0xff);
        }
        Ok(Surface {
            width,
            height,
            stride: width * 4,
            pixels,
            primary: false,
            has_alpha,
            dirty: None,
        })
    }

    /// The union of everything drawn since the last call.
    pub fn take_dirty(&mut self) -> Option<Rect> {
        self.dirty.take()
    }

    fn mark_dirty(&mut self, a: &Area) {
        let r = Rect {
            x: a.left as u32,
            y: a.top as u32,
            width: a.width() as u32,
            height: a.height() as u32,
        };
        self.dirty = Some(match self.dirty {
            None => r,
            Some(d) => {
                let (x, y) = (d.x.min(r.x), d.y.min(r.y));
                Rect {
                    x,
                    y,
                    width: (d.x + d.width).max(r.x + r.width) - x,
                    height: (d.y + d.height).max(r.y + r.height) - y,
                }
            }
        });
    }

    pub(crate) fn fill(&mut self, bx: Area, clip: Option<&[Area]>, bgra: [u8; 4]) {
        let color = if self.has_alpha {
            bgra
        } else {
            [bgra[0], bgra[1], bgra[2], 0xff]
        };
        let (w, h) = (self.width as usize, self.height);
        let pixels = &mut self.pixels;
        let drawn = visit_spans(w as i64, h as i64, bx, clip, |y, x0, x1| {
            let at = (y as usize * w + x0 as usize) * 4;
            for px in pixels[at..at + (x1 - x0) as usize * 4]
                .as_chunks_mut::<4>()
                .0
            {
                px.copy_from_slice(&color);
            }
        });
        if let Some(a) = drawn {
            self.mark_dirty(&a);
        }
    }

    /// Draws `area` of `src` into `bx` (nearest-neighbour when the sizes differ). `area` must
    /// lie inside `src`.
    pub(crate) fn blit(&mut self, bx: Area, clip: Option<&[Area]>, src: &Bgra, area: Area) {
        let (bw, bh, sw, sh) = (bx.width(), bx.height(), area.width(), area.height());
        if bw <= 0 || bh <= 0 || sw <= 0 || sh <= 0 {
            return;
        }
        let same_size = (bw, bh) == (sw, sh);
        let (w, h, has_alpha) = (self.width as usize, self.height, self.has_alpha);
        let pixels = &mut self.pixels;
        let drawn = visit_spans(w as i64, h as i64, bx, clip, |y, x0, x1| {
            let sy = area.top + (y - bx.top) * sh / bh;
            let src_row = sy as usize * src.width as usize * 4;
            let at = (y as usize * w + x0 as usize) * 4;
            let dst = &mut pixels[at..at + (x1 - x0) as usize * 4];
            if same_size {
                let from = src_row + (area.left + x0 - bx.left) as usize * 4;
                dst.copy_from_slice(&src.pixels[from..from + dst.len()]);
            } else {
                for (i, px) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let sx = area.left + (x0 - bx.left + i as i64) * sw / bw;
                    let from = src_row + sx as usize * 4;
                    px.copy_from_slice(&src.pixels[from..from + 4]);
                }
            }
            if !has_alpha {
                dst.as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .for_each(|px| px[3] = 0xff);
            }
        });
        if let Some(a) = drawn {
            self.mark_dirty(&a);
        }
    }

    /// A copy of `a` as an image, or `None` when `a` is not entirely inside the surface.
    pub(crate) fn extract(&self, a: Area) -> Option<Bgra> {
        let inside = a.left >= 0
            && a.top >= 0
            && a.right <= self.width as i64
            && a.bottom <= self.height as i64
            && a.width() > 0
            && a.height() > 0;
        if !inside {
            return None;
        }
        let (w, h) = (a.width() as usize, a.height() as usize);
        let mut pixels = Vec::with_capacity(w * h * 4);
        for y in a.top as usize..a.bottom as usize {
            let at = (y * self.width as usize + a.left as usize) * 4;
            pixels.extend_from_slice(&self.pixels[at..at + w * 4]);
        }
        Some(Bgra {
            width: w as u32,
            height: h as u32,
            pixels,
        })
    }
}

/// Calls `f(y, x0, x1)` for each maximal run of pixels that lie in `bx`, inside the `w` x `h`
/// surface and inside the clip (an empty clip list clips everything). Every pixel is visited
/// at most once however much the clip rectangles overlap, so the work is bounded by the box
/// area plus rows x rectangles. Returns the bounding box of what was visited.
fn visit_spans(
    w: i64,
    h: i64,
    bx: Area,
    clip: Option<&[Area]>,
    mut f: impl FnMut(i64, i64, i64),
) -> Option<Area> {
    let all = Area {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    let bx = bx.intersect(&all)?;
    let mut rects: Vec<Area> = match clip {
        None => vec![bx],
        Some(rs) => rs.iter().filter_map(|c| bx.intersect(c)).collect(),
    };
    let bbox = rects.iter().copied().reduce(|a, b| Area {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    })?;
    rects.sort_by_key(|r| r.left);
    for y in bbox.top..bbox.bottom {
        let mut run: Option<(i64, i64)> = None;
        for r in rects.iter().filter(|r| r.top <= y && y < r.bottom) {
            run = match run {
                Some((a, b)) if r.left <= b => Some((a, b.max(r.right))),
                Some((a, b)) => {
                    f(y, a, b);
                    Some((r.left, r.right))
                }
                None => Some((r.left, r.right)),
            };
        }
        if let Some((a, b)) = run {
            f(y, a, b);
        }
    }
    Some(bbox)
}
