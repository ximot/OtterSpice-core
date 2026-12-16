//! Display channel: surfaces, draw ops, raw and LZ bitmaps, image cache. Pure functions on bytes.

use std::{collections::HashMap, io::Read, path::Path};

use otterspice_core::{
    channels::display::{
        ImageCaches, display_init, display_start, handle_display, preferred_compression_lz,
    },
    codecs::lz::decode_lz,
    proto::consts::*,
    surface::{Rect, Surface},
};

// Wire constants used by the tests, from spice-protocol enums.h.
const MSG_MODE: u16 = 101;
const MSG_RESET: u16 = 103;
const MSG_COPY_BITS: u16 = 104;
const MSG_INVAL_LIST: u16 = 105;
const MSG_INVAL_ALL_PIXMAPS: u16 = 106;
const MSG_INVAL_ALL_PALETTES: u16 = 108;
const MSG_STREAM_CREATE: u16 = 122;
const MSG_DRAW_FILL: u16 = 302;
const MSG_DRAW_COPY: u16 = 304;
const MSG_SURFACE_CREATE: u16 = 314;
const MSG_SURFACE_DESTROY: u16 = 315;
const FMT_32BIT: u8 = 8;
const FMT_RGBA: u8 = 9;
const FMT_24BIT: u8 = 7;
const FMT_16BIT: u8 = 6;
const TOP_DOWN: u8 = 4;
const OP_PUT: u16 = 8;

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

struct Dpy {
    surfaces: HashMap<u32, Surface>,
    caches: ImageCaches,
}

impl Dpy {
    fn new() -> Self {
        Dpy {
            surfaces: HashMap::new(),
            caches: ImageCaches::default(),
        }
    }
    fn send(&mut self, ty: u16, body: &[u8]) {
        let out = handle_display((ty, body), &mut self.surfaces, &mut self.caches).unwrap();
        assert!(out.is_empty(), "display messages need no reply");
    }
    fn try_send(&mut self, ty: u16, body: &[u8]) -> bool {
        handle_display((ty, body), &mut self.surfaces, &mut self.caches).is_ok()
    }
    fn create(&mut self, id: u32, w: u32, h: u32) {
        self.send(MSG_SURFACE_CREATE, &u32s(&[id, w, h, 32, 1]));
    }
    fn px(&self, id: u32, x: u32, y: u32) -> [u8; 4] {
        let s = &self.surfaces[&id];
        let i = (y * s.stride + x * 4) as usize;
        s.pixels[i..i + 4].try_into().unwrap()
    }
}

/// SpiceMsgDisplayBase: surface, box (top, left, bottom, right), clip NONE or RECTS.
fn base(surface: u32, bx: [i32; 4], clip: Option<&[[i32; 4]]>) -> Vec<u8> {
    let mut b = surface.to_le_bytes().to_vec();
    b.extend(bx.iter().flat_map(|v| v.to_le_bytes()));
    match clip {
        None => b.push(0),
        Some(rs) => {
            b.push(1);
            b.extend((rs.len() as u32).to_le_bytes());
            b.extend(rs.iter().flatten().flat_map(|v| v.to_le_bytes()));
        }
    }
    b
}

/// SpiceMsgDisplayDrawCopy: base, src_bitmap offset, src_area, rop, scale, empty mask, image.
fn draw_copy(base: Vec<u8>, area: [i32; 4], rop: u16, mask_bitmap: u32, image: &[u8]) -> Vec<u8> {
    let mut b = base;
    let img_off = (b.len() + 4 + 16 + 2 + 1 + 1 + 8 + 4) as u32;
    b.extend(img_off.to_le_bytes());
    b.extend(area.iter().flat_map(|v| v.to_le_bytes()));
    b.extend(rop.to_le_bytes());
    b.push(0); // scale mode
    b.push(0); // mask flags
    b.extend([0u8; 8]); // mask pos
    b.extend(mask_bitmap.to_le_bytes());
    b.extend(image);
    b
}

/// SpiceImage descriptor: id, type, flags, width, height.
fn descriptor(id: u64, ty: u8, flags: u8, w: u32, h: u32) -> Vec<u8> {
    let mut b = id.to_le_bytes().to_vec();
    b.extend([ty, flags]);
    b.extend(w.to_le_bytes());
    b.extend(h.to_le_bytes());
    b
}

/// A BITMAP image (descriptor + SpiceBitmap with no palette).
#[allow(clippy::too_many_arguments)]
fn bitmap(
    id: u64,
    flags: u8,
    fmt: u8,
    bflags: u8,
    w: u32,
    h: u32,
    stride: u32,
    data: &[u8],
) -> Vec<u8> {
    let mut b = descriptor(id, 0, flags, w, h);
    b.extend([fmt, bflags]);
    b.extend(u32s(&[w, h, stride, 0]));
    b.extend(data);
    b
}

/// LZ stream header (all big endian): magic, version, type, width, height, stride, top_down.
fn lz_header(ty: u32, w: u32, h: u32, stride: u32, top_down: u32) -> Vec<u8> {
    [0x2020_5a4c, 0x0001_0001, ty, w, h, stride, top_down]
        .iter()
        .flat_map(|v| u32::to_be_bytes(*v))
        .collect()
}

