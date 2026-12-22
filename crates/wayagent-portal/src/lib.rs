use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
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
    kind: PortalRequestKind,
    uri: Option<String>,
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
    session_env: Arc<BTreeMap<String, String>>,
}

/// Validate an OpenURI target: must parse as a URL and use an allowed scheme (`http`, `https`, `mailto`).
pub fn validate_open_uri(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(anyhow!("empty or NUL-containing URI"));
    }
    let parsed = Url::parse(trimmed).with_context(|| format!("malformed URI: {trimmed}"))?;
    match parsed.scheme() {
        "http" | "https" | "mailto" => Ok(parsed),
        other => Err(anyhow!(
            "disallowed URI scheme '{other}' (allowed: http, https, mailto)"
        )),
    }
}

/// Validate and normalize a FileChooser path supplied by the agent.
/// Rejects relative paths, `..` traversal components, NUL bytes, and malformed/non-local `file://` URIs.
pub fn validate_and_normalize_file_path(raw: &str) -> Result<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(anyhow!("invalid empty or NUL-containing path"));
    }
    let path = if raw.starts_with("file://") {
        // Reject raw or percent-encoded parent-directory traversal before Url::parse normalizes it.
        let lower = raw.to_ascii_lowercase();
        if lower.contains("/../")
            || lower.ends_with("/..")
            || lower.contains("%2e%2e")
            || lower.contains("/.%2e")
            || lower.contains("%2e.")
        {
            return Err(anyhow!("file:// URI must not contain '..': {raw}"));
        }
        let url = Url::parse(raw).with_context(|| format!("malformed file:// URI: {raw}"))?;
        if url.scheme() != "file" {
            return Err(anyhow!("expected file:// URI, got {}", url.scheme()));
        }
        url.to_file_path()
            .map_err(|_| anyhow!("non-local or invalid file:// URI: {raw}"))?
    } else {
        PathBuf::from(raw)
    };

    if !path.is_absolute() {
        return Err(anyhow!("portal path must be absolute: {}", path.display()));
    }

    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                return Err(anyhow!(
                    "portal path must not contain '..': {}",
                    path.display()
                ));
            }
            Component::CurDir => continue,
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

fn extract_suggested_path(options: &HashMap<String, Value<'_>>) -> Option<String> {
    let current_name = options
        .get("current_name")
        .and_then(|v| v.downcast_ref::<String>().ok())
        .filter(|s| !s.is_empty());

    let current_folder = options.get("current_folder").and_then(|v| {
        if let Ok(bytes) = Vec::<u8>::try_from(v.clone()) {
            let trimmed = bytes.split(|&b| b == 0).next().unwrap_or(&[]);
            std::str::from_utf8(trimmed)
                .ok()
                .filter(|s| !s.is_empty())
                .map(String::from)
        } else {
            v.downcast_ref::<String>()
                .ok()
                .filter(|s| !s.is_empty())
        }
    });

    match (current_folder, current_name) {
        (Some(folder), Some(name)) => Some(Path::new(&folder).join(name).to_string_lossy().into_owned()),
        (Some(folder), None) => Some(folder),
        (None, Some(name)) => Some(name),
        (None, None) => None,
    }
}

impl PortalManager {
    /// Connect to the private session D-Bus and claim `org.freedesktop.portal.Desktop`.
    pub async fn start(
        dbus_address: &str,
        event_tx: broadcast::Sender<ServerEvent>,
        session_env: BTreeMap<String, String>,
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
        Ok(Self {
            conn,
            pending,
            session_env: Arc::new(session_env),
        })
    }

    /// Return an already-pending PortalRequest event if one is currently awaiting response.
    pub async fn first_pending_event(&self) -> Option<ServerEvent> {
        let map = self.pending.lock().await;
        map.values().next().map(|p| p.event.clone())
    }

