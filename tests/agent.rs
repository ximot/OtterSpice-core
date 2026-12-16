//! Guest agent tests: byte-exact messages against `spice/vd_agent.h`, token accounting, chunking
//! and reassembly. Everything goes through `handle_main`, the way the main channel drives it.

use otterspice_core::{
    agent::{AgentError, AgentEvent, MAX_EVENTS, MAX_PENDING_CHUNKS},
    channels::{
        common::Outgoing,
        main::{MainState, handle_main},
    },
    proto::consts::*,
};

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// `VDAgentMessage { protocol 1, type, opaque 0, size }` + payload.
fn msg(ty: u32, payload: &[u8]) -> Vec<u8> {
    let mut m = u32s(&[1, ty, 0, 0, payload.len() as u32]);
    m.extend(payload);
    m
}

/// MONITORS_CONFIG | CLIPBOARD_BY_DEMAND | CLIPBOARD_SELECTION (bits 1, 5, 6).
const ALL: u32 = 0b0110_0010;
/// Same without CLIPBOARD_SELECTION: clipboard messages carry no selection prefix.
const NO_SEL: u32 = 0b0010_0010;
const TEXT: &str = "zażółć gęślą jaźń";

fn bodies(out: Vec<Outgoing>) -> Vec<Vec<u8>> {
    out.into_iter()
        .map(|m| {
            assert_eq!(m.ty, SPICE_MSGC_MAIN_AGENT_DATA);
            m.body
        })
        .collect()
}

/// Feeds one chunk of guest agent data to the main channel.
fn feed(
    st: &mut MainState,
    chunk: &[u8],
) -> Result<Vec<Outgoing>, otterspice_core::proto::SpiceError> {
    handle_main((SPICE_MSG_MAIN_AGENT_DATA, chunk), st)
}

/// A connected agent that has announced `caps` (reply, `request = 0`); the handshake traffic and
/// events are drained, `tokens` is what the server granted before the announce.
fn setup(caps: u32, tokens: u32) -> MainState {
    let mut st = MainState::default();
    handle_main(
        (SPICE_MSG_MAIN_INIT, &u32s(&[1, 1, 3, 1, 1, tokens, 0, 0])),
        &mut st,
    )
    .unwrap();
    let out = feed(&mut st, &msg(6, &u32s(&[0, caps]))).unwrap();
    assert!(out.is_empty(), "a reply (request 0) is not answered");
    assert_eq!(
        st.agent.take_events(),
        [AgentEvent::AgentConnected(true), AgentEvent::AgentReady]
    );
    st
}

#[test]
fn clipboard_roundtrip() {
    let mut st = setup(ALL, 100);
    let out = st.agent.set_clipboard_text(TEXT.into()).unwrap();
    // GRAB: selection CLIPBOARD (0) + 3 reserved bytes, then types[] = [UTF8_TEXT]
    assert_eq!(bodies(out), [msg(7, &u32s(&[0, 1]))]);
    // the text only leaves on the guest's REQUEST(selection 0, UTF8_TEXT)
    let out = feed(&mut st, &msg(8, &u32s(&[0, 1]))).unwrap();
    let mut reply = u32s(&[0, 1]);
    reply.extend(TEXT.as_bytes());
    assert_eq!(bodies(out), [msg(4, &reply)]);
    // UTF-8 bytes unchanged on the wire
    assert!(reply.ends_with(
        b"za\xc5\xbc\xc3\xb3\xc5\x82\xc4\x87 g\xc4\x99\xc5\x9bl\xc4\x85 ja\xc5\xba\xc5\x84"
    ));
}

