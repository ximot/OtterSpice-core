//! Live guest agent check (development tool), for a disposable Incus VM with a desktop and
//! spice-vdagent, e.g. ai2:otterspice-test:
//!   cargo run --example agent -- <url> <client.crt> <client.key> <vm> [force]
//! Opens main and display, waits for the agent, then
//!   (a) sets our clipboard and has the guest paste it (`xclip -o`),
//!   (b) sets the guest clipboard (`xclip -i`) and waits for it as `ClipboardText`,
//!   (c) resizes the guest to 1440x900 and back to 1280x800, reading `xrandr`.
//! The guest side runs through `incus exec <INCUS_REMOTE or ai2>:<vm>` as user `ubuntu` on
//! DISPLAY=:0 (GDM's Xorg authority). Exits non-zero when a check fails.
use std::{
    error::Error,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use otterspice_core::{
    agent::{Agent, AgentError, AgentEvent},
    channels::{
        common::{self, AckState, Outgoing},
        display::{ImageCaches, display_start, handle_display},
        main::{MainState, handle_main},
    },
    incus::{IncusRemote, Vm, open_console, probe_fingerprint},
    proto::{consts::*, link, read_msg, write_msg},
    surface::Surface,
};
use std::collections::HashMap;
use tokio::{
    io::{empty, join, sink, split},
    sync::{mpsc, oneshot},
    time::{sleep, timeout},
};

type Res<T> = Result<T, Box<dyn Error + Send + Sync>>;

const DISPLAY_CAPS: [u32; 1] = [(1 << SPICE_DISPLAY_CAP_SIZED_STREAM)
    | (1 << SPICE_DISPLAY_CAP_MONITORS_CONFIG)
    | (1 << SPICE_DISPLAY_CAP_PREF_COMPRESSION)];

/// Reads the main channel into the shared state (agent events go to `events`) and writes what
/// `out_rx` carries: the replies of `handle_main` and whatever `main` queues through the agent.
async fn main_channel(
    s: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    st: Arc<Mutex<MainState>>,
    out_tx: mpsc::UnboundedSender<Outgoing>,
    mut out_rx: mpsc::UnboundedReceiver<Outgoing>,
    events: mpsc::UnboundedSender<AgentEvent>,
    list: oneshot::Sender<MainState>,
) -> Res<()> {
    let (rd, wr) = split(s);
    let mut rd = join(rd, sink());
    let mut wr = join(empty(), wr);
    let reader = tokio::spawn(async move {
        let (mut ack, mut list) = (AckState::default(), Some(list));
        loop {
            let (t, body) = read_msg(&mut rd).await?;
            let (out, evs) = {
                let mut st = st.lock().unwrap();
                let mut out = common::handle((t, &body), &mut ack)?;
                out.extend(handle_main((t, &body), &mut st)?);
                if t == SPICE_MSG_MAIN_CHANNELS_LIST
                    && let Some(l) = list.take()
                {
                    let _ = l.send(st.clone());
                }
                (out, st.agent.take_events())
            };
            out.into_iter().for_each(|m| drop(out_tx.send(m)));
            evs.into_iter().for_each(|e| drop(events.send(e)));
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

async fn display_channel(
    mut s: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    caps: Vec<u32>,
) -> Res<()> {
    for m in display_start(&caps) {
        write_msg(&mut s, m.ty, &m.body).await?;
    }
    let mut ack = AckState::default();
    let mut surfaces: HashMap<u32, Surface> = HashMap::new();
    let mut caches = ImageCaches::default();
    loop {
        let (t, body) = read_msg(&mut s).await?;
        let mut out = common::handle((t, &body), &mut ack)?;
        out.extend(handle_display((t, &body), &mut surfaces, &mut caches)?);
        for m in out {
            write_msg(&mut s, m.ty, &m.body).await?;
        }
    }
}

/// Runs `cmd` in the guest as `ubuntu` on the desktop's X display.
async fn guest(remote: &str, vm: &str, cmd: &str) -> Res<String> {
    let target = format!("{remote}:{vm}");
    let script = format!("export DISPLAY=:0 XAUTHORITY=/run/user/1000/gdm/Xauthority; {cmd}");
    let out = tokio::task::spawn_blocking(move || {
        Command::new("incus")
            .args(["exec", &target, "--", "su", "ubuntu", "-c", &script])
            .output()
    })
    .await??;
    if !out.status.success() {
        return Err(format!(
            "guest command failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn next_event(
    rx: &mut mpsc::UnboundedReceiver<AgentEvent>,
    want: impl Fn(&AgentEvent) -> bool,
) -> Res<AgentEvent> {
    timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Some(e) if want(&e) => return Ok(e),
                Some(e) => println!("  (event {e:?})"),
                None => return Err("main channel ended".into()),
            }
        }
    })
    .await
    .map_err(|_| "timed out waiting for an agent event")?
}

#[tokio::main]
async fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [url, crt, key, vm, rest @ ..] = &args[..] else {
        return Err("usage: agent <url> <crt> <key> <vm> [force]".into());
    };
    let incus_remote = std::env::var("INCUS_REMOTE").unwrap_or_else(|_| "ai2".into());
    let remote = IncusRemote {
        pinned_sha256: Some(probe_fingerprint(url).await?),
        url: url.clone(),
        client_cert_pem: std::fs::read_to_string(crt)?,
        client_key_pem: std::fs::read_to_string(key)?,
    };
    let vm_info = Vm {
        name: vm.clone(),
        project: "default".into(),
        status: "Running".into(),
        location: String::new(),
    };
    let force = rest.first().is_some_and(|a| a == "force");
    // The operation must outlive every channel: dropping it ends the session.
    let op = open_console(&remote, &vm_info, force).await?;

    let mut ms = op.connect_channel().await?;
    let main_caps =
        [(1 << SPICE_MAIN_CAP_NAME_AND_UUID) | (1 << SPICE_MAIN_CAP_AGENT_CONNECTED_TOKENS)];
    link(&mut ms, 0, SPICE_CHANNEL_MAIN, 0, &main_caps).await?;
    let st = Arc::new(Mutex::new(MainState::default()));
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let (list_tx, list_rx) = oneshot::channel();
    let main_task = tokio::spawn(main_channel(
        ms,
        st.clone(),
        out_tx.clone(),
        out_rx,
        ev_tx,
        list_tx,
    ));
    let session = list_rx.await?;

    let mut tasks = vec![main_task];
    if let Some(&(ty, id)) = session
        .channels
        .iter()
        .find(|c| c.0 == SPICE_CHANNEL_DISPLAY)
    {
        let mut s = op.connect_channel().await?;
        let lr = link(&mut s, session.session_id, ty, id, &DISPLAY_CAPS).await?;
        println!("linked display {id}");
        tasks.push(tokio::spawn(display_channel(s, lr.server_channel_caps)));
    }

    // Queues something through the agent and writes what the token grant allows.
    let act = |f: &mut dyn FnMut(&mut Agent) -> Result<(), AgentError>| -> Res<()> {
        let mut g = st.lock().unwrap();
        f(&mut g.agent)?;
        g.agent
            .flush()
            .into_iter()
            .try_for_each(|m| out_tx.send(m))?;
        Ok(())
    };

    // The guest announces its capabilities a moment after AGENT_START.
    let mut waited = 0;
    while st
        .lock()
        .unwrap()
        .agent
        .set_monitor_size(1280, 800)
        .is_err()
    {
        waited += 1;
        if waited > 100 {
            return Err("the guest agent never announced monitors config".into());
        }
        sleep(Duration::from_millis(100)).await;
    }
    println!("agent ready (tokens {})", st.lock().unwrap().agent.tokens());
    // that probe queued a real 1280x800 config (the guest is at 1280x800 anyway); send it
    act(&mut |_| Ok(()))?;
    sleep(Duration::from_secs(1)).await;
    let mut failed = false;
    let mut check = |name: &str, ok: bool, detail: String| {
        println!("{name}: {} {detail}", if ok { "OK" } else { "FAIL" });
        failed |= !ok;
    };

    // (a) our clipboard, pasted in the guest
    let ours = "zażółć gęślą jaźń 🦦";
    act(&mut |a| a.set_clipboard_text(ours.into()))?;
    sleep(Duration::from_millis(500)).await;
    let pasted = guest(&incus_remote, vm, "xclip -o -selection clipboard").await?;
    check("(a) mac -> guest", pasted == ours, format!("{pasted:?}"));

    // (b) the guest's clipboard, read by us
    let theirs = "Mac ← gość ść";
    guest(
        &incus_remote,
        vm,
        &format!("printf %s '{theirs}' | xclip -selection clipboard -i >/dev/null 2>&1"),
    )
    .await?;
    next_event(&mut ev_rx, |e| *e == AgentEvent::ClipboardOffered).await?;
    act(&mut |a| a.request_clipboard())?;
    let got = next_event(&mut ev_rx, |e| matches!(e, AgentEvent::ClipboardText(_))).await?;
    check(
        "(b) guest -> mac",
        got == AgentEvent::ClipboardText(theirs.into()),
        format!("{got:?}"),
    );

    // (c) monitors config
    for (w, h) in [(1440, 900), (1280, 800)] {
        act(&mut |a| a.set_monitor_size(w, h))?;
        sleep(Duration::from_secs(3)).await;
        let xr = guest(&incus_remote, vm, "xrandr | head -2").await?;
        check(
            &format!("(c) {w}x{h}"),
            xr.contains(&format!("current {w} x {h}")),
            xr.replace('\n', " | "),
        );
    }

    for t in &tasks {
        if t.is_finished() {
            println!("a channel task ended early");
        }
    }
    drop(op);
    if failed {
        std::process::exit(1);
    }
    Ok(())
}
