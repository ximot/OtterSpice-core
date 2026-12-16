//! `Session` end to end: a fake Incus (HTTPS + websockets) whose data websockets run a fake
//! SPICE server replaying the `rec-linux` fixtures, driven through the public FFI API only.

mod common;

use std::{
    path::Path as FsPath,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::{
        Path, RawQuery, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::IntoResponse,
    routing::{get, post},
};
use common::{Cert, serve_tls};
use otterspice_core::{
    ffi::{AudioEvent, ChannelState, CoreError, RemoteConfig, SessionOptions},
    proto::{consts::*, read_msg, write_msg},
    session::{Session, SessionDelegate},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream},
    sync::Notify,
    time::sleep,
};

/// `SURFACE_CREATE` and `LINK_ERR_ERROR`.
const SURFACE_CREATE: u16 = 314;
const LINK_ERR_ERROR: u32 = 1;
const PUB_DER: &[u8] = include_bytes!("fixtures/spice_test_pub.der");
/// Delay between replayed messages: the display fixture then plays for about 460 ms.
const PACE: Duration = Duration::from_millis(10);

/// How the fake server misbehaves.
#[derive(Default)]
struct Script {
    /// Main channel: hold the guest agent's messages (from the first AGENT_DATA) until notified.
    hold_agent: Option<Arc<Notify>>,
    /// Channel types whose link is refused.
    refuse: Vec<u8>,
    /// Display: send damaged messages before the recording.
    garbage_display: bool,
    /// Closes the control websocket when notified.
    hangup: Arc<Notify>,
    /// Answers the link of this channel type only when notified.
    delay_link: Option<(u8, Arc<Notify>)>,
    /// Display: replay only this many messages of the recording.
    display_upto: Option<usize>,
}

#[derive(Default)]
struct Fake {
    script: Script,
    /// Client messages as received: (channel type, message type, body).
    got: Mutex<Vec<(u8, u16, Vec<u8>)>>,
}

impl Fake {
    fn got(&self, ch: u8, ty: u16) -> Vec<Vec<u8>> {
        let g = self.got.lock().unwrap();
        g.iter()
            .filter(|m| m.0 == ch && m.1 == ty)
            .map(|m| m.2.clone())
            .collect()
    }
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// `(type, body)` of every fixture message of a channel, in recording order.
fn fixture(channel: &str) -> Vec<(u16, Vec<u8>)> {
    let dir = FsPath::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rec-linux")
        .join(channel);
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
        .iter()
        .map(|n| {
            let ty = n
                .trim_end_matches(".bin")
                .split_once('-')
                .unwrap()
                .1
                .parse()
                .unwrap();
            (ty, std::fs::read(dir.join(n)).unwrap())
        })
        .collect()
}

/// Server side of the link; refuses it when the script says so. Returns the channel type.
async fn accept_link<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, fake: &Fake) -> Option<u8> {
    let mut hdr = [0u8; 16];
    s.read_exact(&mut hdr).await.ok()?;
    let mut mess = vec![0u8; u32::from_le_bytes(hdr[12..].try_into().unwrap()) as usize];
    s.read_exact(&mut mess).await.ok()?;
    let ty = mess[4];
    if let Some((t, n)) = &fake.script.delay_link
        && *t == ty
    {
        n.notified().await;
    }
    if fake.script.refuse.contains(&ty) {
        let mut out = b"REDQ".to_vec();
        out.extend(u32s(&[2, 2, 4, LINK_ERR_ERROR]));
        s.write_all(&out).await.ok()?;
        return None;
    }
    let mut body = 0u32.to_le_bytes().to_vec();
    body.extend_from_slice(PUB_DER);
    let display = ty == SPICE_CHANNEL_DISPLAY;
    body.extend(u32s(&[
        1,
        display as u32,
        178,
        1 << SPICE_COMMON_CAP_MINI_HEADER,
    ]));
    if display {
        body.extend(u32s(&[1 << SPICE_DISPLAY_CAP_PREF_COMPRESSION]));
    }
    let mut out = b"REDQ".to_vec();
    out.extend(u32s(&[2, 2, body.len() as u32]));
    out.extend(body);
    s.write_all(&out).await.ok()?;
    let mut ticket = [0u8; SPICE_TICKET_BYTES];
    s.read_exact(&mut ticket).await.ok()?;
    s.write_all(&0u32.to_le_bytes()).await.ok()?;
    Some(ty)
}

