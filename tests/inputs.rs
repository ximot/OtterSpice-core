//! Inputs channel (byte-exact client messages, motion flow control), the macOS keymap and the
//! cursor channel (decoded from the recorded session). Type numbers and layouts are from
//! spice-protocol `enums.h` and spice-common `spice.proto`.

use std::collections::HashSet;

use otterspice_core::{
    channels::{
        common::Outgoing,
        cursor::{CursorState, handle_cursor},
        inputs::{InputsState, MODIFIER_CAPS_LOCK, MouseButton, handle_inputs, key_down, key_up},
    },
    keymap::{
        KEYMAP, KeymapOptions, break_code, mac_keycode_to_scancode, mac_keycode_to_scancode_with,
        wire_code,
    },
};

// enums.h: SPICE_MSGC_INPUTS_*, SPICE_MSG_INPUTS_*, SPICE_MSG_CURSOR_*.
const KEY_DOWN: u16 = 101;
const KEY_UP: u16 = 102;
const KEY_MODIFIERS: u16 = 103;
const MOUSE_POSITION: u16 = 112;
const MOUSE_PRESS: u16 = 113;
const MOUSE_RELEASE: u16 = 114;
const MSG_INPUTS_INIT: u16 = 101;
const MSG_INPUTS_KEY_MODIFIERS: u16 = 102;
const MSG_INPUTS_MOUSE_MOTION_ACK: u16 = 111;
const CURSOR_INIT: u16 = 101;
const CURSOR_RESET: u16 = 102;
const CURSOR_SET: u16 = 103;
const CURSOR_MOVE: u16 = 104;
const CURSOR_HIDE: u16 = 105;
const CURSOR_INVAL_ONE: u16 = 107;
const CURSOR_INVAL_ALL: u16 = 108;

fn msg(ty: u16, body: &[u8]) -> Outgoing {
    Outgoing {
        ty,
        body: body.to_vec(),
    }
}

// ---- keymap -------------------------------------------------------------------------------

#[test]
fn polish_altgr() {
    // kVK_RightOption 0x3D, kVK_ANSI_A 0x00
    let altgr = mac_keycode_to_scancode(0x3D).unwrap();
    let a = mac_keycode_to_scancode(0x00).unwrap();
    assert_eq!(altgr, 0xE038);
    assert_eq!(a, 0x1E);
    // AltGr+A: [DOWN e038, DOWN 1e, UP 9e, UP e0b8]
    let seq = [altgr, a, break_code(a), break_code(altgr)];
    assert_eq!(seq, [0xE038, 0x1E, 0x9E, 0xE0B8]);
    // On the wire an extended code is `0xE0` first, then the scancode byte (spice-gtk
    // `spice_make_scancode`; spice-server pushes the bytes of `code` low to high).
    let wire = [
        key_down(altgr).unwrap(),
        key_down(a).unwrap(),
        key_up(a).unwrap(),
        key_up(altgr).unwrap(),
    ];
    assert_eq!(
        wire,
        [
            msg(KEY_DOWN, &[0xE0, 0x38, 0, 0]),
            msg(KEY_DOWN, &[0x1E, 0, 0, 0]),
            msg(KEY_UP, &[0x9E, 0, 0, 0]),
            msg(KEY_UP, &[0xE0, 0xB8, 0, 0]),
        ]
    );
}

