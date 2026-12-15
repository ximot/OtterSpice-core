//! Fixture recorder (development tool):
//!   cargo run --example record -- incus <url> <client.crt> <client.key> <vm> <out_dir> <secs>
//!   cargo run --example record -- unix <socket_path> <out_dir> <secs>
//! Acts as a minimal SPICE client and stores each server message as
//! `<out_dir>/<channel>/<nnnn>-<type>.bin`. The Incus mode never forces the console.
use std::path::Path;

use otterspice_core::{
    incus::{IncusRemote, Vm, open_console, probe_fingerprint},
    recorder::record,
};

const USAGE: &str = "usage: record incus <url> <crt> <key> <vm> <out_dir> <secs> | record unix <socket> <out_dir> <secs>";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let report = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["incus", url, crt, key, vm, out, secs] => {
            let remote = IncusRemote {
                pinned_sha256: Some(probe_fingerprint(url).await?),
                url: url.to_string(),
                client_cert_pem: std::fs::read_to_string(crt)?,
                client_key_pem: std::fs::read_to_string(key)?,
            };
            let vm = Vm {
                name: vm.to_string(),
                project: "default".into(),
                status: "Running".into(),
                location: String::new(),
            };
            // The operation must outlive every channel: dropping it ends the session.
            let op = open_console(&remote, &vm, false).await?;
            let r = record(|| op.connect_channel(), Path::new(out), secs.parse()?).await;
            drop(op);
            r?
        }
        ["unix", sock, out, secs] => {
            record(
                || tokio::net::UnixStream::connect(sock),
                Path::new(out),
                secs.parse()?,
            )
            .await?
        }
        _ => return Err(USAGE.into()),
    };
    println!("{report:#?}");
    Ok(())
}