fn lz_image(id: u64, flags: u8, w: u32, h: u32, stream: &[u8]) -> Vec<u8> {
    let mut b = descriptor(id, 101, flags, w, h);
    b.extend((stream.len() as u32).to_le_bytes());
    b.extend(stream);
    b
}

fn read_gz(p: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(p).unwrap())
        .read_to_end(&mut out)
        .unwrap();
    out
}

/// Fixture messages in recorded order: `<nnnn>-<type>.bin` or `.bin.gz`.
fn load_msgs(dir: &str) -> Vec<(u16, Vec<u8>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(dir);
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    files
        .iter()
        .map(|p| {
            let name = p.file_name().unwrap().to_str().unwrap();
            let ty = name.split(['-', '.']).nth(1).unwrap().parse().unwrap();
            let body = if name.ends_with(".gz") {
                read_gz(p)
            } else {
                std::fs::read(p).unwrap()
            };
            (ty, body)
        })
        .collect()
}

fn replay(dir: &str) -> Dpy {
    let mut d = Dpy::new();
    for (ty, body) in load_msgs(dir) {
        d.send(ty, &body);
    }
    d
}

/// BGRA surface bytes to the RGBA PNG pixel order.
fn bgra_to_rgba(p: &[u8]) -> Vec<u8> {
    p.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|c| [c[2], c[1], c[0], c[3]])
        .collect()
}

fn read_png(path: &Path) -> (u32, u32, Vec<u8>) {
    let dec = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).unwrap()));
    let mut r = dec.read_info().unwrap();
    let mut buf = vec![0; r.output_buffer_size().unwrap()];
    let info = r.next_frame(&mut buf).unwrap();
    assert_eq!(
        (info.color_type, info.bit_depth),
        (png::ColorType::Rgba, png::BitDepth::Eight)
    );
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

fn write_png(path: &Path, w: u32, h: u32, rgba: &[u8]) {
    let mut enc = png::Encoder::new(
        std::io::BufWriter::new(std::fs::File::create(path).unwrap()),
        w,
        h,
    );
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::High);
    enc.write_header().unwrap().write_image_data(rgba).unwrap();
}

/// Compares with a golden PNG; `OTTERSPICE_WRITE_GOLDEN=1` (re)writes it (once, then verified by eye).
fn assert_golden(rel: &str, w: u32, h: u32, rgba: &[u8]) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel);
    if std::env::var_os("OTTERSPICE_WRITE_GOLDEN").is_some() {
        write_png(&path, w, h, rgba);
    }
    let (gw, gh, golden) = read_png(&path);
    assert_eq!((w, h), (gw, gh), "{rel}: size");
    // byte-for-byte, but report the first differing pixel instead of dumping megabytes
    if let Some(i) = golden.iter().zip(rgba).position(|(a, b)| a != b) {
        panic!(
            "{rel}: first difference at pixel {} (x={}, y={})",
            i / 4,
            (i / 4) as u32 % w,
            (i / 4) as u32 / w
        );
    }
}

#[test]
fn display_init_is_byte_exact() {
    // SpiceMsgcDisplayInit: pixmap_cache_id u8 = 1, pixmap_cache_size i64 = 16M pixels (64 MiB / 4),
    // glz_dictionary_id u8 = 1, glz_dictionary_window_size i32 = 4M pixels (16 MiB / 4).
    let m = display_init();
    assert_eq!(m.ty, SPICE_MSGC_DISPLAY_INIT);
    assert_eq!(m.ty, 101);
    assert_eq!(m.body, [1, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0x40, 0]);
}

#[test]
fn surface_create_fill_and_dirty() {
    let mut d = Dpy::new();
    d.create(0, 8, 4);
    let s = &d.surfaces[&0];
    assert_eq!(
        (s.width, s.height, s.stride, s.pixels.len()),
        (8, 4, 32, 8 * 4 * 4)
    );
    // DRAW_FILL: base, brush SOLID 0x00RRGGBB, rop PUT, mask (flags 0, pos, no bitmap)
    let mut fill = base(0, [1, 2, 3, 6], None);
    fill.push(1);
    fill.extend(0x0011_2233u32.to_le_bytes());
    fill.extend(OP_PUT.to_le_bytes());
    fill.push(0);
    fill.extend([0u8; 8]);
    fill.extend(0u32.to_le_bytes());
    d.send(MSG_DRAW_FILL, &fill);
    assert_eq!(d.px(0, 2, 1), [0x33, 0x22, 0x11, 0xff]); // inside: top 1, left 2
    assert_eq!(d.px(0, 5, 2), [0x33, 0x22, 0x11, 0xff]); // last pixel: right 6, bottom 3
    assert_eq!(d.px(0, 6, 2)[3], 0xff); // outside: opaque black
    assert_eq!(d.px(0, 6, 2)[..3], [0, 0, 0]);
    assert_eq!(d.px(0, 1, 1)[..3], [0, 0, 0]);
    let s = d.surfaces.get_mut(&0).unwrap();
    assert_eq!(
        s.take_dirty(),
        Some(Rect {
            x: 2,
            y: 1,
            width: 4,
            height: 2
        })
    );
    assert_eq!(s.take_dirty(), None);
}

