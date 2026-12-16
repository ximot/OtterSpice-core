mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::{
        Path, RawQuery, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use common::{Cert, serve_tls};
use otterspice_core::incus::{
    IncusError, IncusRemote, Vm, list_vms, open_console, probe_fingerprint,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const FIXTURE: &str = include_str!("fixtures/incus_instances.json");

#[derive(Clone, Copy)]
enum Console {
    Ok,
    Stopped,
    Busy,
    /// Like `Ok`, but the server closes the control websocket right away.
    Hangup,
}

struct App {
    console: Console,
    control_open: AtomicUsize,
    last_force: AtomicUsize,
}

struct Server {
    url: String,
    server_cert: Cert,
    client_cert: Cert,
    app: Arc<App>,
}

impl Server {
    fn remote(&self, pinned: Option<String>) -> IncusRemote {
        IncusRemote {
            url: self.url.clone(),
            client_cert_pem: self.client_cert.cert_pem.clone(),
            client_key_pem: self.client_cert.key_pem.clone(),
            pinned_sha256: pinned,
        }
    }
}

fn vm() -> Vm {
    Vm {
        name: "Ubuntu".into(),
        project: "default".into(),
        status: "Running".into(),
        location: "none".into(),
    }
}

async fn start(console: Console) -> Server {
    let app = Arc::new(App {
        console,
        control_open: AtomicUsize::new(0),
        last_force: AtomicUsize::new(99),
    });
    let router = Router::new()
        .route("/1.0/instances", get(|| async { FIXTURE }))
        .route("/1.0/instances/{name}/console", post(console_post))
        .route("/1.0/operations/{id}/websocket", get(op_ws))
        .with_state(app.clone());
    let (url, server_cert) = serve_tls(router);
    Server {
        url,
        server_cert,
        client_cert: Cert::new(),
        app,
    }
}

async fn console_post(
    State(app): State<Arc<App>>,
    Path(_name): Path<String>,
    RawQuery(q): RawQuery,
    body: String,
) -> impl IntoResponse {
    assert_eq!(q.as_deref(), Some("project=default"));
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["type"], "vga");
    app.last_force
        .store(body["force"].as_bool().unwrap() as usize, Ordering::SeqCst);
    match app.console {
        Console::Stopped => (
            StatusCode::BAD_REQUEST,
            r#"{"type":"error","error":"Instance is not running","error_code":400}"#.to_string(),
        ),
        Console::Busy => (
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"type":"error","error":"This console is already connected. Force is required to take it over.","error_code":500}"#
                .to_string(),
        ),
        Console::Ok | Console::Hangup => (
            StatusCode::ACCEPTED,
            r#"{"type":"async","status":"Operation created","status_code":100,"operation":"/1.0/operations/op1","metadata":{"id":"op1","class":"websocket","metadata":{"fds":{"0":"data","control":"ctl"}}}}"#
                .to_string(),
        ),
    }
}

async fn op_ws(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    RawQuery(q): RawQuery,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    assert_eq!(id, "op1");
    let secret = q.unwrap();
    ws.on_upgrade(move |mut s: WebSocket| async move {
        match secret.as_str() {
            "secret=ctl" if matches!(app.console, Console::Hangup) => {}
            "secret=ctl" => {
                app.control_open.fetch_add(1, Ordering::SeqCst);
                while s.recv().await.is_some() {}
                app.control_open.fetch_sub(1, Ordering::SeqCst);
            }
            "secret=data" => {
                // Echo with the stream re-chunked: reply in two frames.
                while let Some(Ok(Message::Binary(b))) = s.recv().await {
                    let mid = b.len() / 2;
                    s.send(Message::Binary(b.slice(..mid))).await.unwrap();
                    s.send(Message::Binary(b.slice(mid..))).await.unwrap();
                }
            }
            other => panic!("bad secret {other}"),
        }
    })
}

#[tokio::test]
async fn probe_returns_server_cert_sha256() {
    let s = start(Console::Ok).await;
    assert_eq!(probe_fingerprint(&s.url).await.unwrap(), s.server_cert.fp());
}

