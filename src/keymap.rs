//! macOS virtual keycodes (`kVK_*`, Carbon `HIToolbox/Events.h`) to PC XT (AT set 1) scancodes,
//! the keyboard model SPICE inputs speaks (spice-gtk `channel-inputs.c`: "a PC XT (set 1) key
//! scancode").
//!
//! Notation: an extended key is written with its `0xE0` prefix in the high byte (`0xE038` =
//! right Alt); a break (release) code is the make code with bit 7 of the scancode byte set
//! (`0x1E` -> `0x9E`, `0xE038` -> `0xE0B8`), see [`break_code`]. On the wire the bytes go the
//! other way round, see [`wire_code`].
//!
//! Cross-checked entry by entry against Chromium's `ui/events/keycodes/dom/dom_code_data.inc`
//! (columns Windows scancode and Mac keycode). Keys with no PC equivalent (fn, volume, JIS and
//! F13-F20, keypad `=`) are not mapped.

/// `(kVK_*, scancode)`; keycodes and scancodes are each unique.
pub const KEYMAP: &[(u16, u32)] = &[
    // Letters: kVK_ANSI_A.. (layout-independent physical positions, US ANSI names).
    (0x00, 0x1E), // A
    (0x01, 0x1F), // S
    (0x02, 0x20), // D
    (0x03, 0x21), // F
    (0x04, 0x23), // H
    (0x05, 0x22), // G
    (0x06, 0x2C), // Z
    (0x07, 0x2D), // X
    (0x08, 0x2E), // C
    (0x09, 0x2F), // V
    (0x0A, 0x56), // kVK_ISO_Section: the key left of Z on ISO keyboards (PC "102nd key")
    (0x0B, 0x30), // B
    (0x0C, 0x10), // Q
    (0x0D, 0x11), // W
    (0x0E, 0x12), // E
    (0x0F, 0x13), // R
    (0x10, 0x15), // Y
    (0x11, 0x14), // T
    // Digit row
    (0x12, 0x02), // 1
    (0x13, 0x03), // 2
    (0x14, 0x04), // 3
    (0x15, 0x05), // 4
    (0x16, 0x07), // 6
    (0x17, 0x06), // 5
    (0x18, 0x0D), // =
    (0x19, 0x0A), // 9
    (0x1A, 0x08), // 7
    (0x1B, 0x0C), // -
    (0x1C, 0x09), // 8
    (0x1D, 0x0B), // 0
    (0x1E, 0x1B), // ]
    (0x1F, 0x18), // O
    (0x20, 0x16), // U
    (0x21, 0x1A), // [
    (0x22, 0x17), // I
    (0x23, 0x19), // P
    (0x24, 0x1C), // Return
    (0x25, 0x26), // L
    (0x26, 0x24), // J
    (0x27, 0x28), // '
    (0x28, 0x25), // K
    (0x29, 0x27), // ;
    (0x2A, 0x2B), // backslash
    (0x2B, 0x33), // ,
    (0x2C, 0x35), // /
    (0x2D, 0x31), // N
    (0x2E, 0x32), // M
    (0x2F, 0x34), // .
    (0x30, 0x0F), // Tab
    (0x31, 0x39), // Space
    (0x32, 0x29), // ` (grave)
    (0x33, 0x0E), // kVK_Delete: Backspace
    (0x35, 0x01), // Escape
    // Modifiers: kVK_Option = left Alt, kVK_RightOption = AltGr (right Alt), Command = Win.
    (0x36, 0xE05C), // kVK_RightCommand -> RWin
    (0x37, 0xE05B), // kVK_Command -> LWin
    (0x38, 0x2A),   // kVK_Shift
    (0x39, 0x3A),   // kVK_CapsLock
    (0x3A, 0x38),   // kVK_Option -> LAlt
    (0x3B, 0x1D),   // kVK_Control
    (0x3C, 0x36),   // kVK_RightShift
    (0x3D, 0xE038), // kVK_RightOption -> RAlt (AltGr)
    (0x3E, 0xE01D), // kVK_RightControl
    // Keypad
    (0x41, 0x53),   // KeypadDecimal
    (0x43, 0x37),   // KeypadMultiply
    (0x45, 0x4E),   // KeypadPlus
    (0x47, 0x45),   // KeypadClear -> NumLock
    (0x4B, 0xE035), // KeypadDivide
    (0x4C, 0xE01C), // KeypadEnter
    (0x4E, 0x4A),   // KeypadMinus
    (0x52, 0x52),   // Keypad0
    (0x53, 0x4F),   // Keypad1
    (0x54, 0x50),   // Keypad2
    (0x55, 0x51),   // Keypad3
    (0x56, 0x4B),   // Keypad4
    (0x57, 0x4C),   // Keypad5
    (0x58, 0x4D),   // Keypad6
    (0x59, 0x47),   // Keypad7
    (0x5B, 0x48),   // Keypad8
    (0x5C, 0x49),   // Keypad9
    // Function keys
    (0x7A, 0x3B), // F1
    (0x78, 0x3C), // F2
    (0x63, 0x3D), // F3
    (0x76, 0x3E), // F4
    (0x60, 0x3F), // F5
    (0x61, 0x40), // F6
    (0x62, 0x41), // F7
    (0x64, 0x42), // F8
    (0x65, 0x43), // F9
    (0x6D, 0x44), // F10
    (0x67, 0x57), // F11
    (0x6F, 0x58), // F12
    // Navigation block and arrows (all extended)
    (0x6E, 0xE05D), // kVK_ContextualMenu -> Menu
    (0x72, 0xE052), // kVK_Help sits where PC keyboards have Insert
    (0x73, 0xE047), // Home
    (0x74, 0xE049), // PageUp
    (0x75, 0xE053), // kVK_ForwardDelete -> Delete
    (0x77, 0xE04F), // End
    (0x79, 0xE051), // PageDown
    (0x7B, 0xE04B), // Left
    (0x7C, 0xE04D), // Right
    (0x7D, 0xE050), // Down
    (0x7E, 0xE048), // Up
];