#[test]
fn left_option_is_altgr_by_default() {
    let on = KeymapOptions::default();
    assert!(on.option_as_altgr);
    let off = KeymapOptions {
        option_as_altgr: false,
    };
    // kVK_Option 0x3A, kVK_RightOption 0x3D, kVK_ANSI_A 0x00
    let a = mac_keycode_to_scancode_with(0x00, on).unwrap();
    for opt_kc in [0x3A, 0x3D] {
        let opt = mac_keycode_to_scancode_with(opt_kc, on).unwrap();
        let seq = [opt, a, break_code(a), break_code(opt)];
        assert_eq!(seq, [0xE038, 0x1E, 0x9E, 0xE0B8], "kVK {opt_kc:#x}");
    }
    // Off: left Option is LAlt (Alt+A), right Option stays AltGr; the table itself is unchanged.
    assert_eq!(mac_keycode_to_scancode_with(0x3A, off), Some(0x38));
    assert_eq!(mac_keycode_to_scancode_with(0x3D, off), Some(0xE038));
    assert_eq!(mac_keycode_to_scancode(0x3A), Some(0x38));
    // Other keys are not affected.
    for &(kc, sc) in KEYMAP.iter().filter(|&&(kc, _)| kc != 0x3A) {
        assert_eq!(mac_keycode_to_scancode_with(kc, on), Some(sc));
    }
    assert_eq!(mac_keycode_to_scancode_with(0x3F, on), None);
}

#[test]
fn required_mappings() {
    for (kc, sc) in [
        (0x0A, 0x56),   // kVK_ISO_Section
        (0x37, 0xE05B), // kVK_Command -> LWin
        (0x36, 0xE05C), // kVK_RightCommand -> RWin
        (0x3A, 0x38),   // kVK_Option -> LAlt
        (0x3B, 0x1D),   // kVK_Control
        (0x3E, 0xE01D), // kVK_RightControl
        (0x39, 0x3A),   // kVK_CapsLock
        (0x35, 0x01),   // kVK_Escape
        (0x24, 0x1C),   // kVK_Return
        (0x30, 0x0F),   // kVK_Tab
        (0x33, 0x0E),   // kVK_Delete (backspace)
        (0x75, 0xE053), // kVK_ForwardDelete
        (0x7A, 0x3B),   // kVK_F1
        (0x6F, 0x58),   // kVK_F12
        (0x7E, 0xE048), // kVK_UpArrow
        (0x52, 0x52),   // kVK_ANSI_Keypad0
        (0x4C, 0xE01C), // kVK_ANSI_KeypadEnter
    ] {
        assert_eq!(mac_keycode_to_scancode(kc), Some(sc), "kVK {kc:#x}");
    }
    assert_eq!(mac_keycode_to_scancode(0x3F), None); // kVK_Function has no PC key
    assert_eq!(mac_keycode_to_scancode(0xFFFF), None);
}

#[test]
fn every_mapped_key_roundtrips() {
    let mut keycodes = HashSet::new();
    let mut scancodes = HashSet::new();
    for &(kc, sc) in KEYMAP {
        assert!(keycodes.insert(kc), "duplicate kVK {kc:#x}");
        assert!(scancodes.insert(sc), "duplicate scancode {sc:#x}");
        assert_eq!(mac_keycode_to_scancode(kc), Some(sc));
        // Every mapped key must be accepted by the wire encoding, make and break.
        assert!(key_down(sc).is_some() && key_up(sc).is_some(), "{sc:#x}");
        let wire = wire_code(sc).unwrap();
        let brk = wire_code(break_code(sc)).unwrap();
        assert_ne!(wire, brk);
        // Break differs from make only by bit 7 of the scancode byte.
        let (mk, bk) = if sc > 0xFF {
            (wire >> 8, brk >> 8)
        } else {
            (wire, brk)
        };
        assert_eq!(bk, mk | 0x80);
    }
    // ANSI + ISO + F1-F12 + arrows + navigation + keypad + modifiers are all there.
    assert!(KEYMAP.len() >= 100, "{} keys", KEYMAP.len());
}

#[test]
fn invalid_scancodes_are_refused() {
    // Nothing that spice-server would take for a prefix byte or an empty code may be sent.
    for sc in [
        0, 0x80, 0xE0, 0xE1, 0xE2, 0x60, 0x61, 0x62, 0x100, 0xE000, 0xE080, 0xE138, 0xE0E0,
    ] {
        assert_eq!(key_down(sc), None, "{sc:#x}");
        assert_eq!(key_up(sc), None, "{sc:#x}");
    }
}

// ---- inputs messages ----------------------------------------------------------------------