#[test]
fn surface_recreate_after_guest_reboot() {
    let mut d = replay("rec-linux/display");
    assert_eq!((d.surfaces[&0].width, d.surfaces[&0].height), (1280, 800));
    d.send(MSG_SURFACE_DESTROY, &u32s(&[0]));
    assert!(d.surfaces.is_empty());
    d.send(MSG_SURFACE_CREATE, &u32s(&[0, 1024, 768, 32, 1]));
    let mut fill = base(0, [0, 0, 768, 1024], None);
    fill.push(1);
    fill.extend(0x00ff_8000u32.to_le_bytes());
    fill.extend(OP_PUT.to_le_bytes());
    fill.push(0);
    fill.extend([0u8; 12]);
    d.send(MSG_DRAW_FILL, &fill);
    let s = &d.surfaces[&0];
    assert_eq!((s.width, s.height, s.stride), (1024, 768, 4096));
    assert_eq!(d.px(0, 0, 0), [0x00, 0x80, 0xff, 0xff]);
    assert_eq!(d.px(0, 1023, 767), [0x00, 0x80, 0xff, 0xff]);
    // destroying a missing surface and creating over an existing one are not errors
    d.send(MSG_SURFACE_DESTROY, &u32s(&[7]));
    d.send(MSG_SURFACE_CREATE, &u32s(&[0, 16, 16, 32, 1]));
    assert_eq!(d.surfaces[&0].width, 16);
}

#[test]
fn bitmap_formats_decode_to_bgra() {
    let mut d = Dpy::new();
    d.create(0, 8, 8);
    let copy = |d: &mut Dpy, at: i32, w: u32, h: u32, img: Vec<u8>| {
        let m = draw_copy(
            base(0, [0, at, h as i32, at + w as i32], None),
            [0, 0, h as i32, w as i32],
            OP_PUT,
            0,
            &img,
        );
        d.send(MSG_DRAW_COPY, &m);
    };
    // 32BIT (xRGB little endian): the unused byte is ignored, alpha becomes opaque
    let p32 = [1, 2, 3, 0, 4, 5, 6, 0];
    copy(
        &mut d,
        0,
        2,
        1,
        bitmap(1, 0, FMT_32BIT, TOP_DOWN, 2, 1, 8, &p32),
    );
    assert_eq!(d.px(0, 0, 0), [1, 2, 3, 0xff]);
    assert_eq!(d.px(0, 1, 0), [4, 5, 6, 0xff]);
    // 24BIT: B, G, R; stride 8 for width 2 (padding row bytes)
    let p24 = [10, 20, 30, 40, 50, 60, 0, 0];
    copy(
        &mut d,
        2,
        2,
        1,
        bitmap(2, 0, FMT_24BIT, TOP_DOWN, 2, 1, 8, &p24),
    );
    assert_eq!(d.px(0, 2, 0), [10, 20, 30, 0xff]);
    assert_eq!(d.px(0, 3, 0), [40, 50, 60, 0xff]);
    // 16BIT 0555 little endian: red 31, green 31, blue 31 -> 0xff
    let (r, g, b) = (0x7c00u16, 0x03e0u16, 0x001fu16);
    let p16: Vec<u8> = [r, g, b, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
    copy(
        &mut d,
        4,
        4,
        1,
        bitmap(3, 0, FMT_16BIT, TOP_DOWN, 4, 1, 8, &p16),
    );
    assert_eq!(d.px(0, 4, 0), [0, 0, 0xff, 0xff]);
    assert_eq!(d.px(0, 5, 0), [0, 0xff, 0, 0xff]);
    assert_eq!(d.px(0, 6, 0), [0xff, 0, 0, 0xff]);
    assert_eq!(d.px(0, 7, 0), [0, 0, 0, 0xff]);
    // RGBA keeps its alpha in a surface without alpha only as opaque
    let pa = [7, 8, 9, 0x40];
    copy(
        &mut d,
        0,
        1,
        1,
        bitmap(4, 0, FMT_RGBA, TOP_DOWN, 1, 1, 4, &pa),
    );
    assert_eq!(d.px(0, 0, 0), [7, 8, 9, 0xff]);
    // without TOP_DOWN the rows are stored bottom first
    let two = [1, 1, 1, 0, 2, 2, 2, 0]; // row 0 = bottom, row 1 = top
    copy(&mut d, 0, 1, 2, bitmap(5, 0, FMT_32BIT, 0, 1, 2, 4, &two));
    assert_eq!(d.px(0, 0, 0)[..3], [2, 2, 2]);
    assert_eq!(d.px(0, 0, 1)[..3], [1, 1, 1]);
}

#[test]
fn rgba_alpha_is_kept_on_argb_surface() {
    let mut d = Dpy::new();
    d.send(MSG_SURFACE_CREATE, &u32s(&[0, 2, 1, 96, 1])); // 32_ARGB
    assert_eq!(d.px(0, 0, 0), [0, 0, 0, 0]);
    let img = bitmap(1, 0, FMT_RGBA, TOP_DOWN, 1, 1, 4, &[7, 8, 9, 0x40]);
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(base(0, [0, 0, 1, 1], None), [0, 0, 1, 1], OP_PUT, 0, &img),
    );
    assert_eq!(d.px(0, 0, 0), [7, 8, 9, 0x40]);
    // 32BIT has no alpha: opaque even on an ARGB surface
    let img = bitmap(2, 0, FMT_32BIT, TOP_DOWN, 1, 1, 4, &[1, 2, 3, 0]);
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(base(0, [0, 1, 1, 2], None), [0, 0, 1, 1], OP_PUT, 0, &img),
    );
    assert_eq!(d.px(0, 1, 0), [1, 2, 3, 0xff]);
}

