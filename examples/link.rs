//! `cargo run --example link -- <url> <client.crt> <client.key> <vm>`
//! Opens the VGA console without `force`, connects one channel, links the main channel
//! and prints the result. Read-only: if the console is busy it fails with `ConsoleBusy`.
use otterspice_core::{
    incus::{IncusRemote, Vm, open_console, probe_fingerprint},
    proto::{consts::SPICE_CHANNEL_MAIN, link},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let [_, url, crt, key, vm] = std::env::args()
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "usage: link <url> <crt> <key> <vm>")?;
    let remote = IncusRemote {
        pinned_sha256: Some(probe_fingerprint(&url).await?),
        url,
        client_cert_pem: std::fs::read_to_string(crt)?,
        client_key_pem: std::fs::read_to_string(key)?,
    };
    let vm = Vm {
        name: vm,
        project: "default".into(),
        status: "Running".into(),
        location: String::new(),
    };
    let op = open_console(&remote, &vm, false).await?;
    let mut ch = op.connect_channel().await?;
    let r = link(&mut ch, 0, SPICE_CHANNEL_MAIN, 0, &[]).await?;
    println!("{r:#x?}");
    Ok(())
}