#[test]
fn guest_clipboard_arrives_even_in_tiny_chunks() {
    let mut st = setup(ALL, 100);
    assert_eq!(
        st.agent.request_clipboard(),
        Err(AgentError::NoOffer),
        "nothing to ask for before a GRAB"
    );
    assert!(feed(&mut st, &msg(7, &u32s(&[0, 1]))).unwrap().is_empty());
    assert_eq!(st.agent.take_events(), [AgentEvent::ClipboardOffered]);

    let out = st.agent.request_clipboard().unwrap();
    assert_eq!(bodies(out), [msg(8, &u32s(&[0, 1]))]);

    let mut data = u32s(&[0, 1]);
    data.extend(TEXT.as_bytes());
    let full = msg(4, &data);
    for chunk in full.chunks(7) {
        feed(&mut st, chunk).unwrap();
    }
    assert_eq!(
        st.agent.take_events(),
        [AgentEvent::ClipboardText(TEXT.into())]
    );
    // not requested again: unsolicited data is dropped
    feed(&mut st, &full).unwrap();
    assert!(st.agent.take_events().is_empty());

    feed(&mut st, &msg(9, &u32s(&[0]))).unwrap();
    assert_eq!(st.agent.take_events(), [AgentEvent::ClipboardReleased]);
}

#[test]
fn primary_selection_is_ignored() {
    let mut st = setup(ALL, 100);
    // GRAB / REQUEST / RELEASE for PRIMARY (selection 1)
    assert!(feed(&mut st, &msg(7, &u32s(&[1, 1]))).unwrap().is_empty());
    assert!(feed(&mut st, &msg(8, &u32s(&[1, 1]))).unwrap().is_empty());
    assert!(feed(&mut st, &msg(9, &u32s(&[1]))).unwrap().is_empty());
    assert!(st.agent.take_events().is_empty());
    assert_eq!(st.agent.request_clipboard(), Err(AgentError::NoOffer));
}

#[test]
fn request_we_cannot_serve_gets_type_none() {
    let mut st = setup(ALL, 100);
    // nothing set yet: VDAgentClipboard{ selection 0, type NONE } without data
    let out = feed(&mut st, &msg(8, &u32s(&[0, 1]))).unwrap();
    assert_eq!(bodies(out), [msg(4, &u32s(&[0, 0]))]);
    // the guest grabbing the clipboard ends our ownership
    st.agent.set_clipboard_text(TEXT.into()).unwrap();
    feed(&mut st, &msg(7, &u32s(&[0, 1]))).unwrap();
    let out = feed(&mut st, &msg(8, &u32s(&[0, 1]))).unwrap();
    assert_eq!(bodies(out), [msg(4, &u32s(&[0, 0]))]);
    // an image request is not served either
    st.agent.set_clipboard_text(TEXT.into()).unwrap();
    let out = feed(&mut st, &msg(8, &u32s(&[0, 2]))).unwrap();
    assert_eq!(bodies(out), [msg(4, &u32s(&[0, 0]))]);
}

#[test]
fn without_selection_cap_there_is_no_prefix() {
    let mut st = setup(NO_SEL, 100);
    let out = st.agent.set_clipboard_text("x".into()).unwrap();
    assert_eq!(bodies(out), [msg(7, &u32s(&[1]))]);
    let out = feed(&mut st, &msg(8, &u32s(&[1]))).unwrap();
    let mut reply = u32s(&[1]);
    reply.push(b'x');
    assert_eq!(bodies(out), [msg(4, &reply)]);

    feed(&mut st, &msg(7, &u32s(&[1]))).unwrap();
    assert_eq!(st.agent.take_events(), [AgentEvent::ClipboardOffered]);
    let out = st.agent.request_clipboard().unwrap();
    assert_eq!(bodies(out), [msg(8, &u32s(&[1]))]);
}