/// One SPICE channel: link, then replay its fixture while recording what the client sends.
async fn serve_spice(mut s: DuplexStream, fake: Arc<Fake>) {
    let Some(ch) = accept_link(&mut s, &fake).await else {
        return;
    };
    let (mut rd, mut wr) = tokio::io::split(s);
    let f = fake.clone();
    let reader = tokio::spawn(async move {
        while let Ok((ty, body)) = read_msg(&mut rd).await {
            f.got.lock().unwrap().push((ch, ty, body));
        }
    });
    let mut msgs = match ch {
        SPICE_CHANNEL_MAIN => fixture("main"),
        SPICE_CHANNEL_DISPLAY => {
            let mut m = fixture("display");
            m.truncate(fake.script.display_upto.unwrap_or(usize::MAX));
            m
        }
        SPICE_CHANNEL_CURSOR => fixture("cursor"),
        SPICE_CHANNEL_PLAYBACK => fixture("playback"),
        _ => vec![],
    };
    if ch == SPICE_CHANNEL_DISPLAY && fake.script.garbage_display {
        let garbage = [
            (SPICE_MSG_DISPLAY_DRAW_COPY, vec![1, 2, 3]),
            (SURFACE_CREATE, vec![0; 3]),
            (SPICE_MSG_PING, vec![0; 4]),
        ];
        msgs.splice(0..0, garbage);
    }
    let mut hold = fake
        .script
        .hold_agent
        .clone()
        .filter(|_| ch == SPICE_CHANNEL_MAIN);
    for (ty, body) in msgs {
        if ty == SPICE_MSG_MAIN_AGENT_DATA
            && let Some(n) = hold.take()
        {
            n.notified().await;
        }
        if write_msg(&mut wr, ty, &body).await.is_err() {
            break;
        }
        sleep(PACE).await;
    }
    // stay open until the client goes away
    let _ = reader.await;
}

async fn console_post() -> impl IntoResponse {
    (
        axum::http::StatusCode::ACCEPTED,
        r#"{"type":"async","metadata":{"id":"op1","metadata":{"fds":{"0":"data","control":"ctl"}}}}"#,
    )
}

