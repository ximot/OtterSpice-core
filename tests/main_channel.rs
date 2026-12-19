//! Pure-function tests for the main channel and the common base messages.

use otterspice_core::{
    channels::{
        common::{self, AckState, Outgoing},
        main::{CLIENT_AGENT_TOKENS, MainState, handle_main},
    },
    proto::consts::*,
};

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// SpiceMsgMainInit: session_id, display_channels_hint, supported_mouse_modes,
/// current_mouse_mode, agent_connected, agent_tokens, multi_media_time, ram_hint.
fn init(agent: u32) -> Vec<u8> {
    u32s(&[0xabcd, 1, 3, 1, agent, 10, 0, 0])
}

fn types(o: &[Outgoing]) -> Vec<u16> {
    o.iter().map(|m| m.ty).collect()
}

#[test]
fn main_init_requests_client_mouse_and_agent() {
    let mut st = MainState::default();
    let out = handle_main((SPICE_MSG_MAIN_INIT, &init(1)), &mut st).unwrap();
    assert_eq!(
        types(&out),
        [
            SPICE_MSGC_MAIN_ATTACH_CHANNELS,
            SPICE_MSGC_MAIN_MOUSE_MODE_REQUEST,
            SPICE_MSGC_MAIN_AGENT_START,
            SPICE_MSGC_MAIN_AGENT_DATA
        ]
    );
    assert_eq!(out[1].body, SPICE_MOUSE_MODE_CLIENT.to_le_bytes());
    assert_eq!(out[2].body, CLIENT_AGENT_TOKENS.to_le_bytes());
    // VDAgentMessage{protocol 1, ANNOUNCE_CAPABILITIES 6, opaque 0, size 8} + request 1 + caps
    // (MONITORS_CONFIG | CLIPBOARD_BY_DEMAND | CLIPBOARD_SELECTION = bits 1, 5, 6)
    assert_eq!(out[3].body, u32s(&[1, 6, 0, 0, 8, 1, 0b0110_0010]));
    assert_eq!(
        (
            st.session_id,
            st.mouse_mode,
            st.agent.connected(),
            st.agent.tokens()
        ),
        // the announce spent one of the 10 tokens
        (0xabcd, 1, true, 9)
    );
}

#[test]
fn agent_data_waits_for_tokens() {
    // no tokens granted: AGENT_START goes out, the announce waits for AGENT_TOKEN
    let mut st = MainState::default();
    let out = handle_main(
        (SPICE_MSG_MAIN_INIT, &u32s(&[0xabcd, 1, 3, 1, 1, 0, 0, 0])),
        &mut st,
    )
    .unwrap();
    assert_eq!(
        types(&out),
        [
            SPICE_MSGC_MAIN_ATTACH_CHANNELS,
            SPICE_MSGC_MAIN_MOUSE_MODE_REQUEST,
            SPICE_MSGC_MAIN_AGENT_START
        ]
    );
    let out = handle_main((SPICE_MSG_MAIN_AGENT_TOKEN, &1u32.to_le_bytes()), &mut st).unwrap();
    assert_eq!(types(&out), [SPICE_MSGC_MAIN_AGENT_DATA]);
    assert_eq!(out[0].body, u32s(&[1, 6, 0, 0, 8, 1, 0b0110_0010]));
    // the token is spent
    let out = handle_main((SPICE_MSG_MAIN_AGENT_TOKEN, &1u32.to_le_bytes()), &mut st).unwrap();
    assert!(out.is_empty());
}

#[test]
fn main_init_without_agent_skips_agent_start() {
    let mut st = MainState::default();
    let out = handle_main((SPICE_MSG_MAIN_INIT, &init(0)), &mut st).unwrap();
    assert_eq!(
        types(&out),
        [
            SPICE_MSGC_MAIN_ATTACH_CHANNELS,
            SPICE_MSGC_MAIN_MOUSE_MODE_REQUEST
        ]
    );
    assert!(!st.agent.connected());
}