#[test]
fn draw_copy_clips_to_rects_and_surface() {
    let mut d = Dpy::new();
    d.create(0, 4, 4);
    let data: Vec<u8> = (0..16).flat_map(|_| [9, 9, 9, 0]).collect();
    let img = bitmap(1, 0, FMT_32BIT, TOP_DOWN, 4, 4, 16, &data);
    // box hangs over the left/top edge by 2, clip keeps only a 1x1 rect at (1, 1)
    let m = draw_copy(
        base(0, [-2, -2, 2, 2], Some(&[[1, 1, 2, 2]])),
        [0, 0, 4, 4],
        OP_PUT,
        0,
        &img,
    );
    d.send(MSG_DRAW_COPY, &m);
    assert_eq!(d.px(0, 1, 1)[..3], [9, 9, 9]);
    assert_eq!(d.px(0, 0, 0)[..3], [0, 0, 0]);
    assert_eq!(d.px(0, 1, 0)[..3], [0, 0, 0]);
    assert_eq!(
        d.surfaces.get_mut(&0).unwrap().take_dirty(),
        Some(Rect {
            x: 1,
            y: 1,
            width: 1,
            height: 1
        })
    );
    // box entirely outside: nothing drawn, nothing dirty
    let m = draw_copy(
        base(0, [10, 10, 14, 14], None),
        [0, 0, 4, 4],
        OP_PUT,
        0,
        &img,
    );
    d.send(MSG_DRAW_COPY, &m);
    assert_eq!(d.surfaces.get_mut(&0).unwrap().take_dirty(), None);
}

#[test]
fn draw_copy_scales_nearest() {
    let mut d = Dpy::new();
    d.create(0, 4, 2);
    let img = bitmap(
        1,
        0,
        FMT_32BIT,
        TOP_DOWN,
        2,
        1,
        8,
        &[1, 0, 0, 0, 2, 0, 0, 0],
    );
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(base(0, [0, 0, 2, 4], None), [0, 0, 1, 2], OP_PUT, 0, &img),
    );
    let row: Vec<u8> = (0..4).map(|x| d.px(0, x, 1)[0]).collect();
    assert_eq!(row, [1, 1, 2, 2]);
}

#[test]
fn copy_bits_handles_overlap() {
    let mut d = Dpy::new();
    d.create(0, 4, 1);
    let data = [1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0];
    let img = bitmap(1, 0, FMT_32BIT, TOP_DOWN, 4, 1, 16, &data);
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(base(0, [0, 0, 1, 4], None), [0, 0, 1, 4], OP_PUT, 0, &img),
    );
    // COPY_BITS: base (box = destination), src_pos (x, y); move [0,3) right by one
    let mut cb = base(0, [0, 1, 1, 4], None);
    cb.extend(u32s(&[0, 0]));
    d.send(MSG_COPY_BITS, &cb);
    let row: Vec<u8> = (0..4).map(|x| d.px(0, x, 0)[0]).collect();
    assert_eq!(row, [1, 1, 2, 3]);
}

#[test]
fn mode_and_reset() {
    let mut d = Dpy::new();
    d.send(MSG_MODE, &u32s(&[640, 480, 32]));
    assert_eq!((d.surfaces[&0].width, d.surfaces[&0].height), (640, 480));
    d.send(MSG_RESET, &[]);
    assert!(d.surfaces.is_empty());
}

#[test]
fn image_cache_roundtrip_and_invalidation() {
    let mut d = Dpy::new();
    d.create(0, 4, 1);
    let img = bitmap(0x77, 1, FMT_32BIT, TOP_DOWN, 1, 1, 4, &[5, 6, 7, 0]); // CACHE_ME
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(base(0, [0, 0, 1, 1], None), [0, 0, 1, 1], OP_PUT, 0, &img),
    );
    let from_cache = |id: u64| descriptor(id, 103, 0, 1, 1); // SPICE_IMAGE_TYPE_FROM_CACHE
    let at = |x: i32| {
        draw_copy(
            base(0, [0, x, 1, x + 1], None),
            [0, 0, 1, 1],
            OP_PUT,
            0,
            &from_cache(0x77),
        )
    };
    d.send(MSG_DRAW_COPY, &at(1));
    assert_eq!(d.px(0, 1, 0), [5, 6, 7, 0xff]);
    // INVAL_LIST: count u16, then ResourceID { type u8 = PIXMAP (1), id u64 }
    let mut inval = 1u16.to_le_bytes().to_vec();
    inval.push(1);
    inval.extend(0x77u64.to_le_bytes());
    d.send(MSG_INVAL_LIST, &inval);
    d.send(MSG_DRAW_COPY, &at(2)); // miss: skipped, not an error
    assert_eq!(d.px(0, 2, 0)[..3], [0, 0, 0]);
    assert_eq!(d.caches.stats.skipped_other.get("cache_miss"), Some(&1));
    // INVAL_ALL_PIXMAPS (wait list, empty) and INVAL_ALL_PALETTES are accepted
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(base(0, [0, 0, 1, 1], None), [0, 0, 1, 1], OP_PUT, 0, &img),
    );
    d.send(MSG_INVAL_ALL_PIXMAPS, &[0]);
    d.send(MSG_DRAW_COPY, &at(3));
    assert_eq!(d.caches.stats.skipped_other.get("cache_miss"), Some(&2));
    d.send(MSG_INVAL_ALL_PALETTES, &[]);
}