#[test]
fn large_paste_is_chunked() {
    let text = "ż".repeat(51_200); // 102 400 bytes
    // 3 tokens: one is gone for our announce, one goes to the GRAB, one to the first chunk
    let mut st = setup(ALL, 3);
    let out = st.agent.set_clipboard_text(text.clone()).unwrap();
    assert_eq!(bodies(out).len(), 1);
    assert_eq!(st.agent.tokens(), 1);

    let mut sent = bodies(feed(&mut st, &msg(8, &u32s(&[0, 1]))).unwrap());
    assert_eq!(sent.len(), 1, "no tokens left after the first chunk");
    assert_eq!(st.agent.tokens(), 0);
    assert!(st.agent.flush().is_empty());

    for grant in [10u32, 1000] {
        let out = handle_main((SPICE_MSG_MAIN_AGENT_TOKEN, &grant.to_le_bytes()), &mut st).unwrap();
        // chunks only go out within the grant
        assert_eq!(out.len(), if grant == 10 { 10 } else { 40 });
        sent.extend(bodies(out));
    }
    assert!(sent.iter().all(|c| c.len() <= VD_AGENT_MAX_DATA_SIZE));
    assert_eq!(sent.len(), 51);
    assert_eq!(sent[0].len(), 2048);

    let mut payload = u32s(&[0, 1]);
    payload.extend(text.as_bytes());
    assert_eq!(sent.concat(), msg(4, &payload));
}

#[test]
fn no_agent_fails_fast() {
    let mut st = MainState::default();
    handle_main(
        (SPICE_MSG_MAIN_INIT, &u32s(&[1, 1, 3, 1, 0, 10, 0, 0])),
        &mut st,
    )
    .unwrap();
    assert_eq!(
        st.agent.set_clipboard_text(TEXT.into()),
        Err(AgentError::AgentUnavailable)
    );
    assert_eq!(
        st.agent.set_monitor_size(1440, 900),
        Err(AgentError::AgentUnavailable)
    );
    assert_eq!(
        st.agent.request_clipboard(),
        Err(AgentError::AgentUnavailable)
    );
    assert!(st.agent.flush().is_empty(), "nothing was queued");

    // an agent showing up later does not get stale messages: only START and the announce
    let out = handle_main(
        (SPICE_MSG_MAIN_AGENT_CONNECTED_TOKENS, &10u32.to_le_bytes()),
        &mut st,
    )
    .unwrap();
    assert_eq!(out.len(), 2);
}

#[test]
fn nothing_is_sent_before_the_guest_announced_its_caps() {
    let mut st = MainState::default();
    handle_main(
        (SPICE_MSG_MAIN_INIT, &u32s(&[1, 1, 3, 1, 1, 10, 0, 0])),
        &mut st,
    )
    .unwrap();
    assert!(matches!(
        st.agent.set_clipboard_text(TEXT.into()),
        Err(AgentError::Unsupported(_))
    ));
    assert!(matches!(
        st.agent.set_monitor_size(800, 600),
        Err(AgentError::Unsupported(_))
    ));
    // a guest without MONITORS_CONFIG
    let mut st = setup(0b0110_0000, 10);
    assert!(matches!(
        st.agent.set_monitor_size(800, 600),
        Err(AgentError::Unsupported(_))
    ));
}

#[test]
fn monitors_config_bytes() {
    let mut st = setup(ALL, 100);
    let out = st.agent.set_monitor_size(1440, 900).unwrap();
    // VDAgentMessage{1, MONITORS_CONFIG 2, opaque 0, size 28}, then VDAgentMonitorsConfig
    // {num_of_monitors 1, flags 0} and one VDAgentMonConfig {height 900, width 1440, depth 32,
    // x 0, y 0}: note height comes before width.
    assert_eq!(
        bodies(out),
        [u32s(&[1, 2, 0, 0, 28, 1, 0, 900, 1440, 32, 0, 0])]
    );
    // spice-gtk sends the width as it is (no rounding to 8)
    let out = st.agent.set_monitor_size(1366, 768).unwrap();
    assert_eq!(
        bodies(out),
        [u32s(&[1, 2, 0, 0, 28, 1, 0, 768, 1366, 32, 0, 0])]
    );
    // 0 would disable the monitor, which needs SPARSE_MONITORS_CONFIG
    assert_eq!(
        st.agent.set_monitor_size(0, 900),
        Err(AgentError::InvalidSize)
    );
    assert_eq!(
        st.agent.set_monitor_size(1440, 0),
        Err(AgentError::InvalidSize)
    );
    assert!(st.agent.flush().is_empty());
}