/// Bridges a data websocket to a byte stream served by `serve_spice`.
async fn op_ws(
    State(fake): State<Arc<Fake>>,
    RawQuery(q): RawQuery,
    Path(_id): Path<String>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let secret = q.unwrap();
    ws.on_upgrade(move |mut ws: WebSocket| async move {
        if secret == "secret=ctl" {
            tokio::select! {
                _ = async { while ws.recv().await.is_some() {} } => {}
                _ = fake.script.hangup.notified() => {}
            }
            return;
        }
        let (mine, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(serve_spice(theirs, fake));
        let (mut rd, mut wr) = tokio::io::split(mine);
        let mut buf = vec![0u8; 1 << 16];
        loop {
            tokio::select! {
                m = ws.recv() => match m {
                    Some(Ok(Message::Binary(b))) => {
                        if wr.write_all(&b).await.is_err() { break }
                    }
                    Some(Ok(_)) => {}
                    _ => break,
                },
                n = rd.read(&mut buf) => match n {
                    Ok(n) if n > 0 => {
                        if ws.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() { break }
                    }
                    _ => break,
                },
            }
        }
    })
}

struct Server {
    fake: Arc<Fake>,
    remote: RemoteConfig,
}

fn start(script: Script) -> Server {
    let fake = Arc::new(Fake {
        script,
        ..Fake::default()
    });
    let router = Router::new()
        .route("/1.0/instances/{name}/console", post(console_post))
        .route("/1.0/operations/{id}/websocket", get(op_ws))
        .with_state(fake.clone());
    let (url, server_cert) = serve_tls(router);
    let client = Cert::new();
    Server {
        fake,
        remote: RemoteConfig {
            url,
            cert_pem: client.cert_pem,
            key_pem: client.key_pem,
            pinned_sha256: Some(server_cert.fp()),
        },
    }
}

/// Records every delegate call.
#[derive(Default)]
struct Rec {
    frames: Mutex<Vec<(u32, u32, u32, usize)>>,
    cursors: Mutex<u32>,
    audio: Mutex<Vec<AudioEvent>>,
    agent: Mutex<Vec<bool>>,
    channels: Mutex<Vec<ChannelState>>,
    closed: Mutex<Vec<Option<String>>>,
}

impl SessionDelegate for Rec {
    fn on_frame(&self, width: u32, height: u32, stride: u32, bgra: Vec<u8>) {
        self.frames
            .lock()
            .unwrap()
            .push((width, height, stride, bgra.len()));
    }
    fn on_cursor(&self, _w: u32, _h: u32, _x: u32, _y: u32, _bgra: Vec<u8>, _visible: bool) {
        *self.cursors.lock().unwrap() += 1;
    }
    fn on_clipboard_text(&self, _text: String) {}
    fn on_audio(&self, event: AudioEvent) {
        self.audio.lock().unwrap().push(event);
    }
    fn on_agent(&self, connected: bool) {
        self.agent.lock().unwrap().push(connected);
    }
    fn on_channels(&self, channels: ChannelState) {
        self.channels.lock().unwrap().push(channels);
    }
    fn on_closed(&self, error: Option<String>) {
        self.closed.lock().unwrap().push(error);
    }
}

impl Rec {
    fn frames(&self) -> usize {
        self.frames.lock().unwrap().len()
    }
    fn closed(&self) -> Vec<Option<String>> {
        self.closed.lock().unwrap().clone()
    }
    fn last_channels(&self) -> Option<ChannelState> {
        self.channels.lock().unwrap().last().cloned()
    }
}

/// Polls `f` every 10 ms for up to `secs`.
async fn until(secs: u64, f: impl Fn() -> bool) -> bool {
    for _ in 0..secs * 100 {
        if f() {
            return true;
        }
        sleep(Duration::from_millis(10)).await;
    }
    f()
}

async fn connect(s: &Server, rec: &Arc<Rec>) -> Arc<Session> {
    Session::connect(
        s.remote.clone(),
        "default".into(),
        "vm".into(),
        false,
        SessionOptions {
            option_as_altgr: true,
        },
        rec.clone(),
    )
    .await
    .unwrap()
}

/// Sizes of every SURFACE_CREATE in the display fixture.
fn surface_sizes() -> Vec<(u32, u32)> {
    fixture("display")
        .iter()
        .filter(|m| m.0 == SURFACE_CREATE)
        .map(|(_, b)| {
            let w = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
            (w(4), w(8))
        })
        .collect()
}

#[tokio::test]
async fn session_replays_fixture() {
    let s = start(Script::default());
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;

    assert!(until(5, || rec.frames() > 0).await, "no frame");
    let sizes = surface_sizes();
    for &(w, h, stride, len) in rec.frames.lock().unwrap().iter() {
        assert!(sizes.contains(&(w, h)), "frame {w}x{h} not in {sizes:?}");
        assert_eq!((stride, len), (w * 4, (w * h * 4) as usize));
    }
    assert!(until(5, || rec.agent.lock().unwrap().contains(&true)).await);
    assert!(
        until(5, || rec
            .audio
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, AudioEvent::Start { .. })))
        .await
    );
    assert!(until(5, || *rec.cursors.lock().unwrap() > 0).await);
    assert_eq!(
        rec.last_channels(),
        Some(ChannelState {
            display: true,
            inputs: true,
            cursor: true,
            playback: true
        })
    );
    assert!(rec.closed().is_empty());

    session.close();
    assert!(until(5, || !rec.closed().is_empty()).await, "no on_closed");
    assert_eq!(rec.closed(), vec![None]);
    // nothing after on_closed
    let n = rec.frames();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(rec.frames(), n);
    assert_eq!(rec.closed().len(), 1);
}

