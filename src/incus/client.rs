use std::time::Duration;

use futures_util::StreamExt;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, body::Bytes, client::conn::http1, header};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use serde::Deserialize;
use tokio::{net::TcpStream, sync::watch, task::JoinHandle, time::timeout};
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_tungstenite::{Connector, connect_async_tls_with_config};

use url::{Position, Url};

use super::tofu::{Tls, classify, fingerprint};
use crate::transport::SpiceStream;

const TIMEOUT: Duration = Duration::from_secs(10);
/// Largest response body read from Incus.
const MAX_BODY: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct IncusRemote {
    pub url: String,
    pub client_cert_pem: String,
    pub client_key_pem: String,
    /// SHA-256 of the trusted server certificate (hex; `:` separators and case are ignored).
    /// `None` means not yet trusted: connections fail with `NotPinned` until the user pins one
    /// (see `probe_fingerprint`).
    pub pinned_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vm {
    pub name: String,
    pub project: String,
    pub status: String,
    pub location: String,
}

#[derive(Debug, thiserror::Error)]
pub enum IncusError {
    #[error("server certificate changed: expected {expected}, got {actual}")]
    CertMismatch { expected: String, actual: String },
    /// First connection: no fingerprint pinned yet. Show `actual` to the user (TOFU prompt).
    #[error("server certificate {actual} is not pinned yet")]
    NotPinned { actual: String },
    #[error("not authorized (client certificate not trusted by the server)")]
    Unauthorized,
    #[error("instance is not running")]
    VmNotRunning,
    #[error("instance has no VGA console")]
    NoVga,
    #[error("console is already connected elsewhere (force is required to take it over)")]
    ConsoleBusy,
    #[error("HTTP {0}: {1}")]
    Http(u16, String),
    #[error("{0}")]
    Io(String),
}

fn io_err(e: impl std::fmt::Display) -> IncusError {
    IncusError::Io(e.to_string())
}

fn parse_url(url: &str) -> Result<Url, IncusError> {
    Url::parse(url).map_err(|e| IncusError::Io(format!("invalid url {url}: {e}")))
}

async fn tls_connect(tls: &Tls, url: &Url) -> Result<TlsStream<TcpStream>, IncusError> {
    let host = url
        .host_str()
        .ok_or_else(|| io_err("url has no host"))?
        .trim_matches(['[', ']']);
    let port = url.port_or_known_default().unwrap_or(443);
    let name = ServerName::try_from(host.to_owned()).map_err(io_err)?;
    let conn = async {
        let tcp = TcpStream::connect((host, port)).await?;
        TlsConnector::from(tls.config.clone())
            .connect(name, tcp)
            .await
    };
    timeout(TIMEOUT, conn)
        .await
        .map_err(|_| io_err("timed out"))?
        .map_err(|e| classify(&e))
}

/// SHA-256 of the server's certificate, taken without verification, for the TOFU prompt.
pub async fn probe_fingerprint(url: &str) -> Result<String, IncusError> {
    let conn = tls_connect(&Tls::new(None, true, None)?, &parse_url(url)?).await?;
    let cert = conn
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .ok_or_else(|| io_err("server presented no certificate"))?;
    Ok(fingerprint(cert))
}

fn pinned_tls(r: &IncusRemote) -> Result<Tls, IncusError> {
    Tls::new(
        r.pinned_sha256.clone(),
        false,
        Some((&r.client_cert_pem, &r.client_key_pem)),
    )
}

/// `/1.0/<segments...>` on the remote, with optional query pairs.
fn api_url(r: &IncusRemote, segments: &[&str], query: &[(&str, &str)]) -> Result<Url, IncusError> {
    let mut url = parse_url(&r.url)?;
    url.path_segments_mut()
        .map_err(|_| io_err("url cannot be a base"))?
        .pop_if_empty()
        .push("1.0")
        .extend(segments);
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    Ok(url)
}

/// Sends the request and returns the parsed envelope; maps Incus error bodies to `IncusError`.
async fn request(
    tls: &Tls,
    method: Method,
    url: Url,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, IncusError> {
    let send = async {
        let io = TokioIo::new(tls_connect(tls, &url).await?);
        let (mut sender, conn) = http1::handshake(io).await.map_err(io_err)?;
        tokio::spawn(conn);
        let host = url.host_str().unwrap_or_default();
        let host = url
            .port()
            .map_or_else(|| host.to_owned(), |p| format!("{host}:{p}"));
        let uri = &url[Position::BeforePath..];
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let req = hyper::Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, host)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body)))
            .map_err(io_err)?;
        let resp = sender.send_request(req).await.map_err(io_err)?;
        let status = resp.status();
        let bytes = Limited::new(resp.into_body(), MAX_BODY)
            .collect()
            .await
            .map_err(io_err)?
            .to_bytes();
        Ok::<_, IncusError>((status, bytes))
    };
    let (status, bytes) = timeout(TIMEOUT, send)
        .await
        .map_err(|_| io_err("request timed out"))??;
    let text = String::from_utf8_lossy(&bytes);
    let json: Option<serde_json::Value> = serde_json::from_slice(&bytes).ok();
    if status.is_success() {
        return json.ok_or_else(|| io_err("response is not JSON"));
    }
    let msg = json
        .as_ref()
        .and_then(|j| j["error"].as_str())
        .map_or_else(|| text.into_owned(), str::to_owned);
    Err(map_http_error(status.as_u16(), msg))
}

