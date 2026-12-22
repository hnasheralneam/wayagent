use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};
use wayagent_proto::{Action, ImageFormat, Modifier, MouseButton};

const VIEWER_HTML: &str = include_str!("viewer.html");

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TakeoverServerMsg {
    Tile {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        format: String,
        data_b64: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TakeoverClientMsg {
    Click {
        x: i32,
        y: i32,
        #[serde(default)]
        button: MouseButton,
    },
    Text {
        text: String,
    },
    Key {
        keysym: String,
        #[serde(default)]
        modifiers: Vec<Modifier>,
    },
    Scroll {
        x: i32,
        y: i32,
        dx: f64,
        dy: f64,
    },
    Release,
}

pub enum TakeoverEvent {
    Input(Action),
    RequestFrame(oneshot::Sender<Option<(u32, u32, ImageFormat, Vec<u8>)>>),
    Released,
}

pub struct TakeoverServerHandle {
    pub url: String,
    pub ws_url: String,
    pub token: String,
    pub addr: SocketAddr,
    pub shutdown_tx: oneshot::Sender<()>,
}

/// Where the takeover viewer listens and how the human reaches it.
#[derive(Debug, Clone)]
pub struct TakeoverConfig {
    pub bind: SocketAddr,
    /// Base URL to hand out instead of the bind address, e.g. for a published container port.
    pub public_url: Option<url::Url>,
}

impl Default for TakeoverConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            public_url: None,
        }
    }
}

impl TakeoverConfig {
    /// The viewer shows a live window and accepts input, so exposing it must be deliberate.
    pub fn new(bind: SocketAddr, public_url: Option<url::Url>, allow_remote: bool) -> Result<Self> {
        if !bind.ip().is_loopback() && !allow_remote {
            bail!("refusing to serve takeovers on non-loopback {bind} without --allow-remote-takeover");
        }
        if bind.ip().is_unspecified() && public_url.is_none() {
            bail!("--takeover-bind {bind} needs --takeover-public-url, or the takeover link would be unusable");
        }
        if let Some(url) = &public_url {
            if !matches!(url.scheme(), "http" | "https") || url.path() != "/" || url.query().is_some() {
                bail!("--takeover-public-url must be http(s)://host[:port] without a path");
            }
        }
        Ok(Self { bind, public_url })
    }
}

struct AppState {
    /// Origin of the handed-out URL, accepted in addition to loopback origins.
    origin: String,
    token_bytes: Vec<u8>,
    viewer_token_used: AtomicBool,
    ws_token_used: AtomicBool,
    shutdown_rx: watch::Receiver<bool>,
    event_tx: mpsc::Sender<TakeoverEvent>,
}

impl AppState {
    fn verify_token(&self, provided: Option<&str>) -> bool {
        let Some(p) = provided else {
            return false;
        };
        let pb = p.as_bytes();
        if pb.len() != self.token_bytes.len() {
            return false;
        }
        bool::from(pb.ct_eq(&self.token_bytes))
    }

    fn is_shutting_down(&self) -> bool {
        *self.shutdown_rx.borrow()
    }
}