#[test]
fn guest_request_for_caps_is_answered() {
    let mut st = setup(ALL, 100);
    let out = feed(&mut st, &msg(6, &u32s(&[1, ALL]))).unwrap();
    // our reply is request 0 with the 3 caps we announce
    assert_eq!(bodies(out), [msg(6, &u32s(&[0, 0b0110_0010]))]);
}

fn dropped(st: &mut MainState) -> Vec<&'static str> {
    st.agent
        .take_events()
        .into_iter()
        .filter_map(|e| match e {
            AgentEvent::Dropped(why) => Some(why),
            _ => None,
        })
        .collect()
}

#[test]
fn oversized_message_is_skipped_and_the_next_one_decodes() {
    let valid = msg(7, &u32s(&[0, 1]));
    let header = u32s(&[1, 4, 0, 0, (16 << 20) + 1]); // 16 MiB + 1 announced
    // header alone, body in 1 MiB chunks (never stored), then a valid message
    let mut st = setup(ALL, 100);
    assert!(feed(&mut st, &header).unwrap().is_empty());
    assert_eq!(dropped(&mut st), ["oversized agent message"]);
    for _ in 0..16 {
        feed(&mut st, &vec![0xaa; 1 << 20]).unwrap();
    }
    feed(&mut st, &[0xaa]).unwrap(); // the last body byte
    feed(&mut st, &valid).unwrap();
    assert_eq!(st.agent.take_events(), [AgentEvent::ClipboardOffered]);

    // the end of the oversized body and the valid message in one chunk
    let mut st = setup(ALL, 100);
    feed(&mut st, &header).unwrap();
    st.agent.take_events();
    feed(&mut st, &vec![0xaa; 16 << 20]).unwrap();
    let mut tail = vec![0xaa];
    tail.extend(&valid);
    feed(&mut st, &tail).unwrap();
    assert_eq!(st.agent.take_events(), [AgentEvent::ClipboardOffered]);

    // everything in a single chunk, with u32::MAX as the size
    let mut st = setup(ALL, 100);
    feed(&mut st, &u32s(&[1, 4, 0, 0, u32::MAX])).unwrap();
    assert_eq!(dropped(&mut st), ["oversized agent message"]);
    // the main channel is still alive and other messages are handled
    assert!(st.agent.set_monitor_size(800, 600).is_ok());
}

#[test]
fn broken_framing_does_not_kill_the_channel() {
    let mut st = setup(ALL, 100);
    // wrong protocol: no way to find the next message, the agent's data is ignored...
    assert!(feed(&mut st, &[0x55; 64]).unwrap().is_empty());
    assert_eq!(dropped(&mut st), ["bad agent protocol"]);
    feed(&mut st, &msg(7, &u32s(&[0, 1]))).unwrap();
    assert!(st.agent.take_events().is_empty());
    // ...until the agent reconnects
    handle_main((SPICE_MSG_MAIN_AGENT_DISCONNECTED, &[]), &mut st).unwrap();
    handle_main(
        (SPICE_MSG_MAIN_AGENT_CONNECTED_TOKENS, &10u32.to_le_bytes()),
        &mut st,
    )
    .unwrap();
    feed(&mut st, &msg(6, &u32s(&[0, ALL]))).unwrap();
    feed(&mut st, &msg(7, &u32s(&[0, 1]))).unwrap();
    assert_eq!(
        st.agent.take_events(),
        [
            AgentEvent::AgentConnected(false),
            AgentEvent::AgentConnected(true),
            AgentEvent::AgentReady,
            AgentEvent::ClipboardOffered
        ]
    );
}