#[test]
fn image_cache_is_limited_by_display_init_size() {
    let mut d = Dpy::new();
    d.caches = ImageCaches::with_capacity_pixels(3);
    d.create(0, 4, 1);
    for id in 1..=4u64 {
        let img = bitmap(id, 1, FMT_32BIT, TOP_DOWN, 1, 1, 4, &[id as u8, 0, 0, 0]);
        d.send(
            MSG_DRAW_COPY,
            &draw_copy(base(0, [0, 0, 1, 1], None), [0, 0, 1, 1], OP_PUT, 0, &img),
        );
    }
    // 4 one-pixel images into a 3-pixel cache: the oldest (1) is gone, 2..=4 remain
    let lookup = |d: &mut Dpy, id: u64| {
        let m = draw_copy(
            base(0, [0, 1, 1, 2], None),
            [0, 0, 1, 1],
            OP_PUT,
            0,
            &descriptor(id, 103, 0, 1, 1),
        );
        d.send(MSG_DRAW_COPY, &m);
        d.px(0, 1, 0)[0]
    };
    assert_eq!(lookup(&mut d, 4), 4);
    assert_eq!(lookup(&mut d, 2), 2);
    assert_eq!(d.caches.stats.skipped_other.get("cache_miss"), None);
    let before = lookup(&mut d, 1);
    assert_eq!(before, 2, "pixel unchanged after a miss");
    assert_eq!(d.caches.stats.skipped_other.get("cache_miss"), Some(&1));
    // an image larger than the whole cache is drawn but not cached
    let big = bitmap(9, 1, FMT_32BIT, TOP_DOWN, 4, 1, 16, &[0u8; 16]);
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(base(0, [0, 0, 1, 4], None), [0, 0, 1, 4], OP_PUT, 0, &big),
    );
}

#[test]
fn unsupported_things_are_skipped_and_counted() {
    let mut d = Dpy::new();
    d.create(0, 4, 1);
    // QUIC image (type 1), unknown message type, stream create, masked copy, XOR rop
    let quic = descriptor(1, 1, 0, 1, 1);
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(base(0, [0, 0, 1, 1], None), [0, 0, 1, 1], OP_PUT, 0, &quic),
    );
    d.send(999, &[1, 2, 3]);
    d.send(MSG_STREAM_CREATE, &[0; 40]);
    let img = bitmap(1, 0, FMT_32BIT, TOP_DOWN, 1, 1, 4, &[1, 1, 1, 0]);
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(
            base(0, [0, 0, 1, 1], None),
            [0, 0, 1, 1],
            OP_PUT,
            12345,
            &img,
        ),
    );
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(base(0, [0, 0, 1, 1], None), [0, 0, 1, 1], 1 << 4, 0, &img),
    );
    // 8BIT palette bitmaps are not decoded
    let pal = bitmap(2, 0, 5, TOP_DOWN, 1, 1, 4, &[0, 0, 0, 0]);
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(base(0, [0, 0, 1, 1], None), [0, 0, 1, 1], OP_PUT, 0, &pal),
    );
    assert_eq!(d.px(0, 0, 0)[..3], [0, 0, 0]);
    let st = &d.caches.stats;
    assert_eq!(st.skipped_images.get(&1), Some(&1));
    assert_eq!(st.skipped_messages.get(&999), Some(&1));
    assert_eq!(st.skipped_messages.get(&MSG_STREAM_CREATE), Some(&1));
    assert_eq!(st.skipped_other.get("mask"), Some(&1));
    assert_eq!(st.skipped_other.get("rop"), Some(&1));
    assert_eq!(st.skipped_other.get("bitmap_format"), Some(&1));
    // a draw for a surface that does not exist is skipped too
    d.send(
        MSG_DRAW_COPY,
        &draw_copy(base(5, [0, 0, 1, 1], None), [0, 0, 1, 1], OP_PUT, 0, &img),
    );
    assert_eq!(d.caches.stats.skipped_other.get("no_surface"), Some(&1));
}