fn is_loopback_origin(origin: &str) -> bool {
    let lower = origin.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("http://") {
        r
    } else if let Some(r) = lower.strip_prefix("https://") {
        r
    } else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or("");
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Generate a cryptographically random 256-bit (64 hex char) one-time bearer token.
fn generate_256bit_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

/// Spawn an ephemeral axum HTTP/WS takeover server on the configured address.
/// The server runs strictly until `shutdown_tx` is triggered or a client sends `Release`.
pub async fn spawn_takeover_server(
    config: &TakeoverConfig,
    reason: &str,
    event_tx: mpsc::Sender<TakeoverEvent>,
) -> Result<TakeoverServerHandle> {
    let token = generate_256bit_token();
    let listener = TcpListener::bind(config.bind).await?;
    let addr = listener.local_addr()?;
    let mut url = match &config.public_url {
        Some(url) => url.clone(),
        None => url::Url::parse(&format!("http://{addr}/"))?,
    };

    let (shutdown_watch_tx, shutdown_watch_rx) = watch::channel(false);

    let state = Arc::new(AppState {
        origin: url.origin().ascii_serialization(),
        token_bytes: token.as_bytes().to_vec(),
        viewer_token_used: AtomicBool::new(false),
        ws_token_used: AtomicBool::new(false),
        shutdown_rx: shutdown_watch_rx,
        event_tx,
    });

    let app = Router::new()
        .route("/", get(serve_viewer))
        .route("/ws", get(ws_handler))
        .with_state(state);

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
            let _ = shutdown_watch_tx.send(true);
        });
        if let Err(e) = server.await {
            warn!(error = %e, "takeover server error");
        }
        info!(%addr, "wayagent-takeover server shut down");
    });

    url.query_pairs_mut()
        .append_pair("token", &token)
        .append_pair("reason", reason);
    let url = url.to_string();
    let ws_url = url::Url::parse_with_params(
        &format!("ws://{addr}/ws"),
        &[("token", token.as_str())],
    )?
    .to_string();
    info!(%addr, "wayagent-takeover server started");

    Ok(TakeoverServerHandle {
        url,
        ws_url,
        token,
        addr,
        shutdown_tx,
    })
}

