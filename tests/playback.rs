//! Playback channel: raw PCM passthrough. Layouts from spice-common `spice.proto`
//! (`PlaybackChannel`); the real session fixtures are under tests/fixtures/rec-linux/playback.

use otterspice_core::channels::playback::{AudioEvent, PlaybackState, handle_playback};

// enums.h: SPICE_MSG_PLAYBACK_*.
const DATA: u16 = 101;
const MODE: u16 = 102;
const START: u16 = 103;
const STOP: u16 = 104;
const VOLUME: u16 = 105;
const OPUS: u8 = 2; // SPICE_AUDIO_DATA_MODE_CELT_0_5_1 = 2, OPUS = 3: anything but RAW (1)

fn fixture(name: &str) -> Vec<u8> {
    let dir = format!(
        "{}/tests/fixtures/rec-linux/playback",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(format!("{dir}/{name}")).unwrap()
}

/// SpiceMsgPlaybackStart: channels u32, format u16 (S16 = 1), frequency u32, time u32.
fn start(channels: u32, format: u16, freq: u32) -> Vec<u8> {
    let mut b = channels.to_le_bytes().to_vec();
    b.extend(format.to_le_bytes());
    b.extend(freq.to_le_bytes());
    b.extend(0u32.to_le_bytes());
    b
}

/// SpiceMsgPlaybackPacket: time u32, then the samples.
fn data(bytes: &[u8]) -> Vec<u8> {
    let mut b = 0u32.to_le_bytes().to_vec();
    b.extend(bytes);
    b
}

fn pcm(s: &[i16]) -> Vec<u8> {
    s.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn run(st: &mut PlaybackState, ty: u16, b: &[u8]) -> Vec<AudioEvent> {
    handle_playback((ty, b), st).unwrap()
}

#[test]
fn pcm_passthrough() {
    let mut st = PlaybackState::default();
    assert_eq!(
        run(&mut st, START, &start(2, 1, 48000)),
        [AudioEvent::AudioStart {
            rate: 48000,
            channels: 2
        }]
    );
    let s = [1, -2, 300, i16::MIN];
    assert_eq!(
        run(&mut st, DATA, &data(&pcm(&s))),
        [AudioEvent::AudioData(s.to_vec())]
    );
    assert_eq!(run(&mut st, STOP, &[]), [AudioEvent::AudioStop]);
    assert!(
        run(&mut st, DATA, &data(&pcm(&s))).is_empty(),
        "no data after STOP"
    );
}

#[test]
fn recorded_session_replays() {
    let mut st = PlaybackState::default();
    assert!(run(&mut st, MODE, &fixture("0000-102.bin")).is_empty());
    assert_eq!(
        run(&mut st, START, &fixture("0001-103.bin")),
        [AudioEvent::AudioStart {
            rate: 48000,
            channels: 2
        }]
    );
    let d = fixture("0002-101.bin");
    let ev = run(&mut st, DATA, &d);
    let [AudioEvent::AudioData(v)] = ev.as_slice() else {
        panic!("{ev:?}")
    };
    assert_eq!(v.len(), (d.len() - 4) / 2);
    assert_eq!(
        run(&mut st, STOP, &fixture("0655-104.bin")),
        [AudioEvent::AudioStop]
    );
}

#[test]
fn odd_byte_count_drops_trailing_byte() {
    let mut st = PlaybackState::default();
    run(&mut st, START, &start(2, 1, 44100));
    let mut bytes = pcm(&[7, 8]);
    bytes.push(0xFF);
    assert_eq!(
        run(&mut st, DATA, &data(&bytes)),
        [AudioEvent::AudioData(vec![7, 8])]
    );
    assert_eq!(
        run(&mut st, DATA, &data(&[0xFF])),
        [AudioEvent::AudioData(vec![])]
    );
}

#[test]
fn short_messages_are_errors_not_panics() {
    let mut st = PlaybackState::default();
    for (ty, b) in [(START, vec![1; 9]), (DATA, vec![1; 3]), (MODE, vec![1; 5])] {
        assert!(handle_playback((ty, &b), &mut st).is_err(), "type {ty}");
    }
}

#[test]
fn non_raw_mode_ignores_audio() {
    let mut st = PlaybackState::default();
    let mut mode = 0u32.to_le_bytes().to_vec();
    mode.extend(u16::from(OPUS).to_le_bytes());
    assert!(run(&mut st, MODE, &mode).is_empty());
    assert!(run(&mut st, START, &start(2, 1, 48000)).is_empty());
    assert!(run(&mut st, DATA, &data(&pcm(&[1, 2]))).is_empty());
}

#[test]
fn unsupported_format_or_channels_ignored() {
    for (ch, fmt) in [(2, 2), (0, 1), (255, 1)] {
        let mut st = PlaybackState::default();
        assert!(run(&mut st, START, &start(ch, fmt, 48000)).is_empty());
        assert!(run(&mut st, DATA, &data(&pcm(&[1, 2]))).is_empty());
    }
}

#[test]
fn huge_data_does_not_panic_and_unrelated_messages_are_ignored() {
    let mut st = PlaybackState::default();
    run(&mut st, START, &start(2, 1, 48000));
    let big = data(&vec![1u8; 4 << 20]);
    let ev = run(&mut st, DATA, &big);
    assert!(matches!(ev.as_slice(), [AudioEvent::AudioData(v)] if v.len() == 2 << 20));
    assert!(run(&mut st, VOLUME, &[1, 2, 3]).is_empty());
    assert!(run(&mut st, 999, &[]).is_empty());
}