/// PC scancode for a macOS virtual keycode straight from [`KEYMAP`] (kVK_Option is left Alt), `None` for keys with no PC equivalent.
pub fn mac_keycode_to_scancode(kc: u16) -> Option<u32> {
    KEYMAP.iter().find(|&&(k, _)| k == kc).map(|&(_, sc)| sc)
}

/// Host-side choices applied on top of [`KEYMAP`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeymapOptions {
    /// Treat both Option keys as AltGr (`0xE038`). Linux layouts like `pl` produce ą/ś/ż only
    /// with the right Alt, while Mac users press either Option key. When false, kVK_Option is
    /// left Alt (`0x38`). Default true.
    pub option_as_altgr: bool,
}

impl Default for KeymapOptions {
    fn default() -> Self {
        KeymapOptions {
            option_as_altgr: true,
        }
    }
}

const KVK_OPTION: u16 = 0x3A;
const SC_RIGHT_ALT: u32 = 0xE038;

/// [`mac_keycode_to_scancode`] with `opts` applied: use this one for live key events.
pub fn mac_keycode_to_scancode_with(kc: u16, opts: KeymapOptions) -> Option<u32> {
    if opts.option_as_altgr && kc == KVK_OPTION {
        return Some(SC_RIGHT_ALT);
    }
    mac_keycode_to_scancode(kc)
}

/// The release code of a make code: bit 7 of the scancode byte (`0x1E` -> `0x9E`, `0xE038` ->
/// `0xE0B8`).
pub fn break_code(code: u32) -> u32 {
    code | 0x80
}

/// What goes into the `code` field of `SPICE_MSGC_INPUTS_KEY_DOWN` / `KEY_UP` for a make or
/// break code, or `None` if it is not one spice-server may be sent.
///
/// spice-server (`inputs-channel.cpp`) feeds the 4 bytes of `code` to the guest keyboard from
/// the lowest byte until it meets a zero, so an extended key is `0xE0` in the low byte and the
/// scancode above it: spice-gtk `spice_make_scancode` returns `GUINT16_SWAP_LE_BE(0xe000 | sc)`,
/// i.e. `0xE038` becomes `0x38E0` (bytes `E0 38`) and its break code `0xE0B8` becomes `0xB8E0`.
///
/// Refused: zero, scancodes that are not 1 byte or `0xE0` + 1 byte, and the make codes
/// `0x60..=0x62` whose break codes equal the prefix bytes `0xE0..=0xE2` that spice-server treats
/// as the start of an extended sequence.
pub fn wire_code(code: u32) -> Option<u32> {
    let (prefixed, byte) = match code {
        0x01..=0xFF => (false, code),
        0xE001..=0xE0FF => (true, code & 0xFF),
        _ => return None,
    };
    if byte & 0x7F == 0 || (0x60..=0x62).contains(&(byte & 0x7F)) {
        return None;
    }
    Some(if prefixed { 0xE0 | (byte << 8) } else { byte })
}