async fn serve_viewer(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if state.is_shutting_down() || !state.verify_token(params.get("token").map(|s| s.as_str())) {
        return (StatusCode::UNAUTHORIZED, "Invalid takeover token").into_response();
    }
    if state
        .viewer_token_used
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return (StatusCode::UNAUTHORIZED, "Takeover viewer token already consumed")
            .into_response();
    }
    let mut resp = Html(VIEWER_HTML).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if !is_loopback_origin(origin) && !origin.eq_ignore_ascii_case(&state.origin) {
            return (StatusCode::FORBIDDEN, "Forbidden Origin").into_response();
        }
    }
    if state.is_shutting_down() || !state.verify_token(params.get("token").map(|s| s.as_str())) {
        return (StatusCode::UNAUTHORIZED, "Invalid takeover token").into_response();
    }
    if state
        .ws_token_used
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return (
            StatusCode::UNAUTHORIZED,
            "Takeover WebSocket token already consumed",
        )
            .into_response();
    }
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(socket: WebSocket, state: Arc<AppState>) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut ticker = tokio::time::interval(Duration::from_millis(120));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut shutdown_rx = state.shutdown_rx.clone();

    if *shutdown_rx.borrow() {
        let _ = ws_tx.close().await;
        return;
    }

    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = ws_tx.send(Message::Close(None)).await;
                    let _ = ws_tx.close().await;
                    break;
                }
            }
            incoming = ws_rx.next() => {
                let Some(Ok(msg)) = incoming else {
                    break;
                };
                if *shutdown_rx.borrow() {
                    let _ = ws_tx.close().await;
                    break;
                }
                match msg {
                    Message::Text(txt) => {
                        match serde_json::from_str::<TakeoverClientMsg>(&txt) {
                            Ok(TakeoverClientMsg::Click { x, y, button }) => {
                                let _ = state.event_tx.send(TakeoverEvent::Input(Action::ClickPos { x, y, button })).await;
                            }
                            Ok(TakeoverClientMsg::Text { text }) => {
                                let _ = state.event_tx.send(TakeoverEvent::Input(Action::TypeText { ref_id: None, text, replace: false, submit: false })).await;
                            }
                            Ok(TakeoverClientMsg::Key { keysym, modifiers }) => {
                                let _ = state.event_tx.send(TakeoverEvent::Input(Action::PressKey { keysym, modifiers })).await;
                            }
                            Ok(TakeoverClientMsg::Scroll { x, y, dx, dy }) => {
                                let _ = state.event_tx.send(TakeoverEvent::Input(Action::Scroll { x, y, dx, dy })).await;
                            }
                            Ok(TakeoverClientMsg::Release) => {
                                let _ = state.event_tx.send(TakeoverEvent::Released).await;
                                let _ = ws_tx.close().await;
                                break;
                            }
                            Err(e) => debug!(error = %e, "ignored malformed takeover WS message"),
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            _ = ticker.tick() => {
                let (tx, rx) = oneshot::channel();
                let sent = tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            let _ = ws_tx.send(Message::Close(None)).await;
                            let _ = ws_tx.close().await;
                            break;
                        }
                        continue;
                    }
                    res = state.event_tx.send(TakeoverEvent::RequestFrame(tx)) => res.is_ok(),
                };
                if !sent {
                    break;
                }
                let frame = tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            let _ = ws_tx.send(Message::Close(None)).await;
                            let _ = ws_tx.close().await;
                            break;
                        }
                        continue;
                    }
                    res = rx => res,
                };
                if let Ok(Some((width, height, fmt, bytes))) = frame {
                    let msg = TakeoverServerMsg::Tile {
                        x: 0,
                        y: 0,
                        width,
                        height,
                        format: match fmt {
                            ImageFormat::Webp => "webp".into(),
                            ImageFormat::Png => "png".into(),
                        },
                        data_b64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                    };
                    if let Ok(json) = serde_json::to_string(&msg) {
                        if ws_tx.send(Message::Text(json.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn http_get_status(addr: SocketAddr, path: &str) -> u16 {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        let first_line = String::from_utf8_lossy(&buf)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        first_line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0)
    }

    #[test]
    fn remote_binds_need_opt_in_and_a_usable_url() {
        let any: SocketAddr = "0.0.0.0:8788".parse().unwrap();
        let url = |s: &str| Some(url::Url::parse(s).unwrap());
        assert!(TakeoverConfig::new("127.0.0.1:8788".parse().unwrap(), None, false).is_ok());
        assert!(TakeoverConfig::new(any, url("https://desk.example"), false).is_err());
        assert!(TakeoverConfig::new(any, None, true).is_err());
        assert!(TakeoverConfig::new(any, url("https://desk.example/path"), true).is_err());
        assert!(TakeoverConfig::new(any, url("https://desk.example"), true).is_ok());
    }

    #[tokio::test]
    async fn public_url_is_handed_out_and_its_origin_accepted() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let config = TakeoverConfig {
            public_url: Some(url::Url::parse("https://desk.example").unwrap()),
            ..Default::default()
        };
        let (tx, _rx) = mpsc::channel(16);
        let handle = spawn_takeover_server(&config, "log in", tx).await.unwrap();
        assert!(handle.url.starts_with("https://desk.example/?token="), "{}", handle.url);

        let connect = |origin: &str| {
            let mut req = handle.ws_url.as_str().into_client_request().unwrap();
            req.headers_mut().insert("origin", origin.parse().unwrap());
            tokio_tungstenite::connect_async(req)
        };
        assert!(connect("https://evil.example").await.is_err());
        assert!(connect("https://desk.example").await.is_ok());
    }

    #[tokio::test]
    async fn takeover_tokens_are_one_time_and_shutdown_closes_active_ws() {
        let (tx, mut rx) = mpsc::channel(16);
        let handle = spawn_takeover_server(&TakeoverConfig::default(), "test", tx).await.unwrap();

        // T7: HTTP viewer token succeeds once, then 401
        let path = format!("/?token={}", handle.token);
        assert_eq!(http_get_status(handle.addr, &path).await, 200);
        assert_eq!(http_get_status(handle.addr, &path).await, 401);

        // T7: WS token succeeds once; second attempt rejected
        let (mut ws, _) = tokio_tungstenite::connect_async(&handle.ws_url)
            .await
            .expect("first ws connect");
        assert!(
            tokio_tungstenite::connect_async(&handle.ws_url).await.is_err(),
            "second ws connect must fail"
        );

        // T2: Trigger shutdown while WS is active -> WS closes immediately and no further input arrives
        let _ = handle.shutdown_tx.send(());
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(msg) = ws.next().await {
                match msg {
                    Ok(tokio_tungstenite::tungstenite::Message::Close(_)) | Err(_) => return true,
                    _ => {}
                }
            }
            true
        })
        .await
        .unwrap_or(false);
        assert!(closed, "active WS must close immediately on shutdown");

        // Drain any pre-shutdown frame request; no Input event should appear
        while let Ok(ev) = rx.try_recv() {
            assert!(!matches!(ev, TakeoverEvent::Input(_)));
        }
    }
}
