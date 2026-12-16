//! Live input check (development tool):
//!   cargo run --example type -- <url> <client.crt> <client.key> <vm> [force]
//! Opens main, display, cursor and inputs channels, waits for the display, then sends AltGr+A,
//! "abc" and Return, moves the mouse to (100,100) and clicks the left button. Look in the guest
//! for the result. Without the `force` argument a console somebody else holds is not taken over.
use std::{
    collections::HashMap,
    error::Error,
    sync::{Arc, Mutex},
    time::Duration,
};

use otterspice_core::{
    channels::{
        common::{self, AckState, Outgoing},
        cursor::{CursorState, handle_cursor},
        display::{ImageCaches, display_start, handle_display},
        inputs::{InputsState, MouseButton, handle_inputs, key_down, key_up},
        main::{MainState, handle_main},
    },
    incus::{IncusRemote, Vm, open_console, probe_fingerprint},
    keymap::{KeymapOptions, mac_keycode_to_scancode_with},
    proto::{consts::*, link, read_msg, write_msg},
    surface::Surface,
};
use tokio::{
    io::{empty, join, sink, split},
    sync::{mpsc, oneshot},
    time::sleep,
};

type Res<T> = Result<T, Box<dyn Error + Send + Sync>>;

const DISPLAY_CAPS: [u32; 1] = [(1 << SPICE_DISPLAY_CAP_SIZED_STREAM)
    | (1 << SPICE_DISPLAY_CAP_MONITORS_CONFIG)
    | (1 << SPICE_DISPLAY_CAP_PREF_COMPRESSION)];

async fn main_channel(
    mut s: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    list: oneshot::Sender<MainState>,
) -> Res<()> {
    let (mut ack, mut st, mut list) = (AckState::default(), MainState::default(), Some(list));
    loop {
        let (t, body) = read_msg(&mut s).await?;
        let mut out = common::handle((t, &body), &mut ack)?;
        out.extend(handle_main((t, &body), &mut st)?);
        if t == SPICE_MSG_MAIN_CHANNELS_LIST
            && let Some(l) = list.take()
        {
            let _ = l.send(st.clone());
        }
        for m in out {
            write_msg(&mut s, m.ty, &m.body).await?;
        }
    }
}

async fn display_channel(
    mut s: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    caps: Vec<u32>,
    ready: oneshot::Sender<()>,
) -> Res<()> {
    for m in display_start(&caps) {
        write_msg(&mut s, m.ty, &m.body).await?;
    }
    let (mut ack, mut ready) = (AckState::default(), Some(ready));
    let mut surfaces: HashMap<u32, Surface> = HashMap::new();
    let mut caches = ImageCaches::default();
    loop {
        let (t, body) = read_msg(&mut s).await?;
        let mut out = common::handle((t, &body), &mut ack)?;
        out.extend(handle_display((t, &body), &mut surfaces, &mut caches)?);
        if t == SPICE_MSG_DISPLAY_DRAW_COPY
            && let Some(r) = ready.take()
        {
            let _ = r.send(());
        }
        for m in out {
            write_msg(&mut s, m.ty, &m.body).await?;
        }
    }
}

async fn cursor_channel(
    mut s: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    state: Arc<Mutex<CursorState>>,
) -> Res<()> {
    let mut ack = AckState::default();
    loop {
        let (t, body) = read_msg(&mut s).await?;
        let out = common::handle((t, &body), &mut ack)?;
        handle_cursor((t, &body), &mut state.lock().unwrap())?;
        for m in out {
            write_msg(&mut s, m.ty, &m.body).await?;
        }
    }
}