#[test]
fn malformed_messages_are_dropped_not_fatal() {
    let mut st = setup(ALL, 100);
    // REQUEST without a type, GRAB without the selection prefix, ANNOUNCE without request
    for m in [msg(8, &[0, 0, 0, 0]), msg(7, &[0]), msg(6, &[])] {
        assert!(feed(&mut st, &m).unwrap().is_empty());
    }
    assert_eq!(
        dropped(&mut st),
        [
            "short message",
            "short agent clipboard message",
            "short message"
        ]
    );
    // the framing is intact: the next message decodes
    feed(&mut st, &msg(7, &u32s(&[0, 1]))).unwrap();
    assert_eq!(st.agent.take_events(), [AgentEvent::ClipboardOffered]);
}

#[test]
fn request_answered_without_text_is_reported() {
    let mut st = setup(ALL, 100);
    feed(&mut st, &msg(7, &u32s(&[0, 1]))).unwrap();
    st.agent.request_clipboard().unwrap();
    st.agent.take_events();
    feed(&mut st, &msg(4, &u32s(&[0, 0]))).unwrap(); // type NONE
    assert_eq!(st.agent.take_events(), [AgentEvent::ClipboardFailed]);
}

#[test]
fn guest_floods_cannot_grow_the_queue() {
    // no tokens left after our announce: everything we answer waits in the queue
    let mut st = setup(ALL, 1);
    assert_eq!(st.agent.tokens(), 0);
    for _ in 0..10_000 {
        assert!(feed(&mut st, &msg(6, &u32s(&[1, ALL]))).unwrap().is_empty());
        assert!(feed(&mut st, &msg(8, &u32s(&[0, 1]))).unwrap().is_empty());
    }
    // one waiting ANNOUNCE reply and one waiting NONE reply, once the grant comes
    let out = handle_main((SPICE_MSG_MAIN_AGENT_TOKEN, &100u32.to_le_bytes()), &mut st).unwrap();
    assert_eq!(
        bodies(out),
        [msg(6, &u32s(&[0, 0b0110_0010])), msg(4, &u32s(&[0, 0]))]
    );
    // a fresh flood after they were sent is answered again
    feed(&mut st, &msg(8, &u32s(&[0, 1]))).unwrap();
    assert_eq!(st.agent.tokens(), 97, "answered, not suppressed");

    // text replies: one waits at a time (102 400 bytes + header and fields = 51 chunks, + GRAB)
    let mut st = setup(ALL, 1);
    st.agent.set_clipboard_text("ż".repeat(51_200)).unwrap();
    for _ in 0..1000 {
        feed(&mut st, &msg(8, &u32s(&[0, 1]))).unwrap();
    }
    let out = handle_main(
        (SPICE_MSG_MAIN_AGENT_TOKEN, &u32::MAX.to_le_bytes()),
        &mut st,
    )
    .unwrap();
    assert_eq!(out.len(), 1 + 51);
    // our own calls say so instead of growing the queue
    let mut st = setup(ALL, 1);
    let mut full = false;
    for _ in 0..=MAX_PENDING_CHUNKS {
        full |= st.agent.set_monitor_size(800, 600) == Err(AgentError::QueueFull);
    }
    assert!(full);
}

#[test]
fn request_flood_does_not_copy_a_huge_text_each_time() {
    // 16 MiB of text, no tokens: the GRAB and at most ONE reply wait in the queue
    let text = "a".repeat((16 << 20) - 8);
    let mut st = setup(ALL, 1);
    st.agent.set_clipboard_text(text.clone()).unwrap();
    let t = std::time::Instant::now();
    for _ in 0..10_000 {
        feed(&mut st, &msg(8, &u32s(&[0, 1]))).unwrap();
    }
    assert!(t.elapsed().as_secs() < 5, "{:?}", t.elapsed());
    let out = handle_main(
        (SPICE_MSG_MAIN_AGENT_TOKEN, &u32::MAX.to_le_bytes()),
        &mut st,
    )
    .unwrap();
    // GRAB (1 chunk) + header 20 + selection 4 + type 4 + text, in chunks
    assert_eq!(out.len(), 1 + (20 + 8 + text.len()).div_ceil(2048));
    // once it is sent the next REQUEST is answered again
    let out = feed(&mut st, &msg(8, &u32s(&[0, 1]))).unwrap();
    assert_eq!(out.len(), (20 + 8 + text.len()).div_ceil(2048));
}

