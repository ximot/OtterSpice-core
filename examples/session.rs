//! Live check of the app-facing API (`ffi` + `session` only), for a disposable Incus VM with a
//! desktop, spice-vdagent, xterm, xclip and a sound card, e.g. ai2:otterspice-test:
//!   cargo run --example session -- <url> <client.crt> <client.key> <vm> <out-dir> [force]
//! Connects, saves the first frame as `<out-dir>/first.png`, opens an xterm in the guest and
//! types "abc", sets the clipboard and reads it back in the guest, resizes to 1440x900 and waits
//! for a frame of that size, plays a tone in the guest and waits for audio, saves the last frame
//! as `<out-dir>/last.png` and closes. Guest commands run through
//! `incus exec <INCUS_REMOTE or ai2>:<vm>` as user `ubuntu`. Exits non-zero when a check fails.
use std::{
    error::Error,
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use otterspice_core::{
    ffi::{AudioEvent, ChannelState, RemoteConfig, SessionOptions, probe_fingerprint},
    session::{Session, SessionDelegate},
};
use tokio::time::sleep;

type Res<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Default)]
struct State {
    frames: u32,
    /// Last frame: width, height, BGRA.
    frame: Option<(u32, u32, Vec<u8>)>,
    cursors: u32,
    agent: Option<bool>,
    channels: Option<ChannelState>,
    audio_start: Option<(u32, u8)>,
    audio_samples: usize,
    clipboard: Vec<String>,
    closed: Option<Option<String>>,
}

#[derive(Default)]
struct Rec(Mutex<State>);

impl SessionDelegate for Rec {
    fn on_frame(&self, width: u32, height: u32, _stride: u32, bgra: Vec<u8>) {
        let mut s = self.0.lock().unwrap();
        s.frames += 1;
        s.frame = Some((width, height, bgra));
    }
    fn on_cursor(&self, _w: u32, _h: u32, _x: u32, _y: u32, _bgra: Vec<u8>, _visible: bool) {
        self.0.lock().unwrap().cursors += 1;
    }
    fn on_clipboard_text(&self, text: String) {
        self.0.lock().unwrap().clipboard.push(text);
    }
    fn on_audio(&self, event: AudioEvent) {
        let mut s = self.0.lock().unwrap();
        match event {
            AudioEvent::Start { rate, channels } => s.audio_start = Some((rate, channels)),
            AudioEvent::Data { samples } => s.audio_samples += samples.len(),
            AudioEvent::Stop => {}
        }
    }
    fn on_agent(&self, connected: bool) {
        println!("on_agent({connected})");
        self.0.lock().unwrap().agent = Some(connected);
    }
    fn on_channels(&self, channels: ChannelState) {
        println!("on_channels({channels:?})");
        self.0.lock().unwrap().channels = Some(channels);
    }
    fn on_closed(&self, error: Option<String>) {
        println!("on_closed({error:?})");
        self.0.lock().unwrap().closed = Some(error);
    }
}

impl Rec {
    /// Polls `f` every 50 ms for up to `secs`.
    async fn until(&self, what: &str, secs: u64, f: impl Fn(&State) -> bool) -> Res<()> {
        for _ in 0..secs * 20 {
            if f(&self.0.lock().unwrap()) {
                return Ok(());
            }
            sleep(Duration::from_millis(50)).await;
        }
        Err(format!("timed out waiting for {what}").into())
    }

    fn save(&self, path: &Path) -> Res<(u32, u32)> {
        let s = self.0.lock().unwrap();
        let (w, h, bgra) = s.frame.as_ref().ok_or("no frame")?;
        let rgba: Vec<u8> = bgra
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[2], p[1], p[0], 255])
            .collect();
        let mut enc = png::Encoder::new(std::fs::File::create(path)?, *w, *h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&rgba)?;
        Ok((*w, *h))
    }
}

