use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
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

struct AppState {
    token_bytes: Vec<u8>,
    client_connected: AtomicBool,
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

/// Spawn an ephemeral axum HTTP/WS takeover server bound to `127.0.0.1:0`.
/// The server runs strictly until `shutdown_tx` is triggered or a client sends `Release`.
pub async fn spawn_takeover_server(
    reason: &str,
    event_tx: mpsc::Sender<TakeoverEvent>,
) -> Result<TakeoverServerHandle> {
    let token = generate_256bit_token();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    let state = Arc::new(AppState {
        token_bytes: token.as_bytes().to_vec(),
        client_connected: AtomicBool::new(false),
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
        });
        if let Err(e) = server.await {
            warn!(error = %e, "takeover server error");
        }
        info!(%addr, "wayagent-takeover server shut down");
    });

    let encoded_reason = reason.replace(' ', "%20");
    let url = format!("http://{addr}/?token={token}&reason={encoded_reason}");
    let ws_url = format!("ws://{addr}/ws?token={token}");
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
    if !state.verify_token(params.get("token").map(|s| s.as_str())) {
        return (StatusCode::UNAUTHORIZED, "Invalid takeover token").into_response();
    }
    Html(VIEWER_HTML).into_response()
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !state.verify_token(params.get("token").map(|s| s.as_str())) {
        return (StatusCode::UNAUTHORIZED, "Invalid takeover token").into_response();
    }
    if state
        .client_connected
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return (
            StatusCode::CONFLICT,
            "Another takeover client is already connected",
        )
            .into_response();
    }
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(socket: WebSocket, state: Arc<AppState>) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut ticker = tokio::time::interval(Duration::from_millis(120));

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let (tx, rx) = oneshot::channel();
                if state.event_tx.send(TakeoverEvent::RequestFrame(tx)).await.is_err() {
                    break;
                }
                if let Ok(Some((width, height, fmt, bytes))) = rx.await {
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
            incoming = ws_rx.next() => {
                let Some(Ok(msg)) = incoming else {
                    break;
                };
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
        }
    }

    state.client_connected.store(false, Ordering::SeqCst);
}