#[tokio::test]
async fn background_session_emits_no_frames() {
    let s = start(Script::default());
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;
    session.set_visible(false);

    sleep(Duration::from_millis(600)).await;
    assert_eq!(rec.frames(), 0);
    assert!(
        !rec.audio
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, AudioEvent::Data { .. }))
    );
    // the display did play: showing the session again brings the picture at once
    session.set_visible(true);
    assert!(
        until(2, || rec.frames() > 0).await,
        "no frame after set_visible(true)"
    );
    session.close();
}

#[tokio::test]
async fn malformed_display_message_keeps_session() {
    let s = start(Script {
        garbage_display: true,
        ..Script::default()
    });
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;
    assert!(
        until(5, || rec.frames() > 0).await,
        "no frame after garbage"
    );
    assert!(rec.closed().is_empty());
    assert!(rec.last_channels().is_some_and(|c| c.display));
    session.close();
}

#[tokio::test]
async fn missing_playback_channel_keeps_session() {
    let s = start(Script {
        refuse: vec![SPICE_CHANNEL_PLAYBACK],
        ..Script::default()
    });
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;
    assert!(until(5, || rec.frames() > 0).await);
    assert_eq!(
        rec.last_channels(),
        Some(ChannelState {
            display: true,
            inputs: true,
            cursor: true,
            playback: false
        })
    );
    // reported once, after linking: no "no audio" flicker while channels come up
    assert_eq!(rec.channels.lock().unwrap().len(), 1);
    assert!(rec.closed().is_empty());
    session.close();
    assert!(until(5, || rec.closed() == vec![None]).await);
}

/// `(width, height)` of every MONITORS_CONFIG the client sent in AGENT_DATA.
fn monitor_configs(fake: &Fake) -> Vec<(u32, u32)> {
    fake.got(SPICE_CHANNEL_MAIN, SPICE_MSGC_MAIN_AGENT_DATA)
        .iter()
        .filter(|b| {
            b.len() >= 20 + 28
                && u32::from_le_bytes(b[4..8].try_into().unwrap()) == VD_AGENT_MONITORS_CONFIG
        })
        .map(|b| {
            let w = |at: usize| u32::from_le_bytes(b[20 + at..24 + at].try_into().unwrap());
            (w(12), w(8))
        })
        .collect()
}

#[tokio::test]
async fn request_resize_before_agent_ready_is_sent_when_ready() {
    let hold = Arc::new(Notify::new());
    let s = start(Script {
        hold_agent: Some(hold.clone()),
        ..Script::default()
    });
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;
    session.request_resize(1440, 900);
    sleep(Duration::from_millis(300)).await;
    assert!(monitor_configs(&s.fake).is_empty());
    assert!(!rec.agent.lock().unwrap().contains(&true));

    hold.notify_one();
    assert!(until(5, || rec.agent.lock().unwrap().contains(&true)).await);
    assert!(
        until(5, || monitor_configs(&s.fake) == [(1440, 900)]).await,
        "{:?}",
        monitor_configs(&s.fake)
    );
    session.close();
}