/// Reads the inputs channel (ACKs, MOUSE_MOTION_ACK) and writes whatever is queued; the script
/// in `main` queues its messages in the same `out` channel.
async fn inputs_channel(
    s: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    st: Arc<Mutex<InputsState>>,
    out_tx: mpsc::UnboundedSender<Outgoing>,
    mut out_rx: mpsc::UnboundedReceiver<Outgoing>,
) -> Res<()> {
    let (rd, wr) = split(s);
    let mut rd = join(rd, sink());
    let mut wr = join(empty(), wr);
    let reader = tokio::spawn(async move {
        let mut ack = AckState::default();
        loop {
            let (t, body) = read_msg(&mut rd).await?;
            let mut out = common::handle((t, &body), &mut ack)?;
            out.extend(handle_inputs((t, &body), &mut st.lock().unwrap())?);
            for m in out {
                let _ = out_tx.send(m);
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), otterspice_core::proto::SpiceError>(())
    });
    while let Some(m) = out_rx.recv().await {
        write_msg(&mut wr, m.ty, &m.body).await?;
    }
    reader.abort();
    Ok(())
}

#[tokio::main]
async fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [url, crt, key, vm, rest @ ..] = &args[..] else {
        return Err("usage: type <url> <crt> <key> <vm> [force]".into());
    };
    let remote = IncusRemote {
        pinned_sha256: Some(probe_fingerprint(url).await?),
        url: url.clone(),
        client_cert_pem: std::fs::read_to_string(crt)?,
        client_key_pem: std::fs::read_to_string(key)?,
    };
    let vm = Vm {
        name: vm.clone(),
        project: "default".into(),
        status: "Running".into(),
        location: String::new(),
    };
    let force = rest.first().is_some_and(|a| a == "force");
    // The operation must outlive every channel: dropping it ends the session.
    let op = open_console(&remote, &vm, force).await?;

    let mut ms = op.connect_channel().await?;
    let main_caps =
        [(1 << SPICE_MAIN_CAP_NAME_AND_UUID) | (1 << SPICE_MAIN_CAP_AGENT_CONNECTED_TOKENS)];
    link(&mut ms, 0, SPICE_CHANNEL_MAIN, 0, &main_caps).await?;
    let (list_tx, list_rx) = oneshot::channel();
    let main_task = tokio::spawn(main_channel(ms, list_tx));
    let session = list_rx.await?;

    let (ready_tx, ready_rx) = oneshot::channel();
    let cursor = Arc::new(Mutex::new(CursorState::default()));
    let inputs = Arc::new(Mutex::new(InputsState::default()));
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let mut tasks = vec![main_task];
    let mut ready_tx = Some(ready_tx);
    let mut out_rx = Some(out_rx);
    for &(ty, id) in &session.channels {
        let caps: &[u32] = if ty == SPICE_CHANNEL_DISPLAY {
            &DISPLAY_CAPS
        } else {
            &[]
        };
        if ![
            SPICE_CHANNEL_DISPLAY,
            SPICE_CHANNEL_CURSOR,
            SPICE_CHANNEL_INPUTS,
        ]
        .contains(&ty)
        {
            continue;
        }
        let mut s = op.connect_channel().await?;
        let lr = link(&mut s, session.session_id, ty, id, caps).await?;
        println!("linked channel {ty}/{id}");
        match ty {
            SPICE_CHANNEL_DISPLAY => {
                if let Some(r) = ready_tx.take() {
                    tasks.push(tokio::spawn(display_channel(s, lr.server_channel_caps, r)));
                }
            }
            SPICE_CHANNEL_CURSOR => tasks.push(tokio::spawn(cursor_channel(s, cursor.clone()))),
            _ => {
                if let Some(rx) = out_rx.take() {
                    tasks.push(tokio::spawn(inputs_channel(
                        s,
                        inputs.clone(),
                        out_tx.clone(),
                        rx,
                    )));
                }
            }
        }
    }

    tokio::select! {
        r = ready_rx => r?,
        _ = sleep(Duration::from_secs(20)) => return Err("no display within 20 s".into()),
    }
    println!("display drawing; mouse mode {}", session.mouse_mode);
    sleep(Duration::from_secs(1)).await;

    let send = |msgs: Vec<Outgoing>| msgs.into_iter().for_each(|m| out_tx.send(m).unwrap());
    let key = |kc: u16| mac_keycode_to_scancode_with(kc, KeymapOptions::default()).unwrap();
    let tap = |kc: u16| {
        let sc = key(kc);
        out_tx.send(key_down(sc).unwrap()).unwrap();
        out_tx.send(key_up(sc).unwrap()).unwrap();
    };
    // Sync the host's lock state (Caps Lock off) as on focus.
    out_tx.send(inputs.lock().unwrap().key_modifiers(0).unwrap())?;
    // Left Option (AltGr by default) + A: [DOWN e038, DOWN 1e, UP 1e, UP e038]
    out_tx.send(key_down(key(0x3A)).unwrap())?;
    sleep(Duration::from_millis(50)).await;
    tap(0x00);
    sleep(Duration::from_millis(50)).await;
    out_tx.send(key_up(key(0x3A)).unwrap())?;
    sleep(Duration::from_millis(100)).await;
    for kc in [0x00u16, 0x0B, 0x08, 0x24] {
        // a, b, c, Return
        tap(kc);
        sleep(Duration::from_millis(50)).await;
    }
    let mouse = |msgs: Vec<Outgoing>| send(msgs);
    // MOUSE_XY=x,y overrides the target: the guest's tablet ignores a repeat of its last position.
    let (mx, my) = std::env::var("MOUSE_XY")
        .ok()
        .and_then(|v| {
            v.split_once(',')
                .map(|(x, y)| (x.parse().ok(), y.parse().ok()))
        })
        .and_then(|(x, y)| Some((x?, y?)))
        .unwrap_or((100, 100));
    mouse(inputs.lock().unwrap().mouse_position(mx, my, 0));
    sleep(Duration::from_millis(200)).await;
    mouse(inputs.lock().unwrap().mouse_press(MouseButton::Left));
    sleep(Duration::from_millis(50)).await;
    mouse(inputs.lock().unwrap().mouse_release(MouseButton::Left));
    sleep(Duration::from_secs(2)).await;

    let c = cursor.lock().unwrap();
    println!(
        "cursor: shape {:?} hot {:?} visible {} position {:?}",
        c.shape.as_ref().map(|s| (s.width, s.height)),
        c.hot,
        c.visible,
        c.position
    );
    println!(
        "inputs modifiers from server: {:#x}",
        inputs.lock().unwrap().modifiers
    );
    for t in &tasks {
        if t.is_finished() {
            println!("a channel task ended early");
        }
    }
    drop(op);
    Ok(())
}
