use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use tokio::sync::{broadcast, Mutex};
use tracing::{info, warn};
use url::Url;
use uuid::Uuid;
use wayagent_proto::{PortalReply, PortalRequestKind, ServerEvent};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{interface, Connection};

#[derive(Debug)]
struct PendingPortal {
    object_path: OwnedObjectPath,
    sender: Option<String>,
    event: ServerEvent,
}

#[derive(Clone)]
struct PortalRequestHandler {
    pending: Arc<Mutex<HashMap<String, PendingPortal>>>,
    event_tx: broadcast::Sender<ServerEvent>,
}

#[derive(Clone)]
pub struct PortalManager {
    conn: Connection,
    pending: Arc<Mutex<HashMap<String, PendingPortal>>>,
}

impl PortalManager {
    /// Connect to the private session D-Bus and claim `org.freedesktop.portal.Desktop`.
    pub async fn start(
        dbus_address: &str,
        event_tx: broadcast::Sender<ServerEvent>,
    ) -> Result<Self> {
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let handler = PortalRequestHandler {
            pending: pending.clone(),
            event_tx: event_tx.clone(),
        };
        let conn = zbus::connection::Builder::address(dbus_address)?
            .serve_at(
                "/org/freedesktop/portal/desktop",
                FileChooserIface {
                    handler: handler.clone(),
                },
            )?
            .serve_at(
                "/org/freedesktop/portal/desktop",
                OpenUriIface { handler },
            )?
            .name("org.freedesktop.portal.Desktop")?
            .build()
            .await
            .context("claim org.freedesktop.portal.Desktop on private session bus")?;

        info!("wayagent-portal claimed org.freedesktop.portal.Desktop");
        Ok(Self { conn, pending })
    }

    /// Return an already-pending PortalRequest event if one is currently awaiting response.
    pub async fn first_pending_event(&self) -> Option<ServerEvent> {
        let map = self.pending.lock().await;
        map.values().next().map(|p| p.event.clone())
    }

    /// Satisfy an intercepted portal request from an agent `RespondPortal` command.
    pub async fn respond(&self, request_id: &str, reply: PortalReply) -> Result<()> {
        let pending = {
            let mut map = self.pending.lock().await;
            map.remove(request_id)
                .ok_or_else(|| anyhow!("portal request {request_id} not found"))?
        };

        let (code, results): (u32, HashMap<String, Value<'_>>) = match reply {
            PortalReply::Accept { paths } => {
                let uris: Vec<String> = paths
                    .into_iter()
                    .map(|p| {
                        if p.starts_with("file://") {
                            p
                        } else {
                            let path = Path::new(&p);
                            if let Some(parent) = path.parent() {
                                if !parent.as_os_str().is_empty() && !parent.exists() {
                                    let _ = std::fs::create_dir_all(parent);
                                }
                            }
                            Url::from_file_path(path)
                                .map(|u| u.to_string())
                                .unwrap_or_else(|_| format!("file://{p}"))
                        }
                    })
                    .collect();
                info!(?uris, "emitting portal uris");
                let mut m = HashMap::new();
                m.insert("uris".to_string(), Value::from(uris));
                (0u32, m)
            }
            // GTK's portal response_cb does `g_variant_lookup(results, "uris", "^a&s", &uris)`
            // and then iterates `uris` unguarded — a missing key means a NULL deref and SIGSEGV.
            // Real xdg-desktop-portal always includes (empty) uris, even on cancel. Match that.
            PortalReply::Cancel => {
                let mut m = HashMap::new();
                m.insert("uris".to_string(), Value::from(Vec::<String>::new()));
                (1u32, m)
            }
        };

        self.conn
            .emit_signal(
                pending.sender.as_deref(),
                &pending.object_path,
                "org.freedesktop.portal.Request",
                "Response",
                &(code, results),
            )
            .await
            .context("emit org.freedesktop.portal.Request.Response")?;

        let _ = self
            .conn
            .object_server()
            .remove::<RequestObject, _>(&pending.object_path)
            .await;

        info!(%request_id, code, "dispatched portal Response signal");
        Ok(())
    }
}

