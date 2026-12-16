//! `cargo run --example audio -- <url> <client.crt> <client.key> <vm> <out.wav> <secs> [force]`
//! Connects main + playback, writes the received PCM to a WAV file and prints its duration
//! and RMS. Play a sound in the guest while it runs.
use std::time::Duration;

use otterspice_core::{
    channels::{
        common::{self, AckState},
        main::{MainState, handle_main},
        playback::{AudioEvent, PlaybackState, handle_playback},
    },
    incus::{IncusRemote, Vm, open_console, probe_fingerprint},
    proto::{consts::*, link, read_msg, write_msg},
};
use tokio::time::{Instant, timeout_at};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [url, crt, key, vm, out, secs, rest @ ..] = a.as_slice() else {
        return Err("usage: audio <url> <crt> <key> <vm> <out.wav> <secs> [force]".into());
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
    let op = open_console(&remote, &vm, rest.first().is_some_and(|f| f == "force")).await?;
    let deadline = Instant::now() + Duration::from_secs(secs.parse()?);

    // Main channel: pump it in a task, learn the session id from MAIN_INIT.
    let mut ms = op.connect_channel().await?;
    let caps = (1 << SPICE_MAIN_CAP_NAME_AND_UUID) | (1 << SPICE_MAIN_CAP_AGENT_CONNECTED_TOKENS);
    link(&mut ms, 0, SPICE_CHANNEL_MAIN, 0, &[caps]).await?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let main_task = tokio::spawn(async move {
        let (mut st, mut ack, mut tx) = (MainState::default(), AckState::default(), Some(tx));
        while let Ok(Ok((t, b))) = timeout_at(deadline, read_msg(&mut ms)).await {
            let mut o = common::handle((t, &b), &mut ack)?;
            o.extend(handle_main((t, &b), &mut st)?);
            if t == SPICE_MSG_MAIN_CHANNELS_LIST {
                tx.take().map(|tx| tx.send(st.session_id));
            }
            for m in o {
                write_msg(&mut ms, m.ty, &m.body).await?;
            }
        }
        Ok::<_, otterspice_core::proto::SpiceError>(())
    });
    let session = rx.recv().await.ok_or("no CHANNELS_LIST")?;

    let mut ps = op.connect_channel().await?;
    link(&mut ps, session, SPICE_CHANNEL_PLAYBACK, 0, &[]).await?;
    let (mut st, mut ack) = (PlaybackState::default(), AckState::default());
    let (mut rate, mut channels, mut pcm) = (0, 0, Vec::<i16>::new());
    while let Ok(Ok((t, b))) = timeout_at(deadline, read_msg(&mut ps)).await {
        for m in common::handle((t, &b), &mut ack)? {
            write_msg(&mut ps, m.ty, &m.body).await?;
        }
        for e in handle_playback((t, &b), &mut st) {
            match e {
                AudioEvent::AudioStart {
                    rate: r,
                    channels: c,
                } => (rate, channels) = (r, c),
                AudioEvent::AudioData(d) => pcm.extend(d),
                AudioEvent::AudioStop => {}
                AudioEvent::Dropped(why) => eprintln!("dropped: {why}"),
            }
        }
    }
    drop(main_task);
    drop(op);

    let bytes = pcm.len() * 2;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + bytes as u32).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend((channels as u16).to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * channels * 2).to_le_bytes());
    wav.extend(((channels * 2) as u16).to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend((bytes as u32).to_le_bytes());
    wav.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
    std::fs::write(out, wav)?;
    let rms =
        (pcm.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / pcm.len().max(1) as f64).sqrt();
    let dur = pcm.len() as f64 / f64::from((rate * channels).max(1));
    println!(
        "rate={rate} channels={channels} samples={} duration={dur:.2}s rms={rms:.1}",
        pcm.len()
    );
    Ok(())
}