#[test]
fn header_split_across_chunks_right_after_a_skip() {
    let valid = msg(7, &u32s(&[0, 1]));
    let mut st = setup(ALL, 100);
    feed(&mut st, &u32s(&[1, 4, 0, 0, (16 << 20) + 1])).unwrap();
    st.agent.take_events();
    feed(&mut st, &vec![0; 16 << 20]).unwrap();
    // last body byte + the first 9 bytes of the next header, then the rest
    let mut c = vec![0];
    c.extend(&valid[..9]);
    feed(&mut st, &c).unwrap();
    assert!(st.agent.take_events().is_empty());
    feed(&mut st, &valid[9..]).unwrap();
    assert_eq!(st.agent.take_events(), [AgentEvent::ClipboardOffered]);
}

#[test]
fn many_small_messages_in_one_chunk_take_linear_time() {
    let mut st = setup(ALL, 100);
    let one = msg(9, &u32s(&[0])); // RELEASE
    let chunk = one.repeat(100_000); // 2.4 MB
    let t = std::time::Instant::now();
    feed(&mut st, &chunk).unwrap();
    assert!(t.elapsed().as_secs() < 5, "{:?}", t.elapsed());
    // the event queue is capped too
    assert_eq!(st.agent.take_events().len(), MAX_EVENTS);
}

#[test]
fn two_messages_in_one_chunk_and_split_headers() {
    let mut st = setup(ALL, 100);
    let mut two = msg(7, &u32s(&[0, 1]));
    two.extend(msg(9, &u32s(&[0])));
    feed(&mut st, &two).unwrap();
    assert_eq!(
        st.agent.take_events(),
        [AgentEvent::ClipboardOffered, AgentEvent::ClipboardReleased]
    );
    let m = msg(7, &u32s(&[0, 1]));
    feed(&mut st, &m[..9]).unwrap();
    assert!(st.agent.take_events().is_empty());
    feed(&mut st, &m[9..]).unwrap();
    assert_eq!(st.agent.take_events(), [AgentEvent::ClipboardOffered]);
}

#[test]
fn disconnect_resets_the_agent() {
    let mut st = setup(ALL, 100);
    st.agent.set_clipboard_text(TEXT.into()).unwrap();
    handle_main((SPICE_MSG_MAIN_AGENT_DISCONNECTED, &[]), &mut st).unwrap();
    assert_eq!(st.agent.take_events(), [AgentEvent::AgentConnected(false)]);
    assert!(!st.agent.connected());
    assert_eq!(
        st.agent.set_monitor_size(800, 600),
        Err(AgentError::AgentUnavailable)
    );
    // the queued GRAB died with the agent
    assert!(st.agent.flush().is_empty());
    handle_main((SPICE_MSG_MAIN_AGENT_CONNECTED, &[]), &mut st).unwrap();
    assert_eq!(st.agent.take_events(), [AgentEvent::AgentConnected(true)]);
    // caps are unknown again until the new agent announces them
    assert!(matches!(
        st.agent.set_monitor_size(800, 600),
        Err(AgentError::Unsupported(_))
    ));
}

#[test]
fn recorded_guest_traffic_offers_the_clipboard_once() {
    // ANNOUNCE_CAPABILITIES, then GRABs for CLIPBOARD and PRIMARY from the recorded session
    let dir = format!(
        "{}/tests/fixtures/rec-linux/main",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut st = MainState::default();
    st.agent.take_events();
    for n in ["0004-109.bin", "0005-109.bin", "0006-109.bin"] {
        let b = std::fs::read(format!("{dir}/{n}")).unwrap();
        feed(&mut st, &b).unwrap();
    }
    // PRIMARY is ignored: a single offer
    assert_eq!(
        st.agent.take_events(),
        [AgentEvent::AgentReady, AgentEvent::ClipboardOffered]
    );
}
