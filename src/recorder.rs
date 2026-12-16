//! Dev tool behind `examples/record.rs`: behaves like a minimal SPICE client for a few
//! seconds and stores every server message as `<out_dir>/<channel>/<nnnn>-<type>.bin`
//! (body only; the message type is in the name), to be used as test fixtures.

use std::{
    collections::BTreeMap,
    fmt::Display,
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    task::JoinSet,
    time::{Instant, timeout_at},
};

use crate::{
    channels::{
        common::{self, AckState, Outgoing},
        main::{MainState, handle_main},
    },
    proto::{SpiceError, consts::*, link, read_msg, write_msg},
};

/// Messages seen per channel: `type -> count`.
pub type Counts = BTreeMap<u16, u32>;

#[derive(Debug, Default)]
pub struct Report {
    /// Keyed by channel name (`main`, `display`, `cursor`, `playback`).
    pub channels: BTreeMap<String, Counts>,
    pub main: MainState,
    /// `SPICE_AUDIO_DATA_MODE_*` from `SPICE_MSG_PLAYBACK_MODE`, if one arrived.
    pub playback_mode: Option<u8>,
    /// `SpiceImageType` of the image in each DRAW_COPY: `type -> count`.
    pub draw_copy_image_types: BTreeMap<u8, u32>,
    /// Channels that ended with an error rather than at the deadline.
    pub errors: Vec<String>,
}

struct ChanOut {
    name: String,
    counts: Counts,
    playback_mode: Option<u8>,
    image_types: BTreeMap<u8, u32>,
    main: Option<MainState>,
    error: Option<String>,
}

/// Image type of a DRAW_COPY body: `SpiceMsgDisplayBase` (surface id, box, clip) then
/// `SpiceCopy`, whose first field is the offset of a `SpiceImage` (descriptor: id u64, type u8).
pub fn draw_copy_image_type(b: &[u8]) -> Option<u8> {
    let at = |o: usize| {
        b.get(o..o + 4)
            .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
    };
    // surface_id(4) + box(16), clip type(1) [+ num_rects(4) + rects]
    let mut p = 21;
    if *b.get(20)? == 1 {
        p = (at(21)? as usize).checked_mul(16)?.checked_add(p + 4)?;
    }
    b.get((at(p)? as usize).checked_add(8)?).copied()
}

/// Display caps the client plans to advertise (Task 4); other channels advertise none, in
/// particular no `SPICE_PLAYBACK_CAP_OPUS`, so playback stays RAW.
fn caps_for(ty: u8) -> &'static [u32] {
    const DISPLAY: [u32; 1] = [(1 << SPICE_DISPLAY_CAP_SIZED_STREAM)
        | (1 << SPICE_DISPLAY_CAP_MONITORS_CONFIG)
        | (1 << SPICE_DISPLAY_CAP_PREF_COMPRESSION)];
    if ty == SPICE_CHANNEL_DISPLAY {
        &DISPLAY
    } else {
        &[]
    }
}

fn display_init() -> Outgoing {
    // SpiceMsgcDisplayInit (packed): pixmap_cache_id u8, pixmap_cache_size i64 pixels,
    // glz_dictionary_id u8, glz_dictionary_window_size i32 pixels. spice-gtk sizes these in
    // bytes / 4; 64 MiB cache and 16 MiB window.
    let mut body = vec![1u8];
    body.extend(((64i64 << 20) / 4).to_le_bytes());
    body.push(1);
    body.extend(((16i32 << 20) / 4).to_le_bytes());
    Outgoing {
        ty: SPICE_MSGC_DISPLAY_INIT,
        body,
    }
}

fn channel_name(ty: u8, id: u8) -> Option<String> {
    let n = match ty {
        SPICE_CHANNEL_MAIN => "main",
        SPICE_CHANNEL_DISPLAY => "display",
        SPICE_CHANNEL_CURSOR => "cursor",
        SPICE_CHANNEL_PLAYBACK => "playback",
        _ => return None,
    };
    Some(if id == 0 {
        n.into()
    } else {
        format!("{n}{id}")
    })
}

