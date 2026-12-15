//! `cargo run --example list -- <url> <client.crt> <client.key>`
//! Probes the server fingerprint, pins it (as if the user accepted the TOFU prompt) and lists VMs.
use otterspice_core::incus::{IncusRemote, list_vms, probe_fingerprint};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let [_, url, crt, key] = std::env::args()
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "usage: list <url> <crt> <key>")?;
    let fp = probe_fingerprint(&url).await?;
    println!("fingerprint: {fp}");
    let remote = IncusRemote {
        url,
        client_cert_pem: std::fs::read_to_string(crt)?,
        client_key_pem: std::fs::read_to_string(key)?,
        pinned_sha256: Some(fp),
    };
    for vm in list_vms(&remote).await? {
        println!("{vm:?}");
    }
    Ok(())
}
