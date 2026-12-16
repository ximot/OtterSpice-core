//! Guest agent (spice-vdagent) over the main channel: text clipboard in both directions and
//! monitors config. Wire format: `spice/vd_agent.h` of spice-protocol; behaviour follows
//! spice-gtk `src/channel-main.c` (`agent_msg_queue_many`, `agent_clipboard_*`,
//! `spice_main_channel_send_monitor_config`, `main_agent_handle_msg`).
//!
//! `MainState` owns an [`Agent`]; `handle_main` feeds it and flushes it. Whoever else queues
//! something (`set_clipboard_text`, `set_monitor_size`, `request_clipboard`) calls
//! [`Agent::flush`] and writes the result to the main channel.

use std::collections::VecDeque;

use crate::{
    channels::common::{Outgoing, le32},
    proto::{SpiceError, consts::*},
};

/// `sizeof(VDAgentMessage)`: protocol u32, type u32, opaque u64, size u32.
const HEADER: usize = 20;
/// Largest agent message we accept from the guest or build ourselves (header excluded).
/// Hostile `VDAgentMessage.size` values are refused before anything is allocated for them.
pub const MAX_MESSAGE_SIZE: usize = 16 << 20;
/// Cap on queued-but-unsent data when the guest keeps asking for our clipboard while the
/// server grants no tokens. shortcut: the guest's request is then dropped, not queued.
const MAX_PENDING_BYTES: usize = 2 * MAX_MESSAGE_SIZE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AgentError {
    /// No guest agent is connected: nothing is queued.
    #[error("no guest agent connected")]
    AgentUnavailable,
    /// The agent has not announced (or lacks) a capability the call needs.
    #[error("guest agent does not support {0}")]
    Unsupported(&'static str),
    #[error("the guest has not offered its clipboard")]
    NoOffer,
    #[error("clipboard too large")]
    TooLarge,
    #[error("invalid monitor size")]
    InvalidSize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    AgentConnected(bool),
    /// The guest grabbed the clipboard with text: ask for it with `request_clipboard`.
    ClipboardOffered,
    ClipboardText(String),
    /// The guest let go of the clipboard.
    ClipboardReleased,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Agent {
    connected: bool,
    /// The guest's first capability word (we use bits below 32 only); 0 until it announces.
    caps: u32,
    /// Server grant for `SPICE_MSGC_MAIN_AGENT_DATA`: each message (chunk) spends one.
    tokens: u32,
    /// Chunks of at most `VD_AGENT_MAX_DATA_SIZE` bytes, each the body of one AGENT_DATA.
    pending_out: VecDeque<Vec<u8>>,
    /// Guest message being reassembled (header included).
    rx: Vec<u8>,
    events: Vec<AgentEvent>,
    /// Text we grabbed the clipboard with; sent on the guest's REQUEST.
    our_text: Option<String>,
    /// The guest holds text on the clipboard (after its GRAB).
    guest_offer: bool,
    /// We asked for the guest's text and wait for the CLIPBOARD message.
    awaiting_text: bool,
}

fn announce(request: u32) -> Vec<u8> {
    let caps = [
        VD_AGENT_CAP_MONITORS_CONFIG,
        VD_AGENT_CAP_CLIPBOARD_BY_DEMAND,
        VD_AGENT_CAP_CLIPBOARD_SELECTION,
    ]
    .iter()
    .fold(0u32, |m, c| m | 1 << c);
    [request.to_le_bytes(), caps.to_le_bytes()].concat()
}

impl Agent {
    pub fn connected(&self) -> bool {
        self.connected
    }

    pub fn tokens(&self) -> u32 {
        self.tokens
    }

    /// Events since the last call.
    pub fn take_events(&mut self) -> Vec<AgentEvent> {
        std::mem::take(&mut self.events)
    }

    /// MAIN_INIT: the server's token grant and whether an agent is already there.
    pub(crate) fn on_init(&mut self, connected: bool, tokens: u32) {
        self.tokens = tokens;
        if connected {
            self.on_connected(None);
        }
    }

    /// AGENT_CONNECTED(_TOKENS): a fresh agent. Queues our announce (`request = 1`: it answers
    /// with its own capabilities).
    pub(crate) fn on_connected(&mut self, tokens: Option<u32>) {
        *self = Agent {
            connected: true,
            tokens: tokens.unwrap_or(self.tokens),
            events: std::mem::take(&mut self.events),
            ..Agent::default()
        };
        self.events.push(AgentEvent::AgentConnected(true));
        self.queue(VD_AGENT_ANNOUNCE_CAPABILITIES, &announce(1));
    }

    pub(crate) fn on_disconnected(&mut self) {
        if self.connected {
            *self = Agent {
                tokens: self.tokens,
                events: std::mem::take(&mut self.events),
                ..Agent::default()
            };
            self.events.push(AgentEvent::AgentConnected(false));
        }
    }

    pub(crate) fn add_tokens(&mut self, n: u32) {
        self.tokens = self.tokens.saturating_add(n);
    }

    /// The AGENT_DATA messages that fit the token grant, oldest first.
    pub fn flush(&mut self) -> Vec<Outgoing> {
        let n = self
            .pending_out
            .len()
            .min(usize::try_from(self.tokens).unwrap_or(usize::MAX));
        self.tokens -= n as u32; // n <= tokens
        self.pending_out
            .drain(..n)
            .map(|body| Outgoing {
                ty: SPICE_MSGC_MAIN_AGENT_DATA,
                body,
            })
            .collect()
    }

    fn has(&self, cap: u32) -> bool {
        self.caps >> cap & 1 != 0
    }

    /// Both sides negotiated CLIPBOARD_SELECTION (we always announce it): clipboard messages
    /// then start with `selection u8` + 3 reserved bytes.
    fn selection_prefix(&self) -> bool {
        self.has(VD_AGENT_CAP_CLIPBOARD_SELECTION)
    }

    fn clipboard_prefix(&self) -> Vec<u8> {
        if self.selection_prefix() {
            vec![VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD, 0, 0, 0]
        } else {
            vec![]
        }
    }

    fn require(&self, cap: u32, what: &'static str) -> Result<(), AgentError> {
        if !self.connected {
            Err(AgentError::AgentUnavailable)
        } else if !self.has(cap) {
            Err(AgentError::Unsupported(what))
        } else {
            Ok(())
        }
    }

    /// Wraps `payload` in a `VDAgentMessage` and queues it in chunks of
    /// `VD_AGENT_MAX_DATA_SIZE` (the first one carries the header, as spice-gtk does).
    /// Callers keep `payload` within `MAX_MESSAGE_SIZE`.
    fn queue(&mut self, ty: u32, payload: &[u8]) {
        let mut m = Vec::with_capacity(HEADER + payload.len());
        m.extend(VD_AGENT_PROTOCOL.to_le_bytes());
        m.extend(ty.to_le_bytes());
        m.extend(0u64.to_le_bytes());
        m.extend((payload.len() as u32).to_le_bytes());
        m.extend(payload);
        self.pending_out
            .extend(m.chunks(VD_AGENT_MAX_DATA_SIZE).map(<[u8]>::to_vec));
    }

    fn queue_clipboard(&mut self, ty: u32, fields: &[u8], data: &[u8]) {
        let payload = [&self.clipboard_prefix(), fields, data].concat();
        self.queue(ty, &payload);
    }

    /// Takes the clipboard (`CLIPBOARD_GRAB` with UTF8_TEXT); `text` goes out when the guest
    /// asks for it.
    pub fn set_clipboard_text(&mut self, text: String) -> Result<(), AgentError> {
        self.require(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND, "clipboard")?;
        if text.len() > MAX_MESSAGE_SIZE - 8 {
            return Err(AgentError::TooLarge);
        }
        self.our_text = Some(text);
        self.guest_offer = false;
        self.awaiting_text = false;
        self.queue_clipboard(
            VD_AGENT_CLIPBOARD_GRAB,
            &VD_AGENT_CLIPBOARD_UTF8_TEXT.to_le_bytes(),
            &[],
        );
        Ok(())
    }

    /// Asks for the text the guest offered (`ClipboardOffered`); it arrives as `ClipboardText`.
    pub fn request_clipboard(&mut self) -> Result<(), AgentError> {
        self.require(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND, "clipboard")?;
        if !self.guest_offer {
            return Err(AgentError::NoOffer);
        }
        self.awaiting_text = true;
        self.queue_clipboard(
            VD_AGENT_CLIPBOARD_REQUEST,
            &VD_AGENT_CLIPBOARD_UTF8_TEXT.to_le_bytes(),
            &[],
        );
        Ok(())
    }

    /// `VD_AGENT_MONITORS_CONFIG` with one monitor at the origin, depth 32, flags 0. The size is
    /// sent as given: spice-gtk does no rounding (its `monitors_align` only places monitors).
    pub fn set_monitor_size(&mut self, w: u32, h: u32) -> Result<(), AgentError> {
        self.require(VD_AGENT_CAP_MONITORS_CONFIG, "monitors config")?;
        if w == 0 || h == 0 {
            // a 0x0 monitor means "disabled", which needs VD_AGENT_CAP_SPARSE_MONITORS_CONFIG
            return Err(AgentError::InvalidSize);
        }
        // VDAgentMonitorsConfig { num_of_monitors, flags } + VDAgentMonConfig { height, width,
        // depth, x, y }
        let words = [1, 0, h, w, 32, 0, 0];
        self.queue(
            VD_AGENT_MONITORS_CONFIG,
            &words.map(u32::to_le_bytes).concat(),
        );
        Ok(())
    }

    /// One AGENT_DATA body from the server: a piece of a guest message, which may span several
    /// chunks or share one with the next. An error drops the partial message.
    pub(crate) fn on_data(&mut self, chunk: &[u8]) -> Result<(), SpiceError> {
        self.rx.extend_from_slice(chunk);
        let res = self.drain_rx();
        if res.is_err() {
            self.rx.clear();
        }
        res
    }

    fn drain_rx(&mut self) -> Result<(), SpiceError> {
        while self.rx.len() >= HEADER {
            if le32(&self.rx, 0)? != VD_AGENT_PROTOCOL {
                return Err(SpiceError::Malformed("bad agent protocol"));
            }
            let size = le32(&self.rx, 16)? as usize;
            if size > MAX_MESSAGE_SIZE {
                return Err(SpiceError::TooLarge);
            }
            if self.rx.len() < HEADER + size {
                break;
            }
            let ty = le32(&self.rx, 4)?;
            let msg: Vec<u8> = self.rx.drain(..HEADER + size).skip(HEADER).collect();
            self.handle(ty, &msg)?;
        }
        Ok(())
    }

    /// Splits off the selection prefix when negotiated; without it everything is CLIPBOARD.
    fn selection<'a>(&self, p: &'a [u8]) -> Result<(u8, &'a [u8]), SpiceError> {
        if !self.selection_prefix() {
            return Ok((VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD, p));
        }
        match (p.first(), p.get(4..)) {
            (Some(&s), Some(rest)) => Ok((s, rest)),
            _ => Err(SpiceError::Malformed("short agent clipboard message")),
        }
    }

    fn handle(&mut self, ty: u32, p: &[u8]) -> Result<(), SpiceError> {
        if ty == VD_AGENT_ANNOUNCE_CAPABILITIES {
            // request u32, caps[]: only the first word matters
            let request = le32(p, 0)?;
            self.caps = le32(p, 4).unwrap_or(0);
            if request != 0 {
                self.queue(VD_AGENT_ANNOUNCE_CAPABILITIES, &announce(0));
            }
            return Ok(());
        }
        if ![
            VD_AGENT_CLIPBOARD,
            VD_AGENT_CLIPBOARD_GRAB,
            VD_AGENT_CLIPBOARD_REQUEST,
            VD_AGENT_CLIPBOARD_RELEASE,
        ]
        .contains(&ty)
        {
            return Ok(()); // e.g. VD_AGENT_REPLY, MAX_CLIPBOARD
        }
        let (selection, p) = self.selection(p)?;
        // PRIMARY and SECONDARY are not supported: neither requested nor served
        let clipboard = selection == VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD;
        match ty {
            VD_AGENT_CLIPBOARD_GRAB if clipboard => {
                // the guest owns the clipboard now; types[] are u32s (no GRAB_SERIAL announced)
                self.our_text = None;
                self.awaiting_text = false;
                self.guest_offer = p
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|t| *t == VD_AGENT_CLIPBOARD_UTF8_TEXT.to_le_bytes());
                if self.guest_offer {
                    self.events.push(AgentEvent::ClipboardOffered);
                }
            }
            VD_AGENT_CLIPBOARD_REQUEST if clipboard => {
                let want = le32(p, 0)?;
                match &self.our_text {
                    Some(text)
                        if want == VD_AGENT_CLIPBOARD_UTF8_TEXT
                            && self.pending_bytes() + text.len() <= MAX_PENDING_BYTES =>
                    {
                        let text = text.clone();
                        self.queue_clipboard(
                            VD_AGENT_CLIPBOARD,
                            &VD_AGENT_CLIPBOARD_UTF8_TEXT.to_le_bytes(),
                            text.as_bytes(),
                        );
                    }
                    // nothing to give: answer with type NONE, as spice-gtk does, instead of
                    // leaving the guest waiting
                    _ => self.queue_clipboard(
                        VD_AGENT_CLIPBOARD,
                        &VD_AGENT_CLIPBOARD_NONE.to_le_bytes(),
                        &[],
                    ),
                }
            }
            VD_AGENT_CLIPBOARD if clipboard && self.awaiting_text => {
                self.awaiting_text = false;
                if le32(p, 0)? == VD_AGENT_CLIPBOARD_UTF8_TEXT {
                    let text = String::from_utf8_lossy(&p[4..]).into_owned();
                    self.events.push(AgentEvent::ClipboardText(text));
                }
            }
            VD_AGENT_CLIPBOARD_RELEASE if clipboard => {
                self.guest_offer = false;
                self.awaiting_text = false;
                self.events.push(AgentEvent::ClipboardReleased);
            }
            _ => {}
        }
        Ok(())
    }

    fn pending_bytes(&self) -> usize {
        self.pending_out.iter().map(Vec::len).sum()
    }
}