    fn spawn_uri_handler(&self, uri: &str) -> Result<()> {
        let candidates: &[(&str, &[&str])] = &[("gio", &["open", "--"]), ("xdg-open", &[])];
        let mut last_err = None;
        for (bin, args) in candidates {
            let mut std_cmd = Command::new(bin);
            std_cmd
                .args(*args)
                .arg(uri)
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .env_remove("AT_SPI_BUS_ADDRESS")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            for (k, v) in self.session_env.iter() {
                std_cmd.env(k, v);
            }
            wayagent_launcher::session::configure_child_pdeathsig(&mut std_cmd);
            match tokio::process::Command::from(std_cmd).spawn() {
                Ok(mut child) => {
                    info!(handler = bin, %uri, "launched OpenURI handler in isolated session");
                    tokio::spawn(async move {
                        let _ = child.wait().await;
                    });
                    return Ok(());
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        Err(anyhow!(
            "failed to launch URI handler (gio/xdg-open) for {uri}: {:?}",
            last_err
        ))
    }

    /// Satisfy an intercepted portal request from an agent `RespondPortal` command.
    pub async fn respond(&self, request_id: &str, reply: PortalReply) -> Result<()> {
        let pending = {
            let mut map = self.pending.lock().await;
            map.remove(request_id)
                .ok_or_else(|| anyhow!("portal request {request_id} not found"))?
        };

        let (code, results): (u32, HashMap<String, Value<'_>>) = match (pending.kind, reply) {
            (PortalRequestKind::OpenUri, PortalReply::Accept { paths }) => {
                let target_uri = paths
                    .into_iter()
                    .next()
                    .or(pending.uri)
                    .ok_or_else(|| anyhow!("OpenURI request missing target URI"))?;
                let validated = validate_open_uri(&target_uri)?;
                if let Err(e) = self.spawn_uri_handler(validated.as_str()) {
                    warn!(%request_id, error = %e, "OpenURI handler spawn failed");
                    // Emit portal error code 2 so the caller doesn't hang
                    let _ = self
                        .conn
                        .emit_signal(
                            pending.sender.as_deref(),
                            &pending.object_path,
                            "org.freedesktop.portal.Request",
                            "Response",
                            &(2u32, HashMap::<String, Value<'_>>::new()),
                        )
                        .await;
                    let _ = self
                        .conn
                        .object_server()
                        .remove::<RequestObject, _>(&pending.object_path)
                        .await;
                    return Err(e);
                }
                (0u32, HashMap::new())
            }
            (PortalRequestKind::OpenUri, PortalReply::Cancel) => (1u32, HashMap::new()),
            (kind, PortalReply::Accept { paths }) => {
                let mut uris = Vec::with_capacity(paths.len());
                for p in paths {
                    let normalized = validate_and_normalize_file_path(&p)?;
                    if matches!(kind, PortalRequestKind::SaveFile) {
                        if let Some(parent) = normalized.parent() {
                            if !parent.as_os_str().is_empty() && !parent.exists() {
                                std::fs::create_dir_all(parent).with_context(|| {
                                    format!("create parent directory {}", parent.display())
                                })?;
                            }
                        }
                    }
                    let url = Url::from_file_path(&normalized).map_err(|_| {
                        anyhow!(
                            "failed to convert path to file:// URI: {}",
                            normalized.display()
                        )
                    })?;
                    uris.push(url.to_string());
                }
                info!(?uris, "emitting portal uris");
                let mut m = HashMap::new();
                m.insert("uris".to_string(), Value::from(uris));
                (0u32, m)
            }
            // GTK's portal response_cb does `g_variant_lookup(results, "uris", "^a&s", &uris)`
            // and then iterates `uris` unguarded — a missing key means a NULL deref and SIGSEGV.
            // Real xdg-desktop-portal always includes (empty) uris, even on cancel. Match that.
            (_, PortalReply::Cancel) => {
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
        let suggested_path = extract_suggested_path(options);
        let multiple = options
            .get("multiple")
            .and_then(|v| v.downcast_ref::<bool>().ok())
            .unwrap_or(false);

        let req_obj = RequestObject {
            request_id: request_id.clone(),
            object_path: object_path.clone(),
            conn: conn.clone(),
            pending: self.pending.clone(),
        };
        conn.object_server()
            .at(&object_path, req_obj)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("register RequestObject: {e}")))?;

        let ev = ServerEvent::PortalRequest {
            request_id: request_id.clone(),
            kind: kind.clone(),
            title,
            filters: vec![],
            suggested_path,
            uri: uri.clone(),
            multiple,
        };

        self.pending.lock().await.insert(
            request_id.clone(),
            PendingPortal {
                object_path: object_path.clone(),
                sender: sender.map(|s| s.to_string()),
                kind,
                uri,
                event: ev.clone(),
            },
        );
        let tx = self.event_tx.clone();
        let pending_ref = self.pending.clone();
        let req_id_bg = request_id.clone();
        // Yield briefly so the D-Bus method reply (ObjectPath) reaches the client
        // before any fast RespondPortal emits the Request::Response signal.
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            if pending_ref.lock().await.contains_key(&req_id_bg) {
                let _ = tx.send(ev);
            }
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

    // The specification spells it in lower case, and Chromium looks for that.
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        3
    }
}

struct OpenUriIface {
    handler: PortalRequestHandler,
}

#[interface(name = "org.freedesktop.portal.OpenURI")]
impl OpenUriIface {
    #[zbus(name = "OpenURI")]
    async fn open_uri(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &Connection,
        _parent_window: &str,
        uri: &str,
        options: HashMap<String, Value<'_>>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let validated = validate_open_uri(uri)
            .map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))?;
        let sender = hdr.sender().map(|s| s.as_str());
        self.handler
            .register_request(
                conn,
                sender,
                &options,
                PortalRequestKind::OpenUri,
                "OpenURI".to_string(),
                Some(validated.to_string()),
            )
            .await
    }

    // The specification spells it in lower case, and Chromium looks for that.
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        3
    }
}

struct RequestObject {
    request_id: String,
    object_path: OwnedObjectPath,
    conn: Connection,
    pending: Arc<Mutex<HashMap<String, PendingPortal>>>,
}

#[interface(name = "org.freedesktop.portal.Request")]
impl RequestObject {
    async fn close(&self) -> zbus::fdo::Result<()> {
        {
            let mut map = self.pending.lock().await;
            map.remove(&self.request_id);
        }
        let _ = self
            .conn
            .object_server()
            .remove::<RequestObject, _>(&self.object_path)
            .await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_uri_validates_scheme_and_format() {
        assert!(validate_open_uri("https://example.com/path?a=1").is_ok());
        assert!(validate_open_uri("http://localhost:8080/").is_ok());
        assert!(validate_open_uri("mailto:user@example.com").is_ok());
        assert!(validate_open_uri("file:///etc/passwd").is_err());
        assert!(validate_open_uri("javascript:alert(1)").is_err());
        assert!(validate_open_uri("not-a-uri").is_err());
        assert!(validate_open_uri("").is_err());
    }

    #[test]
    fn file_path_validation_rejects_traversal_and_relative() {
        assert_eq!(
            validate_and_normalize_file_path("/tmp/out.txt").unwrap(),
            PathBuf::from("/tmp/out.txt")
        );
        assert_eq!(
            validate_and_normalize_file_path("file:///tmp/out.txt").unwrap(),
            PathBuf::from("/tmp/out.txt")
        );
        assert!(validate_and_normalize_file_path("relative/path.txt").is_err());
        assert!(validate_and_normalize_file_path("/tmp/../etc/passwd").is_err());
        assert!(validate_and_normalize_file_path("file:///tmp/../etc/passwd").is_err());
        assert!(validate_and_normalize_file_path("file://evil.host/etc/passwd").is_err());
    }

    #[test]
    fn suggested_path_combines_current_folder_and_current_name() {
        let mut opts = HashMap::new();
        opts.insert("current_folder".to_string(), Value::from(b"/tmp/dir\0".to_vec()));
        opts.insert("current_name".to_string(), Value::from("report.pdf".to_string()));
        assert_eq!(
            extract_suggested_path(&opts).as_deref(),
            Some("/tmp/dir/report.pdf")
        );

        opts.remove("current_folder");
        assert_eq!(extract_suggested_path(&opts).as_deref(), Some("report.pdf"));
    }
}