#[test]
fn key_modifiers_message() {
    // SpiceMsgcKeyModifiers: flags16
    let m = InputsState::default()
        .key_modifiers(MODIFIER_CAPS_LOCK)
        .unwrap();
    assert_eq!(m, msg(KEY_MODIFIERS, &[0x04, 0x00]));
    assert_eq!(
        InputsState::default().key_modifiers(1 | 2 | 4),
        Some(msg(KEY_MODIFIERS, &[0x07, 0x00]))
    );
    assert_eq!(InputsState::default().key_modifiers(0x08), None); // bit outside the mask
}

#[test]
fn mouse_position_message() {
    // SpiceMsgcMousePosition: x u32, y u32, buttons_state u16, display_id u8
    let mut st = InputsState::default();
    let out = st.mouse_position(100, 100, 0);
    assert_eq!(
        out,
        [msg(MOUSE_POSITION, &[100, 0, 0, 0, 100, 0, 0, 0, 0, 0, 0])]
    );
    let out = st.mouse_position(0x0102, 0x0304, 2);
    assert_eq!(
        out,
        [msg(
            MOUSE_POSITION,
            &[0x02, 0x01, 0, 0, 0x04, 0x03, 0, 0, 0, 0, 2]
        )]
    );
}

#[test]
fn mouse_buttons_carry_the_mask() {
    // SpiceMsgcMousePress / Release: button u8, buttons_state u16
    let mut st = InputsState::default();
    assert_eq!(
        st.mouse_press(MouseButton::Left),
        [msg(MOUSE_PRESS, &[1, 1, 0])]
    );
    // A position while the left button is held carries the mask.
    assert_eq!(
        st.mouse_position(1, 2, 0),
        [msg(MOUSE_POSITION, &[1, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0])]
    );
    assert_eq!(
        st.mouse_press(MouseButton::Right),
        [msg(MOUSE_PRESS, &[3, 5, 0])]
    );
    assert_eq!(
        st.mouse_press(MouseButton::Middle),
        [msg(MOUSE_PRESS, &[2, 7, 0])]
    );
    assert_eq!(
        st.mouse_release(MouseButton::Right),
        [msg(MOUSE_RELEASE, &[3, 3, 0])]
    );
    assert_eq!(
        st.mouse_release(MouseButton::Left),
        [msg(MOUSE_RELEASE, &[1, 2, 0])]
    );
    assert_eq!(
        st.mouse_release(MouseButton::Middle),
        [msg(MOUSE_RELEASE, &[2, 0, 0])]
    );
    // Side and extra: button 6 / 7, mask bits 5 / 6.
    assert_eq!(
        st.mouse_press(MouseButton::Side),
        [msg(MOUSE_PRESS, &[6, 0x20, 0])]
    );
    assert_eq!(
        st.mouse_press(MouseButton::Extra),
        [msg(MOUSE_PRESS, &[7, 0x60, 0])]
    );
}

#[test]
fn wheel_is_press_and_release_of_up_and_down() {
    let mut st = InputsState::default();
    // SPICE_MOUSE_BUTTON_UP = 4, DOWN = 5; the wheel never sets a mask bit.
    assert_eq!(
        st.wheel(true),
        [msg(MOUSE_PRESS, &[4, 0, 0]), msg(MOUSE_RELEASE, &[4, 0, 0])]
    );
    assert_eq!(
        st.wheel(false),
        [msg(MOUSE_PRESS, &[5, 0, 0]), msg(MOUSE_RELEASE, &[5, 0, 0])]
    );
    st.mouse_press(MouseButton::Left);
    assert_eq!(
        st.wheel(true),
        [msg(MOUSE_PRESS, &[4, 1, 0]), msg(MOUSE_RELEASE, &[4, 1, 0])]
    );
}

fn pos(n: u8) -> Outgoing {
    msg(MOUSE_POSITION, &[n, 0, 0, 0, n, 0, 0, 0, 0, 0, 0])
}