fn map_http_error(status: u16, msg: String) -> IncusError {
    let lower = msg.to_lowercase();
    if status == 401 || status == 403 {
        IncusError::Unauthorized
    } else if lower.contains("already connected") {
        IncusError::ConsoleBusy
    } else if lower.contains("not running") {
        IncusError::VmNotRunning
    } else if lower.contains("vga") {
        IncusError::NoVga
    } else {
        IncusError::Http(status, msg)
    }
}

pub async fn list_vms(r: &IncusRemote) -> Result<Vec<Vm>, IncusError> {
    #[derive(Deserialize)]
    struct Instance {
        name: String,
        #[serde(default)]
        project: String,
        #[serde(default)]
        status: String,
        #[serde(default)]
        location: String,
        #[serde(rename = "type")]
        kind: String,
    }
    #[derive(Deserialize)]
    struct Envelope {
        metadata: Vec<Instance>,
    }

    let tls = pinned_tls(r)?;
    let url = api_url(
        r,
        &["instances"],
        &[("recursion", "1"), ("all-projects", "true")],
    )?;
    let env: Envelope =
        serde_json::from_value(request(&tls, Method::GET, url, None).await?).map_err(io_err)?;
    Ok(env
        .metadata
        .into_iter()
        .filter(|i| i.kind == "virtual-machine")
        .map(|i| Vm {
            name: i.name,
            project: i.project,
            status: i.status,
            location: i.location,
        })
        .collect())
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn ws_connect(tls: &Tls, mut url: Url) -> Result<Ws, IncusError> {
    url.set_scheme("wss")
        .map_err(|_| io_err("cannot switch url to wss"))?;
    let connector = Connector::Rustls(tls.config.clone());
    let (ws, _) = timeout(
        TIMEOUT,
        connect_async_tls_with_config(url.as_str(), None, true, Some(connector)),
    )
    .await
    .map_err(|_| io_err("websocket connect timed out"))?
    .map_err(|e| classify(&e))?;
    Ok(ws)
}

/// One console operation = one SPICE session. Every SPICE channel is its own websocket on
/// this operation (`connect_channel`); the control websocket must stay open for the whole
/// session, so dropping the `ConsoleOp` ends it.
pub struct ConsoleOp {
    tls: Tls,
    ws_url: Url,
    secret: String,
    control: JoinHandle<()>,
    /// Never sent on: its sender goes away when the control task ends (or is aborted).
    control_done: watch::Receiver<()>,
}

impl std::fmt::Debug for ConsoleOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsoleOp")
            .field("ws_url", &self.ws_url.path())
            .finish_non_exhaustive()
    }
}

impl Drop for ConsoleOp {
    fn drop(&mut self) {
        self.control.abort();
    }
}

impl ConsoleOp {
    /// Opens a new data websocket carrying one raw SPICE byte stream.
    pub async fn connect_channel(&self) -> Result<SpiceStream, IncusError> {
        let mut url = self.ws_url.clone();
        url.query_pairs_mut().append_pair("secret", &self.secret);
        Ok(SpiceStream::new(ws_connect(&self.tls, url).await?))
    }

    /// Resolves once the control websocket has closed: the server ended the console session.
    pub async fn closed(&self) {
        let _ = self.control_done.clone().changed().await;
    }
}

/// Starts a VGA console operation. With `force` an existing console session is taken over;
/// without it `IncusError::ConsoleBusy` is returned if someone else holds the console.
pub async fn open_console(r: &IncusRemote, vm: &Vm, force: bool) -> Result<ConsoleOp, IncusError> {
    #[derive(Deserialize)]
    struct Fds {
        #[serde(rename = "0")]
        data: String,
        control: String,
    }
    #[derive(Deserialize)]
    struct OpMeta {
        fds: Fds,
    }
    #[derive(Deserialize)]
    struct Op {
        id: String,
        metadata: OpMeta,
    }
    #[derive(Deserialize)]
    struct Envelope {
        metadata: Op,
    }

    let tls = pinned_tls(r)?;
    let url = api_url(
        r,
        &["instances", &vm.name, "console"],
        &[("project", &vm.project)],
    )?;
    let body = serde_json::json!({ "type": "vga", "force": force });
    let env: Envelope = serde_json::from_value(request(&tls, Method::POST, url, Some(body)).await?)
        .map_err(|e| io_err(format!("unexpected console response: {e}")))?;
    let Op {
        id,
        metadata: OpMeta {
            fds: Fds { data, control },
        },
    } = env.metadata;

    let mut ws_url = api_url(r, &["operations", &id, "websocket"], &[])?;
    let mut control_url = ws_url.clone();
    control_url
        .query_pairs_mut()
        .append_pair("secret", &control);
    ws_url.set_query(None);
    let mut control_ws = ws_connect(&tls, control_url).await?;
    // Keep reading so pings are answered; ends when the server closes or the op is dropped.
    let (done_tx, control_done) = watch::channel(());
    let control = tokio::spawn(async move {
        let _done = done_tx;
        while control_ws.next().await.is_some_and(|m| m.is_ok()) {}
    });
    Ok(ConsoleOp {
        tls,
        ws_url,
        secret: data,
        control,
        control_done,
    })
}