#[tokio::test]
async fn tofu_rejects_changed_cert() {
    let s = start(Console::Ok).await;
    let old = Cert::new().fp();
    match list_vms(&s.remote(Some(old.clone()))).await {
        Err(IncusError::CertMismatch { expected, actual }) => {
            assert_eq!(expected, old);
            assert_eq!(actual, s.server_cert.fp());
        }
        r => panic!("expected CertMismatch, got {r:?}"),
    }
}

#[tokio::test]
async fn tofu_accepts_pinned_cert() {
    let s = start(Console::Ok).await;
    let vms = list_vms(&s.remote(Some(s.server_cert.fp()))).await.unwrap();
    assert_eq!(vms, vec![vm()]); // the container is filtered out
}

#[tokio::test]
async fn unpinned_remote_is_rejected() {
    let s = start(Console::Ok).await;
    match list_vms(&s.remote(None)).await {
        Err(IncusError::NotPinned { actual }) => assert_eq!(actual, s.server_cert.fp()),
        r => panic!("expected NotPinned, got {r:?}"),
    }
}

#[tokio::test]
async fn open_console_stopped_vm() {
    let s = start(Console::Stopped).await;
    let r = open_console(&s.remote(Some(s.server_cert.fp())), &vm(), false).await;
    assert!(matches!(r, Err(IncusError::VmNotRunning)), "{r:?}");
}

#[tokio::test]
async fn open_console_busy() {
    let s = start(Console::Busy).await;
    let r = open_console(&s.remote(Some(s.server_cert.fp())), &vm(), false).await;
    assert!(matches!(r, Err(IncusError::ConsoleBusy)), "{r:?}");
}

#[tokio::test]
async fn open_console_streams_and_keeps_control_open() {
    let s = start(Console::Ok).await;
    let op = open_console(&s.remote(Some(s.server_cert.fp())), &vm(), true)
        .await
        .unwrap();
    assert_eq!(s.app.last_force.load(Ordering::SeqCst), 1);
    // Two channels = two data websockets on one operation.
    let mut a = op.connect_channel().await.unwrap();
    let mut b = op.connect_channel().await.unwrap();
    for ch in [&mut a, &mut b] {
        ch.write_all(b"REDQ-hello").await.unwrap();
        ch.flush().await.unwrap();
        let mut got = [0u8; 10];
        ch.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"REDQ-hello");
    }
    assert_eq!(s.app.control_open.load(Ordering::SeqCst), 1);
    drop(op);
    for _ in 0..50 {
        if s.app.control_open.load(Ordering::SeqCst) == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("control websocket not closed after dropping ConsoleOp");
}

#[tokio::test]
async fn closed_resolves_when_server_drops_control() {
    let s = start(Console::Ok).await;
    let op = open_console(&s.remote(Some(s.server_cert.fp())), &vm(), false)
        .await
        .unwrap();
    // control still open: closed() keeps waiting
    assert!(
        tokio::time::timeout(Duration::from_millis(200), op.closed())
            .await
            .is_err()
    );

    let s = start(Console::Hangup).await;
    let op = open_console(&s.remote(Some(s.server_cert.fp())), &vm(), false)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), op.closed())
        .await
        .expect("closed() did not resolve after the server closed the control websocket");
}

#[tokio::test]
async fn pin_with_colons_and_uppercase_matches() {
    let s = start(Console::Ok).await;
    let fp = s.server_cert.fp();
    let pretty = fp
        .as_bytes()
        .chunks(2)
        .map(|c| std::str::from_utf8(c).unwrap().to_uppercase())
        .collect::<Vec<_>>()
        .join(":");
    assert_eq!(list_vms(&s.remote(Some(pretty))).await.unwrap(), vec![vm()]);
}

#[tokio::test]
async fn concurrent_mismatches_each_report_cert_mismatch() {
    let s = start(Console::Ok).await;
    let remote = s.remote(Some(Cert::new().fp()));
    let results = futures_util::future::join_all((0..8).map(|_| list_vms(&remote))).await;
    for r in results {
        assert!(matches!(r, Err(IncusError::CertMismatch { .. })), "{r:?}");
    }
}