#[test]
fn malformed_draw_copy_does_not_panic_or_allocate_hugely() {
    let mut d = Dpy::new();
    d.create(0, 16, 16);
    let data = [0u8; 16 * 4];
    let good = draw_copy(
        base(0, [0, 0, 4, 4], Some(&[[0, 0, 4, 4]])),
        [0, 0, 4, 4],
        OP_PUT,
        0,
        &bitmap(1, 1, FMT_32BIT, TOP_DOWN, 4, 4, 16, &data[..64]),
    );
    assert!(d.try_send(MSG_DRAW_COPY, &good));
    // every truncation is an error or skipped, never a panic
    for n in 0..good.len() {
        let _ = d.try_send(MSG_DRAW_COPY, &good[..n]);
    }
    assert!(
        !d.try_send(MSG_DRAW_COPY, &good[..good.len() - 1]),
        "short pixel data is malformed"
    );
    // hostile clip count, hostile image dimensions, src_area outside the image, offsets out of range
    let mut huge_clip = base(0, [0, 0, 4, 4], None);
    huge_clip[20] = 1;
    huge_clip.extend(u32::MAX.to_le_bytes());
    assert!(!d.try_send(MSG_DRAW_COPY, &huge_clip));
    for (w, h, stride) in [
        (u32::MAX, u32::MAX, u32::MAX),
        (1 << 31, 2, 4),
        (100_000, 100_000, 400_000),
        (0, 0, 0),
        (4, 4, 3),
    ] {
        let img = bitmap(1, 0, FMT_32BIT, TOP_DOWN, w, h, stride, &data);
        let m = draw_copy(base(0, [0, 0, 4, 4], None), [0, 0, 4, 4], OP_PUT, 0, &img);
        let _ = d.try_send(MSG_DRAW_COPY, &m);
        let lz = lz_image(2, 0, w, h, &lz_header(8, w, h, w.wrapping_mul(4), 1));
        let m = draw_copy(base(0, [0, 0, 4, 4], None), [0, 0, 4, 4], OP_PUT, 0, &lz);
        let _ = d.try_send(MSG_DRAW_COPY, &m);
    }
    let img = bitmap(1, 0, FMT_32BIT, TOP_DOWN, 4, 4, 16, &data[..64]);
    let m = draw_copy(
        base(0, [0, 0, 4, 4], None),
        [-5, -5, 100, 100],
        OP_PUT,
        0,
        &img,
    );
    assert!(!d.try_send(MSG_DRAW_COPY, &m), "src_area outside the image");
    let mut m = good.clone();
    m[41..45].copy_from_slice(&u32::MAX.to_le_bytes()); // image offset (after base + 1 clip rect)
    assert!(!d.try_send(MSG_DRAW_COPY, &m));
    // box with i32 extremes: clipped, no overflow
    let m = draw_copy(
        base(0, [i32::MIN, i32::MIN, i32::MAX, i32::MAX], None),
        [0, 0, 4, 4],
        OP_PUT,
        0,
        &img,
    );
    let _ = d.try_send(MSG_DRAW_COPY, &m);
    // surface sizes beyond the cap are refused before allocating
    assert!(!d.try_send(MSG_SURFACE_CREATE, &u32s(&[3, 100_000, 100_000, 32, 0])));
    assert!(!d.try_send(MSG_SURFACE_CREATE, &u32s(&[3, u32::MAX, 1, 32, 0])));
    assert!(!d.surfaces.contains_key(&3));
    // short bodies of other messages
    for ty in [
        MSG_SURFACE_CREATE,
        MSG_SURFACE_DESTROY,
        MSG_DRAW_FILL,
        MSG_COPY_BITS,
        MSG_INVAL_LIST,
        MSG_MODE,
    ] {
        assert!(!d.try_send(ty, &[1]));
    }
    // INVAL_LIST claiming more entries than the body holds
    assert!(!d.try_send(MSG_INVAL_LIST, &[0xff, 0xff, 1]));
}