#[tokio::test]
async fn keys_and_release_all() {
    let s = start(Script::default());
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;
    assert!(until(5, || rec.last_channels().is_some_and(|c| c.inputs)).await);
    session.key(0x00, true); // a
    session.key(0x00, false);
    session.key(0x3A, true); // Option -> AltGr
    session.key(0x38, true); // Shift
    session.release_all_keys();
    session.sync_modifiers(true);
    let want_down: Vec<Vec<u8>> = [0x1Eu32, 0x38E0, 0x2A]
        .iter()
        .map(|c| c.to_le_bytes().to_vec())
        .collect();
    assert!(
        until(5, || s
            .fake
            .got(SPICE_CHANNEL_INPUTS, SPICE_MSGC_INPUTS_KEY_DOWN)
            == want_down)
        .await
    );
    let ups = s.fake.got(SPICE_CHANNEL_INPUTS, SPICE_MSGC_INPUTS_KEY_UP);
    let mut up_codes: Vec<u32> = ups
        .iter()
        .map(|b| u32::from_le_bytes(b[..4].try_into().unwrap()))
        .collect();
    assert_eq!(up_codes.remove(0), 0x9E);
    up_codes.sort();
    assert_eq!(up_codes, [0xAA, 0xB8E0]);
    assert!(
        until(5, || s
            .fake
            .got(SPICE_CHANNEL_INPUTS, SPICE_MSGC_INPUTS_KEY_MODIFIERS)
            .len()
            == 1)
        .await
    );
    session.close();
}

#[tokio::test]
async fn control_websocket_close_ends_session() {
    let s = start(Script::default());
    let rec = Arc::new(Rec::default());
    let _session = connect(&s, &rec).await;
    assert!(until(5, || rec.frames() > 0).await);
    s.fake.script.hangup.notify_one();
    assert!(until(5, || !rec.closed().is_empty()).await, "no on_closed");
    let closed = rec.closed();
    assert_eq!(closed.len(), 1);
    assert!(closed[0].is_some(), "{closed:?}");
}

#[tokio::test]
async fn unpinned_remote_is_refused() {
    let mut s = start(Script::default());
    s.remote.pinned_sha256 = None;
    let rec = Arc::new(Rec::default());
    let r = Session::connect(
        s.remote.clone(),
        "default".into(),
        "vm".into(),
        false,
        SessionOptions {
            option_as_altgr: true,
        },
        rec.clone(),
    )
    .await;
    assert!(
        matches!(r, Err(CoreError::NotPinned { .. })),
        "{:?}",
        r.err()
    );
}

#[tokio::test]
async fn delegate_released_after_close() {
    let s = start(Script::default());
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;
    assert!(until(5, || rec.frames() > 0).await);
    session.close();
    assert!(until(5, || rec.closed() == vec![None]).await);
    // the app's delegate typically holds the Session: neither may keep the other alive
    assert!(
        until(5, || Arc::strong_count(&rec) == 1).await,
        "delegate still held: {}",
        Arc::strong_count(&rec)
    );
    drop(session);
}

#[tokio::test]
async fn input_before_inputs_link_is_dropped() {
    let link = Arc::new(Notify::new());
    let s = start(Script {
        delay_link: Some((SPICE_CHANNEL_INPUTS, link.clone())),
        ..Script::default()
    });
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;
    sleep(Duration::from_millis(200)).await;
    // stale input must not replay once the channel is up
    session.key(0x00, true);
    session.key(0x00, false);
    for x in 0..1000 {
        session.mouse_move(x, x);
    }
    session.sync_modifiers(true);
    link.notify_one();
    assert!(until(5, || rec.last_channels().is_some_and(|c| c.inputs)).await);
    session.key(0x0B, true); // b
    let b = vec![0x30u32.to_le_bytes().to_vec()];
    assert!(
        until(5, || s
            .fake
            .got(SPICE_CHANNEL_INPUTS, SPICE_MSGC_INPUTS_KEY_DOWN)
            == b)
        .await
    );
    assert!(
        s.fake
            .got(SPICE_CHANNEL_INPUTS, SPICE_MSGC_INPUTS_MOUSE_POSITION)
            .is_empty()
    );
    // the focus-time lock state is kept for the link
    assert_eq!(
        s.fake
            .got(SPICE_CHANNEL_INPUTS, SPICE_MSGC_INPUTS_KEY_MODIFIERS)
            .len(),
        1
    );
    session.close();
}