/// Runs one channel until `deadline`, an error, or EOF. `main_state` is `Some` for the main
/// channel, which also hands back the channel list so the caller can open the rest.
async fn run_channel<S>(
    mut s: S,
    name: String,
    ty: u8,
    dir: PathBuf,
    deadline: Instant,
    mut main: Option<MainState>,
    mut channels_seen: Option<tokio::sync::mpsc::UnboundedSender<MainState>>,
) -> ChanOut
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut o = ChanOut {
        name,
        counts: Counts::new(),
        playback_mode: None,
        image_types: BTreeMap::new(),
        main: None,
        error: None,
    };
    let res: Result<(), Box<dyn std::error::Error + Send + Sync>> = async {
        std::fs::create_dir_all(&dir)?;
        let mut ack = AckState::default();
        if ty == SPICE_CHANNEL_DISPLAY {
            let m = display_init();
            write_msg(&mut s, m.ty, &m.body).await?;
        }
        let mut n = 0u32;
        // Cancelling read_msg at the deadline may cut a message in half; the channel ends anyway.
        while let Ok(msg) = timeout_at(deadline, read_msg(&mut s)).await {
            let (t, body) = msg?;
            std::fs::write(dir.join(format!("{n:04}-{t}.bin")), &body)?;
            n += 1;
            *o.counts.entry(t).or_default() += 1;
            let mut out = common::handle((t, &body), &mut ack)?;
            if let Some(st) = main.as_mut() {
                out.extend(handle_main((t, &body), st)?);
                if t == SPICE_MSG_MAIN_CHANNELS_LIST
                    && let Some(tx) = channels_seen.take()
                {
                    let _ = tx.send(st.clone());
                }
            }
            if ty == SPICE_CHANNEL_PLAYBACK && t == SPICE_MSG_PLAYBACK_MODE {
                o.playback_mode = body.get(4).copied();
            }
            if ty == SPICE_CHANNEL_DISPLAY
                && t == SPICE_MSG_DISPLAY_DRAW_COPY
                && let Some(it) = draw_copy_image_type(&body)
            {
                *o.image_types.entry(it).or_default() += 1;
            }
            for m in out {
                write_msg(&mut s, m.ty, &m.body).await?;
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = res {
        // EOF at the end of a recording is normal for a server that closes first.
        o.error = Some(e.to_string());
    }
    o.main = main;
    o
}

fn fail<E: Display>(what: &str) -> impl FnOnce(E) -> String {
    move |e| format!("{what}: {e}")
}

/// Records `secs` of a session. `connect` opens one new byte stream per call (one per SPICE
/// channel). Display, cursor and playback channels are opened once the server lists them.
pub async fn record<S, F, Fut, E>(connect: F, out_dir: &Path, secs: u64) -> Result<Report, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn() -> Fut,
    Fut: Future<Output = Result<S, E>>,
    E: Display,
{
    // Main: named caps the server needs to send tokens and name/uuid like a real client.
    let main_caps =
        [(1 << SPICE_MAIN_CAP_NAME_AND_UUID) | (1 << SPICE_MAIN_CAP_AGENT_CONNECTED_TOKENS)];
    let mut ms = connect().await.map_err(fail("connect main"))?;
    link(&mut ms, 0, SPICE_CHANNEL_MAIN, 0, &main_caps)
        .await
        .map_err(|e: SpiceError| format!("link main: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(secs);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tasks = JoinSet::new();
    tasks.spawn(run_channel(
        ms,
        "main".into(),
        SPICE_CHANNEL_MAIN,
        out_dir.join("main"),
        deadline,
        Some(MainState::default()),
        Some(tx),
    ));

    // The channel list (and session id) arrives while the main task runs.
    let mut report = Report::default();
    let listed = timeout_at(deadline, rx.recv()).await.ok().flatten();
    if let Some(st) = listed {
        for &(ty, id) in &st.channels {
            let Some(name) = channel_name(ty, id).filter(|_| ty != SPICE_CHANNEL_MAIN) else {
                continue;
            };
            let mut s = connect().await.map_err(fail(&format!("connect {name}")))?;
            link(&mut s, st.session_id, ty, id, caps_for(ty))
                .await
                .map_err(|e| format!("link {name}: {e}"))?;
            tasks.spawn(run_channel(
                s,
                name.clone(),
                ty,
                out_dir.join(&name),
                deadline,
                None,
                None,
            ));
        }
    } else {
        report
            .errors
            .push("no CHANNELS_LIST before the deadline".into());
    }

    while let Some(r) = tasks.join_next().await {
        let o = r.map_err(|e| e.to_string())?;
        if let Some(e) = o.error {
            report.errors.push(format!("{}: {e}", o.name));
        }
        report.playback_mode = report.playback_mode.or(o.playback_mode);
        for (k, v) in o.image_types {
            *report.draw_copy_image_types.entry(k).or_default() += v;
        }
        if let Some(m) = o.main {
            report.main = m;
        }
        report.channels.insert(o.name, o.counts);
    }
    Ok(report)
}