#[test]
fn motion_flow_control() {
    // SPICE_INPUT_MOTION_ACK_BUNCH = 4: at most 2 * 4 messages without an ack (spice-gtk).
    let mut st = InputsState::default();
    for n in 1..=8 {
        assert_eq!(st.mouse_position(n.into(), n.into(), 0), [pos(n)], "{n}");
    }
    // Held back, only the latest position is kept.
    assert!(st.mouse_position(9, 9, 0).is_empty());
    assert!(st.mouse_position(10, 10, 0).is_empty());
    // MOUSE_MOTION_ACK frees 4: the latest held position goes out (counts as one again).
    let out = handle_inputs((MSG_INPUTS_MOUSE_MOTION_ACK, &[]), &mut st).unwrap();
    assert_eq!(out, [pos(10)]);
    // 8 - 4 + 1 = 5 in flight: three more fit, then it blocks again.
    for n in 11..=13 {
        assert_eq!(st.mouse_position(n.into(), n.into(), 0), [pos(n)]);
    }
    assert!(st.mouse_position(14, 14, 0).is_empty());
    // Nothing pending after an ack: nothing is sent.
    let out = handle_inputs((MSG_INPUTS_MOUSE_MOTION_ACK, &[]), &mut st).unwrap();
    assert_eq!(out, [pos(14)]);
    assert!(
        handle_inputs((MSG_INPUTS_MOUSE_MOTION_ACK, &[]), &mut st)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn surplus_acks_do_not_underflow() {
    let mut st = InputsState::default();
    for _ in 0..3 {
        assert!(
            handle_inputs((MSG_INPUTS_MOUSE_MOTION_ACK, &[]), &mut st)
                .unwrap()
                .is_empty()
        );
    }
    // Still exactly 8 messages before blocking.
    for n in 1..=8u32 {
        assert_eq!(st.mouse_position(n, 0, 0).len(), 1);
    }
    assert!(st.mouse_position(9, 0, 0).is_empty());
}

#[test]
fn a_button_flushes_the_held_position_first() {
    let mut st = InputsState::default();
    for n in 1..=8u32 {
        st.mouse_position(n, n, 0);
    }
    assert!(st.mouse_position(9, 9, 0).is_empty());
    // Like spice-gtk: the pending position goes out before the button, with the new mask.
    let out = st.mouse_press(MouseButton::Left);
    assert_eq!(
        out,
        [
            msg(MOUSE_POSITION, &[9, 0, 0, 0, 9, 0, 0, 0, 1, 0, 0]),
            msg(MOUSE_PRESS, &[1, 1, 0])
        ]
    );
}

#[test]
fn server_inputs_messages() {
    let mut st = InputsState::default();
    // INIT / KEY_MODIFIERS: keyboard_modifier_flags u16
    assert!(
        handle_inputs((MSG_INPUTS_INIT, &[0x04, 0x00]), &mut st)
            .unwrap()
            .is_empty()
    );
    assert_eq!(st.modifiers, MODIFIER_CAPS_LOCK);
    assert!(
        handle_inputs((MSG_INPUTS_KEY_MODIFIERS, &[0x02, 0x00]), &mut st)
            .unwrap()
            .is_empty()
    );
    assert_eq!(st.modifiers, 2);
    assert!(handle_inputs((MSG_INPUTS_INIT, &[0x04]), &mut st).is_err());
    // Unknown messages are ignored.
    assert!(
        handle_inputs((999, &[1, 2, 3]), &mut st)
            .unwrap()
            .is_empty()
    );
}

// ---- cursor channel -----------------------------------------------------------------------

const INIT_0001: &[u8] = include_bytes!("fixtures/rec-linux/cursor/0001-101.bin");
const SET_0007: &[u8] = include_bytes!("fixtures/rec-linux/cursor/0007-103.bin");
const SET_0010_HIDDEN: &[u8] = include_bytes!("fixtures/rec-linux/cursor/0010-103.bin");
const INIT_0015_NONE: &[u8] = include_bytes!("fixtures/rec-linux/cursor/0015-101.bin");
const INIT_0022_CACHED: &[u8] = include_bytes!("fixtures/rec-linux/cursor/0022-101.bin");
const SET_0023_FROM_CACHE: &[u8] = include_bytes!("fixtures/rec-linux/cursor/0023-103.bin");

/// Offset of the pixel data: INIT has position 4, trail 4, visible 1, flags 2, header 17;
/// SET has position 4, visible 1, flags 2, header 17.
const INIT_DATA_AT: usize = 28;
const SET_DATA_AT: usize = 24;

#[test]
fn cursor_alpha_shape_decoded() {
    let mut st = CursorState::default();
    assert!(st.shape.is_none() && !st.visible);
    handle_cursor((CURSOR_INIT, INIT_0001), &mut st).unwrap();
    let shape = st.shape.clone().expect("INIT carries a cursor");
    assert_eq!((shape.width, shape.height), (64, 64));
    assert_eq!(st.hot, (4, 4));
    assert!(st.visible);
    // ALPHA data is BGRA as received.
    assert_eq!(&shape.bgra[..], &INIT_0001[INIT_DATA_AT..]);
    assert_eq!(shape.bgra.len(), 64 * 64 * 4);

    handle_cursor((CURSOR_SET, SET_0007), &mut st).unwrap();
    let shape = st.shape.clone().unwrap();
    assert_eq!(st.hot, (7, 7));
    assert_eq!(&shape.bgra[..], &SET_0007[SET_DATA_AT..]);
    assert!(shape.bgra.chunks(4).filter(|p| p[3] > 1).count() > 1000);

    // SET with visible = 0
    handle_cursor((CURSOR_SET, SET_0010_HIDDEN), &mut st).unwrap();
    assert!(!st.visible);
    assert!(st.shape.is_some());
}

#[test]
fn cursor_hide_move_reset_and_none() {
    let mut st = CursorState::default();
    handle_cursor((CURSOR_INIT, INIT_0001), &mut st).unwrap();
    handle_cursor((CURSOR_HIDE, &[]), &mut st).unwrap();
    assert!(!st.visible && st.shape.is_some());
    // MOVE: Point16 position (also what an INIT/SET carry); visibility is HIDE/SET's business.
    handle_cursor((CURSOR_MOVE, &[0x2C, 0x01, 0xFE, 0xFF]), &mut st).unwrap();
    assert_eq!(st.position, (300, -2));
    assert!(!st.visible);
    handle_cursor((CURSOR_RESET, &[]), &mut st).unwrap();
    assert!(st.shape.is_none() && !st.visible);
    // INIT with flags NONE: no cursor.
    handle_cursor((CURSOR_INIT, INIT_0001), &mut st).unwrap();
    handle_cursor((CURSOR_INIT, INIT_0015_NONE), &mut st).unwrap();
    assert!(st.shape.is_none());
    // Truncated messages are errors, not panics.
    for cut in [0, 3, 8, 10, 20, 100] {
        assert!(
            handle_cursor((CURSOR_INIT, &INIT_0001[..cut]), &mut st).is_err(),
            "{cut}"
        );
    }
    assert!(handle_cursor((CURSOR_MOVE, &[1, 2]), &mut st).is_err());
}

#[test]
fn cursor_cache() {
    let mut st = CursorState::default();
    // INIT caches cf90 (CACHE_ME), SET from cache gives the same pixels back.
    handle_cursor((CURSOR_INIT, INIT_0022_CACHED), &mut st).unwrap();
    let first = st.shape.clone().unwrap();
    handle_cursor((CURSOR_HIDE, &[]), &mut st).unwrap();
    handle_cursor((CURSOR_SET, SET_0007), &mut st).unwrap();
    assert_ne!(st.shape.as_ref().unwrap().bgra, first.bgra);
    handle_cursor((CURSOR_SET, SET_0023_FROM_CACHE), &mut st).unwrap();
    assert_eq!(st.shape.as_ref().unwrap().bgra, first.bgra);
    assert!(st.visible);

    // INVAL_ONE (id u64) drops that entry; the next FROM_CACHE finds nothing: like spice-gtk
    // the cursor is hidden.
    handle_cursor((CURSOR_INVAL_ONE, &0xcf90u64.to_le_bytes()), &mut st).unwrap();
    handle_cursor((CURSOR_SET, SET_0023_FROM_CACHE), &mut st).unwrap();
    assert!(st.shape.is_none() && !st.visible);

    // INVAL_ALL and RESET empty the cache too.
    handle_cursor((CURSOR_INIT, INIT_0022_CACHED), &mut st).unwrap();
    handle_cursor((CURSOR_INVAL_ALL, &[]), &mut st).unwrap();
    handle_cursor((CURSOR_SET, SET_0023_FROM_CACHE), &mut st).unwrap();
    assert!(st.shape.is_none());
    handle_cursor((CURSOR_INIT, INIT_0022_CACHED), &mut st).unwrap();
    handle_cursor((CURSOR_RESET, &[]), &mut st).unwrap();
    handle_cursor((CURSOR_SET, SET_0023_FROM_CACHE), &mut st).unwrap();
    assert!(st.shape.is_none());
}

/// SET message with a hand-made cursor: position 0,0, visible, flags NONE-less (0 = not cached),
/// header unique 1, type, w, h, hot 1,1, then `data`.
fn set_msg(ty: u8, w: u16, h: u16, data: &[u8]) -> Vec<u8> {
    let mut m = vec![0, 0, 0, 0, 1, 0, 0]; // position, visible, flags
    m.extend(1u64.to_le_bytes());
    m.push(ty);
    m.extend(w.to_le_bytes());
    m.extend(h.to_le_bytes());
    m.extend([1, 0, 1, 0]);
    m.extend(data);
    m
}

#[test]
fn cursor_mono_becomes_bgra() {
    // SPICE_CURSOR_TYPE_MONO = 1: AND mask then XOR mask, 1 bpp, rows padded to bytes.
    // 8x8: AND all ones; XOR set only at (4,4): the inverted pixel turns white, its 8
    // neighbours black (edge highlight, as spice-gtk), the rest stays transparent.
    let mut st = CursorState::default();
    let and = [0xFFu8; 8];
    let mut xor = [0u8; 8];
    xor[4] = 0x80 >> 4;
    let data = [&and[..], &xor[..]].concat();
    handle_cursor((CURSOR_SET, &set_msg(1, 8, 8, &data)), &mut st).unwrap();
    let s = st.shape.clone().unwrap();
    assert_eq!((s.width, s.height, st.hot), (8, 8, (1, 1)));
    let px = |x: usize, y: usize| <[u8; 4]>::try_from(&s.bgra[(y * 8 + x) * 4..][..4]).unwrap();
    assert_eq!(px(4, 4), [255, 255, 255, 255]);
    assert_eq!(px(3, 3), [0, 0, 0, 255]);
    assert_eq!(px(5, 4), [0, 0, 0, 255]);
    assert_eq!(px(0, 0), [0, 0, 0, 0]);
    assert_eq!(px(7, 7), [0, 0, 0, 0]);

    // AND 0 / XOR 0 = black, AND 0 / XOR 1 = white, AND 1 / XOR 0 = transparent.
    // Row 0: AND 0b0011_0000, XOR 0b0101_0000 over 4 pixels (no edge highlight: AND not ones).
    let mut and = [0u8; 8];
    let mut xor = [0u8; 8];
    and[0] = 0b0011_0000;
    xor[0] = 0b0101_0000;
    let data = [&and[..], &xor[..]].concat();
    handle_cursor((CURSOR_SET, &set_msg(1, 8, 8, &data)), &mut st).unwrap();
    let s = st.shape.clone().unwrap();
    let px = |x: usize| <[u8; 4]>::try_from(&s.bgra[x * 4..][..4]).unwrap();
    assert_eq!(px(0), [0, 0, 0, 255]); // and 0 xor 0
    assert_eq!(px(1), [255, 255, 255, 255]); // and 0 xor 1
    assert_eq!(px(2), [0, 0, 0, 0]); // and 1 xor 0
    assert_eq!(px(3), [255, 255, 255, 255]); // and 1 xor 1 (invert)

    // Trailing bytes after the two masks are ignored, not a reason to drop the cursor.
    let mut longer = data.clone();
    longer.extend([0xAA; 5]);
    handle_cursor((CURSOR_SET, &set_msg(1, 8, 8, &longer)), &mut st).unwrap();
    assert_eq!(st.shape.as_ref().unwrap().bgra, s.bgra);

    // Too short a mask is malformed, not a panic.
    assert!(handle_cursor((CURSOR_SET, &set_msg(1, 8, 8, &data[..15])), &mut st).is_err());
}

#[test]
fn cursor_bad_input_is_bounded() {
    let mut st = CursorState::default();
    // ALPHA with less data than width*height*4.
    assert!(handle_cursor((CURSOR_SET, &set_msg(0, 2, 2, &[0; 15])), &mut st).is_err());
    // A huge declared size with no data is just "not decoded", it allocates nothing.
    handle_cursor((CURSOR_SET, &set_msg(0, 65535, 65535, &[0; 16])), &mut st).unwrap();
    assert!(st.shape.is_none());
    handle_cursor((CURSOR_SET, &set_msg(1, 65535, 65535, &[0; 16])), &mut st).unwrap();
    assert!(st.shape.is_none());
    // The largest accepted size still needs its data.
    assert!(handle_cursor((CURSOR_SET, &set_msg(0, 256, 256, &[0; 16])), &mut st).is_err());
    // Types this client does not decode fall back to the default cursor (no shape).
    handle_cursor((CURSOR_SET, &set_msg(6, 2, 2, &[0; 64])), &mut st).unwrap();
    assert!(st.shape.is_none());
    // Oversized cursors are not decoded either.
    let big = vec![0u8; 300 * 300 * 4];
    handle_cursor((CURSOR_SET, &set_msg(0, 300, 300, &big)), &mut st).unwrap();
    assert!(st.shape.is_none());
}

#[test]
fn undecoded_cursor_stays_cached_as_undecoded() {
    // CACHE_ME (flags 2) cursors this client does not decode: COLOR16 and an oversized ALPHA.
    // A later FROM_CACHE must keep the default cursor (visible), not hide it as a cache miss.
    let cached = |ty: u8, w: u16, h: u16, id: u64, data: &[u8]| {
        let mut m = set_msg(ty, w, h, data);
        m[5] = 2; // flags = CACHE_ME
        m[7..15].copy_from_slice(&id.to_le_bytes());
        m
    };
    let from_cache = |id: u64| {
        let mut m = set_msg(0, 2, 2, &[]);
        m[5] = 4; // flags = FROM_CACHE
        m[7..15].copy_from_slice(&id.to_le_bytes());
        m
    };
    let mut st = CursorState::default();
    handle_cursor((CURSOR_SET, &cached(6, 2, 2, 7, &[0; 64])), &mut st).unwrap();
    handle_cursor(
        (CURSOR_SET, &cached(0, 300, 300, 8, &vec![0; 300 * 300 * 4])),
        &mut st,
    )
    .unwrap();
    for id in [7, 8] {
        handle_cursor((CURSOR_SET, &set_msg(0, 1, 1, &[1, 2, 3, 4])), &mut st).unwrap();
        assert!(st.shape.is_some());
        handle_cursor((CURSOR_SET, &from_cache(id)), &mut st).unwrap();
        assert!(st.shape.is_none() && st.visible, "id {id}");
    }
    // An id never cached is still a miss and hides.
    handle_cursor((CURSOR_SET, &from_cache(9)), &mut st).unwrap();
    assert!(!st.visible);
}
