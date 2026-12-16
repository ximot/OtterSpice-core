//! Playback channel: raw S16 PCM from the guest. Pure function on bytes; this client sends
//! nothing on the channel beyond what `common::handle` does (no OPUS/VOLUME/LATENCY caps).
//!
//! Layouts from spice-common `spice.proto` (`PlaybackChannel`), type numbers from
//! spice-protocol `enums.h`. VOLUME, MUTE, LATENCY and the rest are ignored.

use crate::proto::{SpiceError, consts::*};

const MSG_DATA: u16 = 101;
const MSG_STOP: u16 = 104;
/// `SPICE_AUDIO_FMT_S16`.
const FMT_S16: u16 = 1;
/// Sanity cap on START's channel count (real guests send 1 or 2).
const MAX_CHANNELS: u32 = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioEvent {
    AudioStart {
        rate: u32,
        channels: u32,
    },
    /// Interleaved samples exactly as received (a stray odd trailing byte is dropped).
    AudioData(Vec<i16>),
    AudioStop,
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

fn short(what: &'static str) -> SpiceError {
    SpiceError::Malformed(what)
}

/// Playback channel messages (type >= 101); base messages go through `common::handle`.
pub fn handle_playback(
    msg: (u16, &[u8]),
    st: &mut PlaybackState,
) -> Result<Vec<AudioEvent>, SpiceError> {
    let (ty, b) = msg;
    let mut ev = Vec::new();
    match ty {
        SPICE_MSG_PLAYBACK_MODE => {
            // time u32, mode u16
            let mode = b.get(4..6).ok_or(short("short PLAYBACK_MODE"))?;
            st.raw = mode[0] == SPICE_AUDIO_DATA_MODE_RAW && mode[1] == 0;
        }
        SPICE_MSG_PLAYBACK_START => {
            // channels u32, format u16, frequency u32, time u32
            let h = b.get(..14).ok_or(short("short PLAYBACK_START"))?;
            let channels = u32::from_le_bytes(h[..4].try_into().unwrap());
            let format = u16::from_le_bytes(h[4..6].try_into().unwrap());
            let rate = u32::from_le_bytes(h[6..10].try_into().unwrap());
            st.playing = st.raw && format == FMT_S16 && (1..=MAX_CHANNELS).contains(&channels);
            if st.playing {
                ev.push(AudioEvent::AudioStart { rate, channels });
            }
        }
        MSG_DATA => {
            // time u32, then samples
            let pcm = b.get(4..).ok_or(short("short PLAYBACK_DATA"))?;
            if st.playing {
                ev.push(AudioEvent::AudioData(
                    pcm.as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&s| i16::from_le_bytes(s))
                        .collect(),
                ));
            }
        }
        MSG_STOP if std::mem::take(&mut st.playing) => ev.push(AudioEvent::AudioStop),
        _ => {}
    }
    Ok(ev)
}