#[test]
fn main_tracks_channels_mouse_mode_and_agent() {
    let mut st = MainState::default();
    let list = [&2u32.to_le_bytes()[..], &[2, 0, 4, 0]].concat();
    assert!(
        handle_main((SPICE_MSG_MAIN_CHANNELS_LIST, &list), &mut st)
            .unwrap()
            .is_empty()
    );
    assert_eq!(st.channels, [(2, 0), (4, 0)]);

    handle_main((SPICE_MSG_MAIN_MOUSE_MODE, &[3, 0, 2, 0]), &mut st).unwrap();
    assert_eq!(st.mouse_mode, 2);

    let out = handle_main(
        (SPICE_MSG_MAIN_AGENT_CONNECTED_TOKENS, &7u32.to_le_bytes()),
        &mut st,
    )
    .unwrap();
    assert_eq!(
        types(&out),
        [SPICE_MSGC_MAIN_AGENT_START, SPICE_MSGC_MAIN_AGENT_DATA]
    );
    assert_eq!((st.agent.connected(), st.agent.tokens()), (true, 6));
    handle_main((SPICE_MSG_MAIN_AGENT_TOKEN, &3u32.to_le_bytes()), &mut st).unwrap();
    assert_eq!(st.agent.tokens(), 9);
    handle_main((SPICE_MSG_MAIN_AGENT_DISCONNECTED, &[0; 4]), &mut st).unwrap();
    assert!(!st.agent.connected());
}

#[test]
fn duplicate_channels_are_listed_once() {
    let mut st = MainState::default();
    let list = [&4u32.to_le_bytes()[..], &[2, 0, 3, 0, 2, 0, 3, 0]].concat();
    handle_main((SPICE_MSG_MAIN_CHANNELS_LIST, &list), &mut st).unwrap();
    assert_eq!(st.channels, [(2, 0), (3, 0)]);
}

#[test]
fn main_rejects_truncated_messages() {
    let mut st = MainState::default();
    assert!(handle_main((SPICE_MSG_MAIN_INIT, &[0; 8]), &mut st).is_err());
    assert!(handle_main((SPICE_MSG_MAIN_CHANNELS_LIST, &u32s(&[1000])), &mut st).is_err());
}

#[test]
fn ping_gets_pong() {
    // SpiceMsgPing: id, timestamp, then payload that must not be echoed
    let mut ping = 7u32.to_le_bytes().to_vec();
    ping.extend(0x1122_3344_5566_7788u64.to_le_bytes());
    ping.extend([0xee; 100]);
    let out = common::handle((SPICE_MSG_PING, &ping), &mut AckState::default()).unwrap();
    assert_eq!(
        out,
        [Outgoing {
            ty: SPICE_MSGC_PONG,
            body: ping[..12].to_vec()
        }]
    );
    assert!(common::handle((SPICE_MSG_PING, &ping[..8]), &mut AckState::default()).is_err());
}

#[test]
fn set_ack_syncs_and_acks_every_window() {
    let mut ack = AckState::default();
    let out = common::handle((SPICE_MSG_SET_ACK, &u32s(&[5, 3])), &mut ack).unwrap();
    assert_eq!(
        out,
        [Outgoing {
            ty: SPICE_MSGC_ACK_SYNC,
            body: 5u32.to_le_bytes().to_vec()
        }]
    );
    // window 3: the 3rd and 6th messages are acked, the others are not
    let got: Vec<usize> = (1..=7)
        .filter(|_| !common::handle((200, &[]), &mut ack).unwrap().is_empty())
        .collect();
    assert_eq!(got, [3, 6]);
}

/// First recorded message of `ty` on `chan` in the Linux (Incus, ai2:Ubuntu) recording.
fn fixture(chan: &str, ty: u16) -> Vec<u8> {
    let dir = format!(
        "{}/tests/fixtures/rec-linux/{chan}",
        env!("CARGO_MANIFEST_DIR")
    );
    let suffix = format!("-{ty}.bin");
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(&suffix))
        .collect();
    names.sort();
    std::fs::read(format!("{dir}/{}", names.first().expect("no such fixture"))).unwrap()
}

#[test]
fn recorded_main_init_answers_attach_mouse_and_agent() {
    let mut st = MainState::default();
    let init = fixture("main", SPICE_MSG_MAIN_INIT);
    let out = handle_main((SPICE_MSG_MAIN_INIT, &init), &mut st).unwrap();
    // the recorded guest runs spice-vdagent
    assert!(st.agent.connected());
    assert_ne!(st.session_id, 0);
    assert_eq!(
        types(&out),
        [
            SPICE_MSGC_MAIN_ATTACH_CHANNELS,
            SPICE_MSGC_MAIN_MOUSE_MODE_REQUEST,
            SPICE_MSGC_MAIN_AGENT_START,
            SPICE_MSGC_MAIN_AGENT_DATA
        ]
    );
}