/// Runs `cmd` in the guest as `ubuntu` on the desktop's X display and audio session.
async fn guest(remote: &str, vm: &str, cmd: &str) -> Res<String> {
    let target = format!("{remote}:{vm}");
    let script = format!(
        "export DISPLAY=:0 XAUTHORITY=/run/user/1000/gdm/Xauthority XDG_RUNTIME_DIR=/run/user/1000; {cmd}"
    );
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

#[tokio::main]
async fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [url, crt, key, vm, out, rest @ ..] = &args[..] else {
        return Err("usage: session <url> <crt> <key> <vm> <out-dir> [force]".into());
    };
    let incus_remote = std::env::var("INCUS_REMOTE").unwrap_or_else(|_| "ai2".into());
    let out = Path::new(out);
    std::fs::create_dir_all(out)?;
    let remote = RemoteConfig {
        url: url.clone(),
        cert_pem: std::fs::read_to_string(crt)?,
        key_pem: std::fs::read_to_string(key)?,
        pinned_sha256: Some(probe_fingerprint(url.clone()).await?),
    };
    let rec = Arc::new(Rec::default());
    let force = rest.first().is_some_and(|a| a == "force");
    let session = Session::connect(
        remote,
        "default".into(),
        vm.clone(),
        force,
        SessionOptions {
            option_as_altgr: true,
        },
        rec.clone(),
    )
    .await?;
    println!("connected");

    rec.until("a frame", 20, |s| s.frames > 0).await?;
    let (w, h) = rec.save(&out.join("first.png"))?;
    println!("first frame {w}x{h} -> {}", out.join("first.png").display());

    rec.until("the agent", 30, |s| s.agent == Some(true))
        .await?;

    // An xterm to type into (it takes the focus when it maps).
    guest(
        &incus_remote,
        vm,
        "nohup xterm -geometry 40x6+80+80 >/dev/null 2>&1 &",
    )
    .await?;
    sleep(Duration::from_secs(2)).await;
    for kc in [0x00u16, 0x0B, 0x08] {
        // a, b, c
        session.key(kc, true);
        sleep(Duration::from_millis(40)).await;
        session.key(kc, false);
        sleep(Duration::from_millis(40)).await;
    }
    session.release_all_keys();
    println!("typed abc");

    let clip = "otterspice session zażółć";
    session.set_clipboard_text(clip.into());
    sleep(Duration::from_secs(1)).await;
    let pasted = guest(&incus_remote, vm, "xclip -o -selection clipboard").await?;
    println!("guest clipboard: {pasted:?}");
    if pasted != clip {
        return Err(format!("clipboard: guest has {pasted:?}").into());
    }

    session.request_resize(1440, 900);
    rec.until("a 1440x900 frame", 20, |s| {
        s.frame.as_ref().is_some_and(|f| (f.0, f.1) == (1440, 900))
    })
    .await?;
    println!("resized to 1440x900");

    guest(
        &incus_remote,
        vm,
        "timeout 3 speaker-test -t sine -f 440 -l 1 >/dev/null 2>&1; true",
    )
    .await?;
    rec.until("audio", 10, |s| {
        s.audio_start.is_some() && s.audio_samples > 0
    })
    .await?;
    {
        let s = rec.0.lock().unwrap();
        println!(
            "audio: start {:?}, {} samples",
            s.audio_start, s.audio_samples
        );
    }

    sleep(Duration::from_millis(500)).await;
    let (w, h) = rec.save(&out.join("last.png"))?;
    println!("last frame {w}x{h} -> {}", out.join("last.png").display());

    session.close();
    rec.until("on_closed", 10, |s| s.closed.is_some()).await?;
    let closed = {
        let s = rec.0.lock().unwrap();
        println!(
            "frames {} cursors {} channels {:?} guest clipboard events {:?}",
            s.frames, s.cursors, s.channels, s.clipboard
        );
        s.closed.clone()
    };
    let _ = guest(&incus_remote, vm, "pkill -u ubuntu xterm; true").await;
    if closed != Some(None) {
        return Err(format!("on_closed: {closed:?}").into());
    }
    Ok(())
}
