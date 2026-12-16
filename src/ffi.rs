//! The UniFFI surface besides [`crate::session`]: records, errors and the free functions the
//! app calls. Everything network-bound runs on the library's own tokio runtime ([`RT`]), so
//! the async functions can be awaited from any executor (Swift's included).
//!
//! Cancelling an async call on the Swift side (dropping its task) does not cancel the work on
//! [`RT`]: it runs to its end and the result is dropped. For `Session::connect` that means a
//! session that got connected is dropped right away, which closes it; its delegate may still
//! get `on_channels` and `on_closed(None)` for a session the app never received.

use std::sync::LazyLock;

use tokio::runtime::Runtime;

use crate::{
    incus::{self, IncusError, IncusRemote},
    proto::SpiceError,
};

/// The library's runtime: every network task and every delegate callback runs on its worker
/// threads.
pub(crate) static RT: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .thread_name("otterspice-core")
        .enable_all()
        .build()
        .expect("cannot start the tokio runtime")
});

/// Runs `f` on [`RT`] and waits for it from whatever executor polls the returned future.
pub(crate) async fn on_rt<T: Send + 'static>(
    f: impl Future<Output = T> + Send + 'static,
) -> Result<T, CoreError> {
    RT.spawn(f)
        .await
        .map_err(|e| CoreError::Io { msg: e.to_string() })
}

/// An Incus server and the client identity trusted by it.
#[derive(Clone, uniffi::Record)]
pub struct RemoteConfig {
    /// `https://host:8443`
    pub url: String,
    pub cert_pem: String,
    pub key_pem: String,
    /// SHA-256 of the trusted server certificate (hex; `:` and case ignored). `None` until the
    /// user accepted one from [`probe_fingerprint`]: connections then fail with `NotPinned`.
    pub pinned_sha256: Option<String>,
}

/// The PEMs (the private key in particular) never end up in logs.
impl std::fmt::Debug for RemoteConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteConfig")
            .field("url", &self.url)
            .field("cert_pem", &"<redacted>")
            .field("key_pem", &"<redacted>")
            .field("pinned_sha256", &self.pinned_sha256)
            .finish()
    }
}

impl From<RemoteConfig> for IncusRemote {
    fn from(r: RemoteConfig) -> Self {
        IncusRemote {
            url: r.url,
            client_cert_pem: r.cert_pem,
            client_key_pem: r.key_pem,
            pinned_sha256: r.pinned_sha256,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct VmInfo {
    pub name: String,
    pub project: String,
    /// As Incus reports it: `Running`, `Stopped`, ...
    pub status: String,
}

#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct SessionOptions {
    /// Both Option keys act as AltGr (needed for Polish and similar layouts on Linux guests);
    /// when false Option is left Alt.
    pub option_as_altgr: bool,
}

/// Which SPICE channels are up. Only a main channel failure ends the session; the others can
/// be missing (a VM without a sound card has no playback channel) or fail on their own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, uniffi::Record)]
pub struct ChannelState {
    pub display: bool,
    pub inputs: bool,
    pub cursor: bool,
    pub playback: bool,
}

/// Guest audio: interleaved signed 16-bit PCM at `rate` Hz.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AudioEvent {
    Start { rate: u32, channels: u8 },
    Data { samples: Vec<i16> },
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum CoreError {
    #[error("server certificate changed: expected {expected}, got {actual}")]
    CertMismatch { expected: String, actual: String },
    /// No fingerprint pinned yet: show `actual` to the user and pin it if they accept.
    #[error("server certificate {actual} is not pinned yet")]
    NotPinned { actual: String },
    #[error("not authorized (client certificate not trusted by the server)")]
    Unauthorized,
    #[error("instance is not running")]
    VmNotRunning,
    #[error("instance has no VGA console")]
    NoVga,
    /// Someone else holds the console: ask the user, then connect again with `force`.
    #[error("console is already connected elsewhere")]
    ConsoleBusy,
    #[error("protocol error: {msg}")]
    Protocol { msg: String },
    #[error("{msg}")]
    Io { msg: String },
}

impl From<IncusError> for CoreError {
    fn from(e: IncusError) -> Self {
        match e {
            IncusError::CertMismatch { expected, actual } => {
                CoreError::CertMismatch { expected, actual }
            }
            IncusError::NotPinned { actual } => CoreError::NotPinned { actual },
            IncusError::Unauthorized => CoreError::Unauthorized,
            IncusError::VmNotRunning => CoreError::VmNotRunning,
            IncusError::NoVga => CoreError::NoVga,
            IncusError::ConsoleBusy => CoreError::ConsoleBusy,
            e @ (IncusError::Http(..) | IncusError::Io(_)) => CoreError::Io { msg: e.to_string() },
        }
    }
}

impl From<SpiceError> for CoreError {
    fn from(e: SpiceError) -> Self {
        match e {
            SpiceError::Io(e) => CoreError::Io { msg: e.to_string() },
            e => CoreError::Protocol { msg: e.to_string() },
        }
    }
}

/// SHA-256 of the server's certificate, fetched without trusting it, for the TOFU prompt.
#[uniffi::export]
pub async fn probe_fingerprint(url: String) -> Result<String, CoreError> {
    Ok(on_rt(async move { incus::probe_fingerprint(&url).await }).await??)
}

/// Virtual machines of every project on the remote.
#[uniffi::export]
pub async fn list_vms(remote: RemoteConfig) -> Result<Vec<VmInfo>, CoreError> {
    let vms = on_rt(async move { incus::list_vms(&remote.into()).await }).await??;
    Ok(vms
        .into_iter()
        .map(|v| VmInfo {
            name: v.name,
            project: v.project,
            status: v.status,
        })
        .collect())
}