#[tokio::test]
async fn clipboard_before_agent_ready_is_sent_when_ready() {
    let hold = Arc::new(Notify::new());
    let s = start(Script {
        hold_agent: Some(hold.clone()),
        ..Script::default()
    });
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;
    let grabs = || {
        s.fake
            .got(SPICE_CHANNEL_MAIN, SPICE_MSGC_MAIN_AGENT_DATA)
            .iter()
            .filter(|b| {
                b.len() >= 8
                    && u32::from_le_bytes(b[4..8].try_into().unwrap()) == VD_AGENT_CLIPBOARD_GRAB
            })
            .count()
    };
    session.set_clipboard_text("old".into());
    session.set_clipboard_text("new".into());
    sleep(Duration::from_millis(300)).await;
    assert_eq!(grabs(), 0);
    hold.notify_one();
    // latest wins: one GRAB
    assert!(until(5, || grabs() == 1).await, "{}", grabs());
    sleep(Duration::from_millis(100)).await;
    assert_eq!(grabs(), 1);
    session.close();
}

#[tokio::test]
async fn surface_create_alone_brings_a_frame() {
    // SET_ACK, INVAL_ALL_PALETTES, SURFACE_CREATE: a new primary surface and no draw
    let s = start(Script {
        display_upto: Some(3),
        ..Script::default()
    });
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;
    assert!(
        until(5, || rec.frames() > 0).await,
        "no frame for the new surface"
    );
    let (w, h, _, _) = rec.frames.lock().unwrap()[0];
    assert_eq!((w, h), surface_sizes()[0]);
    session.close();
}

#[test]
fn remote_config_debug_hides_pem() {
    let c = RemoteConfig {
        url: "https://h:8443".into(),
        cert_pem: "-----BEGIN CERTIFICATE-----secret-cert".into(),
        key_pem: "-----BEGIN PRIVATE KEY-----secret-key".into(),
        pinned_sha256: None,
    };
    let d = format!("{c:?}");
    assert!(d.contains("https://h:8443"), "{d}");
    assert!(!d.contains("secret") && !d.contains("BEGIN"), "{d}");
}

#[tokio::test]
async fn release_survives_a_flooded_input_queue() {
    let s = start(Script::default());
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;
    assert!(until(5, || rec.last_channels().is_some_and(|c| c.inputs)).await);
    session.key(0x00, true);
    for i in 0..5000 {
        session.scroll(1);
        session.mouse_move(i, i);
    }
    session.key(0x00, false);
    let up = vec![0x9Eu32.to_le_bytes().to_vec()];
    assert!(
        until(5, || s
            .fake
            .got(SPICE_CHANNEL_INPUTS, SPICE_MSGC_INPUTS_KEY_UP)
            == up)
        .await,
        "key up lost: {:?}",
        s.fake.got(SPICE_CHANNEL_INPUTS, SPICE_MSGC_INPUTS_KEY_UP)
    );
    session.close();
}

#[tokio::test]
async fn click_lands_where_the_pointer_was() {
    let s = start(Script::default());
    let rec = Arc::new(Rec::default());
    let session = connect(&s, &rec).await;
    assert!(until(5, || rec.last_channels().is_some_and(|c| c.inputs)).await);
    session.mouse_move(5, 5);
    session.mouse_button(1, true);
    session.mouse_move(9, 9);
    session.mouse_button(1, false);
    let order = || {
        s.fake
            .got
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.0 == SPICE_CHANNEL_INPUTS && m.1 != SPICE_MSGC_INPUTS_KEY_MODIFIERS)
            .map(|m| (m.1, m.2.first().copied().unwrap_or(0)))
            .collect::<Vec<_>>()
    };
    let want = vec![
        (SPICE_MSGC_INPUTS_MOUSE_POSITION, 5),
        (SPICE_MSGC_INPUTS_MOUSE_PRESS, 1),
        (SPICE_MSGC_INPUTS_MOUSE_POSITION, 9),
        (SPICE_MSGC_INPUTS_MOUSE_RELEASE, 1),
    ];
    assert!(until(5, || order() == want).await, "{:?}", order());
    session.close();
}
