//! Guest agent (spice-vdagent) over the main channel: text clipboard in both directions and
//! monitors config. Wire format: `spice/vd_agent.h` of spice-protocol; behaviour follows
//! spice-gtk `src/channel-main.c` (`agent_msg_queue_many`, `agent_clipboard_*`,
//! `spice_main_channel_send_monitor_config`, `main_agent_handle_msg`).
//!
//! `MainState` owns an [`Agent`]; `handle_main` feeds it and flushes it. The calls that queue
//! something (`set_clipboard_text`, `set_monitor_size`, `request_clipboard`) flush as well and
//! return the AGENT_DATA messages to write to the main channel, so nothing can be forgotten.
//! A bad guest message never fails the channel: it is dropped and reported as
//! [`AgentEvent::Dropped`].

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
/// Cap on queued-but-unsent chunks (so at most 32 MiB) while the server grants no tokens: a
/// message that does not fit is refused whole (guest-triggered replies are dropped).
pub const MAX_PENDING_CHUNKS: usize = 16 * 1024;
/// Cap on events waiting for `take_events`; further ones are dropped.
pub const MAX_EVENTS: usize = 1024;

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
    /// Too much is waiting for tokens from the server; nothing was queued.
    #[error("agent queue full")]
    QueueFull,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// The agent connected or went away (raw main channel state: its capabilities are not
    /// known yet, see `AgentReady`).
    AgentConnected(bool),
    /// The guest announced its capabilities: clipboard and monitors config can be used now.
    AgentReady,
    /// The guest grabbed the clipboard with text: ask for it with `request_clipboard`.
    ClipboardOffered,
    ClipboardText(String),
    /// Our `request_clipboard` was answered without text.
    ClipboardFailed,
    /// The guest let go of the clipboard.
    ClipboardReleased,
    /// A guest message was ignored: malformed, oversized or out of sync (the reason).
    Dropped(&'static str),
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
    /// Chunks flushed so far on this connection (with `pending_out.len()`: queue positions).
    sent: u64,
    /// Queue position of our last ANNOUNCE / NONE / text reply to the guest; one waiting is enough.
    announce_reply_at: Option<u64>,
    none_reply_at: Option<u64>,
    text_reply_at: Option<u64>,
    /// Guest message being reassembled (header included).
    rx: Vec<u8>,
    /// Bytes of an oversized guest message still to be discarded.
    skip: u64,
    /// The guest's framing is broken (bad protocol): ignore its data until it reconnects.
    desync: bool,
    /// The guest announced its capabilities.
    ready: bool,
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
        self.push_event(AgentEvent::AgentConnected(true));
        // the first message of a connection always fits
        let _ = self.queue(VD_AGENT_ANNOUNCE_CAPABILITIES, &announce(1));
    }

    pub(crate) fn on_disconnected(&mut self) {
        if self.connected {
            *self = Agent {
                tokens: self.tokens,
                events: std::mem::take(&mut self.events),
                ..Agent::default()
            };
            self.push_event(AgentEvent::AgentConnected(false));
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
        self.sent += n as u64;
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

    fn push_event(&mut self, e: AgentEvent) {
        if self.events.len() < MAX_EVENTS {
            self.events.push(e);
        }
    }

    /// Reports an ignored guest message (once in a row: a flood adds nothing).
    fn dropped(&mut self, why: &'static str) {
        if self.events.last() != Some(&AgentEvent::Dropped(why)) {
            self.push_event(AgentEvent::Dropped(why));
        }
    }

    /// Whether a message with a payload of `len` bytes fits in the queue (checked before any
    /// buffer for it is built).
    fn fits(&self, len: usize) -> bool {
        let chunks = (HEADER + len).div_ceil(VD_AGENT_MAX_DATA_SIZE);
        self.pending_out.len() + chunks <= MAX_PENDING_CHUNKS
    }

    /// A reply queued at position `at` is still waiting to be sent.
    fn waiting(&self, at: Option<u64>) -> bool {
        at.is_some_and(|i| i >= self.sent)
    }

    /// Wraps `payload` in a `VDAgentMessage` and queues it in chunks of
    /// `VD_AGENT_MAX_DATA_SIZE` (the first one carries the header, as spice-gtk does), unless
    /// that would exceed `MAX_PENDING_CHUNKS`. Callers keep `payload` within `MAX_MESSAGE_SIZE`.
    fn queue(&mut self, ty: u32, payload: &[u8]) -> Result<(), AgentError> {
        if !self.fits(payload.len()) {
            return Err(AgentError::QueueFull);
        }
        let mut m = Vec::with_capacity(HEADER + payload.len());
        m.extend(VD_AGENT_PROTOCOL.to_le_bytes());
        m.extend(ty.to_le_bytes());
        m.extend(0u64.to_le_bytes());
        m.extend((payload.len() as u32).to_le_bytes());
        m.extend(payload);
        self.pending_out
            .extend(m.chunks(VD_AGENT_MAX_DATA_SIZE).map(<[u8]>::to_vec));
        Ok(())
    }

    fn queue_clipboard(&mut self, ty: u32, fields: &[u8], data: &[u8]) -> Result<(), AgentError> {
        let payload = [&self.clipboard_prefix(), fields, data].concat();
        self.queue(ty, &payload)
    }

    /// `queue` for a fixed reply to the guest, of which one waiting at a time is enough
    /// (`slot` remembers where the last one was queued). Dropped when the queue is full.
    fn queue_reply(&mut self, ty: u32, payload: &[u8], slot: fn(&mut Agent) -> &mut Option<u64>) {
        let at = self.sent + self.pending_out.len() as u64;
        let last = *slot(self);
        if self.waiting(last) {
            return;
        }
        if self.queue(ty, payload).is_ok() {
            *slot(self) = Some(at);
        }
    }

    /// Takes the clipboard (`CLIPBOARD_GRAB` with UTF8_TEXT); `text` goes out when the guest
    /// asks for it.
    pub fn set_clipboard_text(&mut self, text: String) -> Result<Vec<Outgoing>, AgentError> {
        self.require(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND, "clipboard")?;
        if text.len() > MAX_MESSAGE_SIZE - 8 {
            return Err(AgentError::TooLarge);
        }
        self.queue_clipboard(
            VD_AGENT_CLIPBOARD_GRAB,
            &VD_AGENT_CLIPBOARD_UTF8_TEXT.to_le_bytes(),
            &[],
        )?;
        self.our_text = Some(text);
        self.guest_offer = false;
        self.awaiting_text = false;
        Ok(self.flush())
    }

    /// Asks for the text the guest offered (`ClipboardOffered`); it arrives as `ClipboardText`.
    pub fn request_clipboard(&mut self) -> Result<Vec<Outgoing>, AgentError> {
        self.require(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND, "clipboard")?;
        if !self.guest_offer {
            return Err(AgentError::NoOffer);
        }
        self.queue_clipboard(
            VD_AGENT_CLIPBOARD_REQUEST,
            &VD_AGENT_CLIPBOARD_UTF8_TEXT.to_le_bytes(),
            &[],
        )?;
        self.awaiting_text = true;
        Ok(self.flush())
    }

    /// `VD_AGENT_MONITORS_CONFIG` with one monitor at the origin, depth 32, flags 0. The size is
    /// sent as given: spice-gtk does no rounding (its `monitors_align` only places monitors).
    pub fn set_monitor_size(&mut self, w: u32, h: u32) -> Result<Vec<Outgoing>, AgentError> {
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
        )?;
        Ok(self.flush())
    }

    /// One AGENT_DATA body from the server: a piece of a guest message, which may span several
    /// chunks or share one with the next. Never fails: an oversized message is skipped to its
    /// end (its size is in the header), a broken header (wrong protocol) leaves no way to find
    /// the next message, so the guest's data is ignored until it reconnects; a message that
    /// does not parse is dropped. All of these are reported as `AgentEvent::Dropped`.
    pub(crate) fn on_data(&mut self, mut chunk: &[u8]) {
        if self.desync {
            return;
        }
        let n = self.skip.min(chunk.len() as u64) as usize;
        self.skip -= n as u64;
        chunk = &chunk[n..];
        if chunk.is_empty() {
            return;
        }
        let mut rx = std::mem::take(&mut self.rx);
        rx.extend_from_slice(chunk);
        // `pos` walks the buffer; the consumed prefix goes away once, at the end
        let mut pos = 0;
        while let Some(h) = rx.get(pos..pos + HEADER) {
            let word = |at: usize| u32::from_le_bytes(h[at..at + 4].try_into().unwrap());
            if word(0) != VD_AGENT_PROTOCOL {
                self.dropped("bad agent protocol");
                self.desync = true;
                pos = rx.len();
                break;
            }
            let (ty, size) = (word(4), word(16));
            let have = rx.len() - pos;
            if size as usize > MAX_MESSAGE_SIZE {
                // refused before anything is allocated for it; its body is thrown away as it
                // comes (u64: HEADER + size could overflow usize on 32-bit targets)
                self.dropped("oversized agent message");
                let total = HEADER as u64 + u64::from(size);
                if (have as u64) < total {
                    self.skip = total - have as u64;
                    pos = rx.len();
                    break;
                }
                pos += total as usize;
                continue;
            }
            let total = HEADER + size as usize;
            if have < total {
                break;
            }
            if let Err(e) = self.handle(ty, &rx[pos + HEADER..pos + total]) {
                self.dropped(match e {
                    SpiceError::Malformed(why) => why,
                    _ => "bad agent message",
                });
            }
            pos += total;
        }
        rx.drain(..pos);
        self.rx = rx;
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
                self.queue_reply(VD_AGENT_ANNOUNCE_CAPABILITIES, &announce(0), |a| {
                    &mut a.announce_reply_at
                });
            }
            if !self.ready {
                self.ready = true;
                self.push_event(AgentEvent::AgentReady);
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
                    self.push_event(AgentEvent::ClipboardOffered);
                }
            }
            VD_AGENT_CLIPBOARD_REQUEST if clipboard => {
                let want = le32(p, 0)?;
                match self.our_text.as_ref().map(String::len) {
                    Some(len) if want == VD_AGENT_CLIPBOARD_UTF8_TEXT => {
                        // Checked before anything is copied: a REQUEST flood must not cost a
                        // copy of the text each. One waiting text reply is enough; dropped
                        // when the queue is full.
                        let payload_len = self.clipboard_prefix().len() + 4 + len;
                        if !self.waiting(self.text_reply_at) && self.fits(payload_len) {
                            let at = self.sent + self.pending_out.len() as u64;
                            let text = self.our_text.take().unwrap_or_default();
                            let res = self.queue_clipboard(
                                VD_AGENT_CLIPBOARD,
                                &VD_AGENT_CLIPBOARD_UTF8_TEXT.to_le_bytes(),
                                text.as_bytes(),
                            );
                            self.our_text = Some(text);
                            if res.is_ok() {
                                self.text_reply_at = Some(at);
                            }
                        }
                    }
                    // nothing to give: answer with type NONE, as spice-gtk does, instead of
                    // leaving the guest waiting
                    _ => {
                        let payload = [
                            self.clipboard_prefix(),
                            VD_AGENT_CLIPBOARD_NONE.to_le_bytes().to_vec(),
                        ]
                        .concat();
                        self.queue_reply(VD_AGENT_CLIPBOARD, &payload, |a| &mut a.none_reply_at);
                    }
                }
            }
            VD_AGENT_CLIPBOARD if clipboard && self.awaiting_text => {
                self.awaiting_text = false;
                if le32(p, 0)? == VD_AGENT_CLIPBOARD_UTF8_TEXT {
                    let text = String::from_utf8_lossy(&p[4..]).into_owned();
                    self.push_event(AgentEvent::ClipboardText(text));
                } else {
                    self.push_event(AgentEvent::ClipboardFailed);
                }
            }
            VD_AGENT_CLIPBOARD_RELEASE if clipboard => {
                self.guest_offer = false;
                self.awaiting_text = false;
                self.push_event(AgentEvent::ClipboardReleased);
            }
            _ => {}
        }
        Ok(())
    }
}