#[test]
fn lz_variants_decode() {
    // RGB32: literal pixel (b g r), then a 3-pixel run of the previous pixel (ctrl 3<<5, offset 0)
    let mut s = lz_header(8, 4, 1, 16, 1);
    s.extend([0x00, 1, 2, 3, 0x60, 0x00]);
    let mut out = vec![0u8; 16];
    decode_lz(&s, &mut out, 4, 1).unwrap();
    assert_eq!(out, [1, 2, 3, 0xff].repeat(4));
    // RGB24: four literal pixels, rows top down
    let mut s = lz_header(7, 2, 2, 6, 1);
    s.extend([0x03, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    let mut out = vec![0u8; 16];
    decode_lz(&s, &mut out, 2, 2).unwrap();
    assert_eq!(
        out,
        [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
    );
    // ... and bottom up (top_down = 0): rows swap
    let mut s = lz_header(7, 2, 2, 6, 0);
    s.extend([0x03, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    decode_lz(&s, &mut out, 2, 2).unwrap();
    assert_eq!(
        out,
        [7, 8, 9, 255, 10, 11, 12, 255, 1, 2, 3, 255, 4, 5, 6, 255]
    );
    // RGBA: colour stream as RGB32, then an alpha stream (literal, 3-pixel run with bias 3)
    let mut s = lz_header(9, 4, 1, 16, 1);
    s.extend([0x00, 1, 2, 3, 0x60, 0x00]);
    s.extend([0x00, 0xa0, 0x20, 0x00]);
    let mut out = vec![0u8; 16];
    decode_lz(&s, &mut out, 4, 1).unwrap();
    assert_eq!(out, [1, 2, 3, 0xa0].repeat(4));
    // RGB16 (0555, big endian pairs): red, green, blue, black
    let mut s = lz_header(6, 4, 1, 8, 1);
    s.extend([0x03, 0x7c, 0x00, 0x03, 0xe0, 0x00, 0x1f, 0x00, 0x00]);
    let mut out = vec![0u8; 16];
    decode_lz(&s, &mut out, 4, 1).unwrap();
    assert_eq!(
        out,
        [0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 0, 0, 0, 255]
    );
}

#[test]
fn lz_rejects_hostile_streams() {
    let ok = {
        let mut s = lz_header(8, 4, 1, 16, 1);
        s.extend([0x00, 1, 2, 3, 0x60, 0x00]);
        s
    };
    let mut out = vec![0u8; 16];
    assert!(decode_lz(&ok, &mut out, 4, 1).is_ok());
    // every truncation fails cleanly
    for n in 0..ok.len() {
        assert!(decode_lz(&ok[..n], &mut out, 4, 1).is_err(), "prefix {n}");
    }
    let mut trailing = ok.clone();
    trailing.push(0);
    assert!(
        decode_lz(&trailing, &mut out, 4, 1).is_err(),
        "trailing data"
    );
    let mut bad = ok.clone();
    bad[0] ^= 1;
    assert!(decode_lz(&bad, &mut out, 4, 1).is_err(), "magic");
    assert!(
        decode_lz(&ok, &mut out, 3, 1).is_err(),
        "size differs from the descriptor"
    );
    assert!(
        decode_lz(&ok, &mut out[..15], 4, 1).is_err(),
        "output too small"
    );
    // reference before the start of the output / past its end
    let mut s = lz_header(8, 4, 1, 16, 1);
    s.extend([0x40, 0x00]);
    assert!(decode_lz(&s, &mut out, 4, 1).is_err());
    let mut s = lz_header(8, 4, 1, 16, 1);
    s.extend([0x00, 1, 2, 3, 0xe0, 0x00, 0x00]); // run of 7 > 3 left
    assert!(decode_lz(&s, &mut out, 4, 1).is_err());
    // huge dimensions never allocate: the caller's buffer bounds everything
    let s = lz_header(8, 1 << 30, 1 << 30, 0, 1);
    assert!(decode_lz(&s, &mut out, 1 << 30, 1 << 30).is_err());
    // palette / unsupported types are errors, not panics
    for ty in [0, 1, 2, 3, 4, 5, 10, 11, 12, 0xffff_ffff] {
        let s = lz_header(ty, 4, 1, 16, 1);
        assert!(decode_lz(&s, &mut out, 4, 1).is_err(), "type {ty}");
    }
}

#[test]
fn lz_rgb32_decodes_known_image() {
    // the one LZ_RGB DRAW_COPY of the first recording: whole 1280x800 screen
    let (_, msg) = load_msgs("rec-linux/display")
        .into_iter()
        .find(|(t, _)| *t == MSG_DRAW_COPY)
        .unwrap();
    let img = 57; // src_bitmap offset of a DRAW_COPY without clip
    assert_eq!(msg[img + 8], 101, "SPICE_IMAGE_TYPE_LZ_RGB");
    let (w, h) = (1280usize, 800usize);
    let size = u32::from_le_bytes(msg[img + 18..img + 22].try_into().unwrap()) as usize;
    let stream = &msg[img + 22..img + 22 + size];
    let mut out = vec![0u8; w * h * 4];
    decode_lz(stream, &mut out, w as u32, h as u32).unwrap();
    assert_golden(
        "rec-linux/lz-rgb32-0003.png",
        w as u32,
        h as u32,
        &bgra_to_rgba(&out),
    );
}

#[test]
fn replay_display_matches_golden() {
    let mut d = replay("rec-display-full/display");
    let s = d.surfaces.get_mut(&0).unwrap();
    assert_eq!((s.width, s.height, s.stride), (1280, 800, 1280 * 4));
    assert!(
        s.pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 0xff),
        "opaque surface"
    );
    assert!(s.take_dirty().is_some());
    // both image types of the recording were decoded, nothing skipped
    assert!(
        d.caches.stats.skipped_images.is_empty(),
        "{:?}",
        d.caches.stats
    );
    assert!(
        d.caches.stats.skipped_other.is_empty(),
        "{:?}",
        d.caches.stats
    );
    let rgba = bgra_to_rgba(&d.surfaces[&0].pixels);
    assert_golden("rec-display-full/golden.png", 1280, 800, &rgba);
}

#[test]
fn replay_trimmed_recording_has_no_errors() {
    // rec-linux/display lost most DRAW_COPYs, so the picture is incomplete, but every
    // kept message must be handled, and the primary surface exists at the final size
    let d = replay("rec-linux/display");
    let s = &d.surfaces[&0];
    assert_eq!((s.width, s.height), (1280, 800));
    assert!(
        d.caches.stats.skipped_images.is_empty(),
        "{:?}",
        d.caches.stats
    );
}

#[test]
fn preferred_compression_is_byte_exact() {
    // SPICE_MSGC_DISPLAY_PREFERRED_COMPRESSION = 103 (enums.h: INIT 101, STREAM_REPORT 102,
    // PREFERRED_COMPRESSION 103); body = image_compression enum8, LZ = 6
    // (INVALID 0, OFF 1, AUTO_GLZ 2, AUTO_LZ 3, QUIC 4, GLZ 5, LZ 6).
    let m = preferred_compression_lz();
    assert_eq!((m.ty, m.body), (103, vec![6]));
}

#[test]
fn display_start_sends_compression_only_when_the_server_advertises_it() {
    let pref = 1u32 << SPICE_DISPLAY_CAP_PREF_COMPRESSION;
    assert_eq!(SPICE_DISPLAY_CAP_PREF_COMPRESSION, 6);
    let types = |caps: &[u32]| display_start(caps).iter().map(|m| m.ty).collect::<Vec<_>>();
    assert_eq!(types(&[pref]), [101, 103]);
    assert_eq!(types(&[!pref]), [101]);
    assert_eq!(types(&[]), [101]);
    assert_eq!(types(&[0, pref]), [101], "bit 6 of the first word only");
    assert_eq!(display_start(&[pref])[0], display_init());
}

#[test]
fn surface_budget_and_id_count_are_limited() {
    let mut d = Dpy::new();
    // ARGB surfaces are not touched on creation, so 8192x8192 (256 MiB) twice is cheap
    let argb = |id| u32s(&[id, 8192, 8192, 96, 0]);
    assert!(d.try_send(MSG_SURFACE_CREATE, &argb(1)));
    assert!(d.try_send(MSG_SURFACE_CREATE, &argb(2)));
    assert!(
        !d.try_send(MSG_SURFACE_CREATE, &argb(3)),
        "over the total budget"
    );
    assert!(!d.surfaces.contains_key(&3));
    // replacing a surface frees its share first
    assert!(d.try_send(MSG_SURFACE_CREATE, &argb(1)));
    d.send(MSG_SURFACE_DESTROY, &u32s(&[1]));
    assert!(d.try_send(MSG_SURFACE_CREATE, &argb(3)));
    // MODE goes through the same budget
    assert!(!d.try_send(MSG_MODE, &u32s(&[8192, 8192, 32])));
    d.send(MSG_RESET, &[]);
    // at most 1024 live surface ids
    for id in 0..1024 {
        assert!(d.try_send(MSG_SURFACE_CREATE, &u32s(&[id, 1, 1, 32, 0])));
    }
    assert!(!d.try_send(MSG_SURFACE_CREATE, &u32s(&[5000, 1, 1, 32, 0])));
    assert!(
        d.try_send(MSG_SURFACE_CREATE, &u32s(&[7, 2, 2, 32, 0])),
        "replacing is fine"
    );
    assert_eq!(d.surfaces.len(), 1024);
}

fn fill_with_clip(bx: [i32; 4], clip: &[[i32; 4]], color: u32) -> Vec<u8> {
    let mut fill = base(0, bx, Some(clip));
    fill.push(1);
    fill.extend(color.to_le_bytes());
    fill.extend(OP_PUT.to_le_bytes());
    fill.push(0);
    fill.extend([0u8; 12]);
    fill
}

#[test]
fn clip_rects_are_capped_and_overlaps_cost_nothing_extra() {
    let mut d = Dpy::new();
    d.create(0, 2048, 2048);
    // 1024 rects (the cap), all overlapping the whole box: each pixel is still written once
    let all = [[0, 0, 2048, 2048]; 1024];
    let t = std::time::Instant::now();
    d.send(
        MSG_DRAW_FILL,
        &fill_with_clip([0, 0, 2048, 2048], &all, 0x00aa_bbcc),
    );
    assert!(
        t.elapsed().as_secs() < 5,
        "overlapping clip rects must not multiply the work"
    );
    assert_eq!(d.px(0, 0, 0), [0xcc, 0xbb, 0xaa, 0xff]);
    assert_eq!(d.px(0, 2047, 2047), [0xcc, 0xbb, 0xaa, 0xff]);
    assert_eq!(
        d.surfaces.get_mut(&0).unwrap().take_dirty(),
        Some(Rect {
            x: 0,
            y: 0,
            width: 2048,
            height: 2048
        })
    );
    // 1025 rects: refused
    let too_many = [[0, 0, 1, 1]; 1025];
    assert!(!d.try_send(MSG_DRAW_FILL, &fill_with_clip([0, 0, 2, 2], &too_many, 0)));
    // partially overlapping and disjoint rects: union is drawn exactly
    let mut d = Dpy::new();
    d.create(0, 8, 4);
    let rs = [[0, 0, 2, 4], [1, 2, 3, 6], [0, 6, 4, 8], [3, 3, 4, 5]];
    d.send(
        MSG_DRAW_FILL,
        &fill_with_clip([0, 0, 4, 8], &rs, 0x0000_00ff),
    );
    let mut want = [[false; 8]; 4];
    for r in rs {
        for (y, row) in want.iter_mut().enumerate() {
            for (x, v) in row.iter_mut().enumerate() {
                *v |= (r[0]..r[2]).contains(&(y as i32)) && (r[1]..r[3]).contains(&(x as i32));
            }
        }
    }
    for y in 0..4 {
        for x in 0..8 {
            assert_eq!(
                d.px(0, x, y)[0] == 0xff,
                want[y as usize][x as usize],
                "({x},{y})"
            );
        }
    }
    assert_eq!(
        d.surfaces.get_mut(&0).unwrap().take_dirty(),
        Some(Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 4
        })
    );
}
