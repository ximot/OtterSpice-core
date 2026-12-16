//! Playback channel: raw S16 PCM from the guest. Pure function on bytes; this client sends
//! nothing on the channel beyond what `common::handle` does (no OPUS/VOLUME/LATENCY caps).
//!
//! Layouts from spice-common `spice.proto` (`PlaybackChannel`), type numbers from
//! spice-protocol `enums.h`. VOLUME, MUTE, LATENCY and the rest are ignored.

use crate::proto::consts::*;

/// `SPICE_AUDIO_FMT_S16`.
const FMT_S16: u16 = 1;
/// Sanity caps on START (real guests send 1 or 2 channels at 8 to 48 kHz).
const MAX_CHANNELS: u32 = 8;
const MIN_RATE: u32 = 8000;
const MAX_RATE: u32 = 192_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioEvent {
    AudioStart {
        rate: u32,
        channels: u32,
    },
    /// Interleaved samples exactly as received (a stray odd trailing byte is dropped).
    AudioData(Vec<i16>),
    AudioStop,
    /// A malformed message or unsupported parameters; the channel carries on.
    Dropped(&'static str),
}

#[derive(Debug)]
pub struct PlaybackState {
    /// Servers send RAW unless OPUS/CELT was advertised; anything else is ignored.
    raw: bool,
    /// A START this client accepts is active.
    playing: bool,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            raw: true,
            playing: false,
        }
    }
}

/// Playback channel messages (type >= 101); base messages go through `common::handle`.
/// Bad guest payloads never fail the session: they come back as [`AudioEvent::Dropped`].
pub fn handle_playback(msg: (u16, &[u8]), st: &mut PlaybackState) -> Vec<AudioEvent> {
    let (ty, b) = msg;
    let mut ev = Vec::new();
    match ty {
        SPICE_MSG_PLAYBACK_MODE => {
            // time u32, mode u16
            let Some(mode) = b.get(4..6) else {
                return vec![AudioEvent::Dropped("short PLAYBACK_MODE")];
            };
            st.raw = mode[0] == SPICE_AUDIO_DATA_MODE_RAW && mode[1] == 0;
            if !st.raw && std::mem::take(&mut st.playing) {
                ev.push(AudioEvent::AudioStop);
            }
        }
        SPICE_MSG_PLAYBACK_START => {
            // channels u32, format u16, frequency u32, time u32
            let Some(h) = b.get(..14) else {
                st.playing = false;
                return vec![AudioEvent::Dropped("short PLAYBACK_START")];
            };
            let channels = u32::from_le_bytes(h[..4].try_into().unwrap());
            let format = u16::from_le_bytes(h[4..6].try_into().unwrap());
            let rate = u32::from_le_bytes(h[6..10].try_into().unwrap());
            st.playing = false;
            if !st.raw {
                // non-RAW mode: audio is ignored
            } else if format != FMT_S16
                || !(1..=MAX_CHANNELS).contains(&channels)
                || !(MIN_RATE..=MAX_RATE).contains(&rate)
            {
                ev.push(AudioEvent::Dropped("unsupported PLAYBACK_START"));
            } else {
                st.playing = true;
                ev.push(AudioEvent::AudioStart { rate, channels });
            }
        }
        SPICE_MSG_PLAYBACK_DATA if st.playing => match b.get(4..) {
            // time u32, then samples
            Some(pcm) => ev.push(AudioEvent::AudioData(
                pcm.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&s| i16::from_le_bytes(s))
                    .collect(),
            )),
            None => ev.push(AudioEvent::Dropped("short PLAYBACK_DATA")),
        },
        SPICE_MSG_PLAYBACK_STOP if std::mem::take(&mut st.playing) => {
            ev.push(AudioEvent::AudioStop)
        }
        _ => {}
    }
    ev
}