#[test]
fn recorded_agent_announces_capabilities_to_us() {
    // VDAgentMessage header: protocol 1, type ANNOUNCE_CAPABILITIES (6), then request = 0 (a reply)
    let a = fixture("main", SPICE_MSG_MAIN_AGENT_DATA);
    assert_eq!((le(&a, 0), le(&a, 4), le(&a, 20)), (1, 6, 0));
}

fn le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

#[test]
fn recorded_channels_list_has_display_cursor_playback() {
    let mut st = MainState::default();
    handle_main(
        (
            SPICE_MSG_MAIN_CHANNELS_LIST,
            &fixture("main", SPICE_MSG_MAIN_CHANNELS_LIST),
        ),
        &mut st,
    )
    .unwrap();
    for ch in [
        SPICE_CHANNEL_DISPLAY,
        SPICE_CHANNEL_CURSOR,
        SPICE_CHANNEL_PLAYBACK,
    ] {
        assert!(st.channels.contains(&(ch, 0)), "{:?}", st.channels);
    }
}

#[test]
fn recorded_set_ack_gets_ack_sync_with_same_generation() {
    let set_ack = fixture("display", SPICE_MSG_SET_ACK);
    let out = common::handle((SPICE_MSG_SET_ACK, &set_ack), &mut AckState::default()).unwrap();
    assert_eq!(
        out,
        [Outgoing {
            ty: SPICE_MSGC_ACK_SYNC,
            body: set_ack[..4].to_vec()
        }]
    );
}

#[test]
fn recorded_playback_mode_is_raw() {
    // body: time u32, mode u8; the plan relies on RAW (no Opus advertised)
    assert_eq!(
        fixture("playback", SPICE_MSG_PLAYBACK_MODE)[4],
        SPICE_AUDIO_DATA_MODE_RAW
    );
}

#[test]
fn set_ack_with_zero_window_disables_acks() {
    let mut ack = AckState::default();
    common::handle((SPICE_MSG_SET_ACK, &u32s(&[1, 2])), &mut ack).unwrap();
    // window 0 is still answered with ACK_SYNC but turns ACKs off, like spice-gtk
    let out = common::handle((SPICE_MSG_SET_ACK, &u32s(&[2, 0])), &mut ack).unwrap();
    assert_eq!(types(&out), [SPICE_MSGC_ACK_SYNC]);
    assert!((0..50).all(|_| common::handle((200, &[]), &mut ack).unwrap().is_empty()));
}

#[test]
fn recorded_playback_start_is_48k_stereo_s16() {
    // SpiceMsgPlaybackStart: channels u32, format u16 (SPICE_AUDIO_FMT_S16 = 1), frequency u32, time u32
    let b = fixture("playback", SPICE_MSG_PLAYBACK_START);
    assert_eq!(
        (le(&b, 0), u16::from_le_bytes([b[4], b[5]]), le(&b, 6)),
        (2, 1, 48000)
    );
}

#[test]
fn recorded_display_has_lz_rgb_first_frame_and_bitmaps() {
    use otterspice_core::recorder::draw_copy_image_type;
    let dir = format!(
        "{}/tests/fixtures/rec-linux/display",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut names: Vec<_> = std::fs::read_dir(dir.clone())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with("-304.bin"))
        .collect();
    names.sort();
    let kinds: Vec<_> = names
        .iter()
        .map(|n| draw_copy_image_type(&std::fs::read(format!("{dir}/{n}")).unwrap()))
        .collect();
    // SPICE_IMAGE_TYPE_LZ_RGB = 101 for the initial full frame, BITMAP = 0 for later updates
    assert_eq!(kinds[0], Some(101));
    assert!(kinds[1..].iter().all(|k| *k == Some(0)));
}

#[test]
fn mouse_mode_offering_client_later_requests_it() {
    // Session opened before the guest agent: server mode only, then the agent makes client mode available.
    let mut st = MainState::default();
    let out = handle_main((SPICE_MSG_MAIN_MOUSE_MODE, &[3, 0, 1, 0]), &mut st).unwrap();
    assert_eq!(types(&out), vec![SPICE_MSGC_MAIN_MOUSE_MODE_REQUEST]);
    assert_eq!(out[0].body, SPICE_MOUSE_MODE_CLIENT.to_le_bytes());
    let out = handle_main((SPICE_MSG_MAIN_MOUSE_MODE, &[3, 0, 2, 0]), &mut st).unwrap();
    assert!(out.is_empty(), "already in client mode");
    let out = handle_main((SPICE_MSG_MAIN_MOUSE_MODE, &[1, 0, 1, 0]), &mut st).unwrap();
    assert!(out.is_empty(), "client mode not offered");
}