impl PortalRequestHandler {
    async fn register_request(
        &self,
        conn: &Connection,
        sender: Option<&str>,
        options: &HashMap<String, Value<'_>>,
        kind: PortalRequestKind,
        title: String,
        uri: Option<String>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let sender_clean = sender
            .unwrap_or("unknown")
            .trim_start_matches(':')
            .replace('.', "_");
        let token = options
            .get("handle_token")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .unwrap_or_else(|| format!("wayagent_{}", Uuid::new_v4().simple()));

        let path_str = format!("/org/freedesktop/portal/desktop/request/{sender_clean}/{token}");
        let object_path = OwnedObjectPath::try_from(path_str)
            .map_err(|e| zbus::fdo::Error::Failed(format!("invalid object path: {e}")))?;

        let request_id = format!("portal-{}", Uuid::new_v4().simple());
        let suggested_path = options
            .get("current_name")
            .and_then(|v| v.downcast_ref::<String>().ok());
        let multiple = options
            .get("multiple")
            .and_then(|v| v.downcast_ref::<bool>().ok())
            .unwrap_or(false);

        let req_obj = RequestObject {
            request_id: request_id.clone(),
            pending: self.pending.clone(),
        };
        conn.object_server()
            .at(&object_path, req_obj)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("register RequestObject: {e}")))?;

        let ev = ServerEvent::PortalRequest {
            request_id: request_id.clone(),
            kind,
            title,
            filters: vec![],
            suggested_path,
            uri,
            multiple,
        };

        self.pending.lock().await.insert(
            request_id.clone(),
            PendingPortal {
                object_path: object_path.clone(),
                sender: sender.map(|s| s.to_string()),
                event: ev.clone(),
            },
        );
        let tx = self.event_tx.clone();
        // Yield briefly so the D-Bus method reply (ObjectPath) reaches the client
        // before any fast RespondPortal emits the Request::Response signal.
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            let _ = tx.send(ev);
        });

        info!(%request_id, path = %object_path, "intercepted desktop portal request");
        Ok(object_path)
    }
}

struct FileChooserIface {
    handler: PortalRequestHandler,
}

#[interface(name = "org.freedesktop.portal.FileChooser")]
impl FileChooserIface {
    async fn open_file(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &Connection,
        _parent_window: &str,
        title: &str,
        options: HashMap<String, Value<'_>>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let sender = hdr.sender().map(|s| s.as_str());
        self.handler
            .register_request(
                conn,
                sender,
                &options,
                PortalRequestKind::OpenFile,
                title.to_string(),
                None,
            )
            .await
    }

    async fn save_file(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &Connection,
        _parent_window: &str,
        title: &str,
        options: HashMap<String, Value<'_>>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let sender = hdr.sender().map(|s| s.as_str());
        self.handler
            .register_request(
                conn,
                sender,
                &options,
                PortalRequestKind::SaveFile,
                title.to_string(),
                None,
            )
            .await
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }
}

struct OpenUriIface {
    handler: PortalRequestHandler,
}

#[interface(name = "org.freedesktop.portal.OpenURI")]
impl OpenUriIface {
    async fn open_uri(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &Connection,
        _parent_window: &str,
        uri: &str,
        options: HashMap<String, Value<'_>>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let sender = hdr.sender().map(|s| s.as_str());
        self.handler
            .register_request(
                conn,
                sender,
                &options,
                PortalRequestKind::OpenUri,
                "OpenURI".to_string(),
                Some(uri.to_string()),
            )
            .await
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }
}

struct RequestObject {
    request_id: String,
    pending: Arc<Mutex<HashMap<String, PendingPortal>>>,
}

#[interface(name = "org.freedesktop.portal.Request")]
impl RequestObject {
    async fn close(&self) -> zbus::fdo::Result<()> {
        let mut map = self.pending.lock().await;
        map.remove(&self.request_id);
        warn!(request_id = %self.request_id, "client closed portal request");
        Ok(())
    }

    #[zbus(signal)]
    async fn response(
        emitter: &SignalEmitter<'_>,
        response: u32,
        results: HashMap<String, OwnedValue>,
    ) -> zbus::Result<()>;
}
