use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use atspi::proxy::accessible::AccessibleProxy;
use atspi::proxy::action::ActionProxy;
use atspi::proxy::component::ComponentProxy;
use atspi::proxy::editable_text::EditableTextProxy;
use atspi::proxy::text::TextProxy;
use atspi::{CoordType, Interface, Role, State};
use tokio::sync::RwLock;
use tracing::{debug, info};
use wayagent_proto::{A11yNode, A11yTree, Rect};
use zbus::Connection;

const MAX_DEPTH: usize = 24;
const MAX_NODES: usize = 1000;

#[derive(Debug, Clone)]
pub struct ResolvedRef {
    pub window_id: String,
    pub pid: u32,
    pub bus_name: String,
    pub object_path: String,
    pub bbox: Option<Rect>,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum ClickRefOutcome {
    ExecutedSemantically,
    FallbackClickPos(i32, i32),
}

#[derive(Clone)]
pub struct A11yBridge {
    conn: Connection,
    locked_pids: Arc<RwLock<HashSet<u32>>>,
    ref_table: Arc<RwLock<HashMap<(String, String), ResolvedRef>>>,
    last_hashes: Arc<RwLock<HashMap<String, String>>>,
}

impl A11yBridge {
    /// Connect to the private AT-SPI2 bus (`AT_SPI_BUS_ADDRESS`).
    pub async fn connect(at_spi_address: &str) -> Result<Self> {
        let conn = zbus::connection::Builder::address(at_spi_address)?
            .build()
            .await
            .context("connect to private AT-SPI2 bus")?;
        info!(address = %at_spi_address, "wayagent-a11y connected to AT-SPI2 bus");
        Ok(Self {
            conn,
            locked_pids: Arc::new(RwLock::new(HashSet::new())),
            ref_table: Arc::new(RwLock::new(HashMap::new())),
            last_hashes: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    pub async fn lock_pid(&self, pid: u32) {
        self.locked_pids.write().await.insert(pid);
    }

    pub async fn unlock_pid(&self, pid: u32) {
        self.locked_pids.write().await.remove(&pid);
    }

    pub async fn is_pid_locked(&self, pid: u32) -> bool {
        self.locked_pids.read().await.contains(&pid)
    }

    /// Crawl the AT-SPI2 tree for a specific window's PID, prune empty layout boxes,
    /// compute a Blake3 structural hash, and serialize to compact text.
    #[allow(clippy::too_many_arguments)]
    pub async fn crawl_window(
        &self,
        window_id: &str,
        pid: u32,
        app_id: &str,
        title: &str,
        width: i32,
        height: i32,
        state_rev: u64,
        include_bboxes: bool,
    ) -> Result<(A11yTree, bool)> {
        if self.is_pid_locked(pid).await {
            return Err(anyhow!("pid {pid} is behind privacy curtain"));
        }

        let dbus = zbus::fdo::DBusProxy::new(&self.conn).await?;
        let root = AccessibleProxy::builder(&self.conn)
            .destination("org.a11y.atspi.Registry")?
            .path("/org/a11y/atspi/accessible/root")?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;

        let children = root.get_children().await.unwrap_or_default();
        let mut target_app: Option<(String, String)> = None;

        for child in children {
            let Some(unique) = child.name() else {
                continue;
            };
            let bus_name = unique.to_string();
            let obj_path = child.path().to_string();
            if let Ok(bus_name_typed) = zbus::names::BusName::try_from(bus_name.as_str()) {
                if let Ok(app_pid) = dbus.get_connection_unix_process_id(bus_name_typed).await {
                    if app_pid == pid {
                        target_app = Some((bus_name, obj_path));
                        break;
                    }
                }
            }
        }

        let mut counter = 0usize;
        let mut new_refs: HashMap<(String, String), ResolvedRef> = HashMap::new();
        let nodes = if let Some((bus_name, obj_path)) = target_app {
            // If the application has multiple top-level frames/dialogs, match the one
            // corresponding to this window's title so refs and trees stay per-window.
            let target_roots = self
                .select_window_roots(&bus_name, &obj_path, title)
                .await;
            let mut all_nodes = Vec::new();
            for (r_bus, r_path) in target_roots {
                let mut sub = self
                    .walk_node(
                        window_id,
                        pid,
                        &r_bus,
                        &r_path,
                        0,
                        include_bboxes,
                        &mut counter,
                        &mut new_refs,
                    )
                    .await;
                all_nodes.append(&mut sub);
            }
            all_nodes
        } else {
            Vec::new()
        };

        // Update ref table for this window
        {
            let mut table = self.ref_table.write().await;
            table.retain(|(wid, _), _| wid != window_id);
            table.extend(new_refs);
        }

        let mut hasher = blake3::Hasher::new();
        hash_nodes(&nodes, &mut hasher);
        let hash = hasher.finalize().to_hex().to_string();

        let changed = {
            let mut hashes = self.last_hashes.write().await;
            let prev = hashes.insert(window_id.to_string(), hash.clone());
            prev.as_deref() != Some(hash.as_str())
        };

        let mut compact = format!(
            "# rev={state_rev} win={window_id} app=\"{app_id}\" title=\"{title}\" size={width}x{height}\n"
        );
        format_nodes(&nodes, 0, &mut compact);

        let tree = A11yTree {
            state_rev,
            window_id: window_id.to_string(),
            app_id: app_id.to_string(),
            title: title.to_string(),
            width,
            height,
            hash,
            compact_text: compact,
            node_count: counter,
            nodes,
        };
        Ok((tree, changed))
    }

    /// Select the top-level AT-SPI frame(s) belonging to a specific window of an application.
    async fn select_window_roots(
        &self,
        app_bus: &str,
        app_path: &str,
        title: &str,
    ) -> Vec<(String, String)> {
        let Ok(proxy) = AccessibleProxy::builder(&self.conn)
            .destination(app_bus)
            .and_then(|b| b.path(app_path))
            .map(|b| b.cache_properties(zbus::proxy::CacheProperties::No).build())
        else {
            return vec![(app_bus.to_string(), app_path.to_string())];
        };
        let Ok(proxy) = proxy.await else {
            return vec![(app_bus.to_string(), app_path.to_string())];
        };

        let children = proxy.get_children().await.unwrap_or_default();
        if children.len() <= 1 || title.is_empty() {
            return vec![(app_bus.to_string(), app_path.to_string())];
        }

        let mut exact_matches = Vec::new();
        let mut partial_matches = Vec::new();
        let title_lower = title.to_ascii_lowercase();

        for ch in &children {
            let child_bus = ch.name().map(|n| n.as_str()).unwrap_or(app_bus);
            let child_path = ch.path().as_str();
            if let Ok(Ok(cp)) = AccessibleProxy::builder(&self.conn)
                .destination(child_bus)
                .and_then(|b| b.path(child_path))
                .map(|b| b.cache_properties(zbus::proxy::CacheProperties::No).build())
                .map(|fut| Ok::<_, zbus::Error>(fut))
            {
                if let Ok(cp) = cp.await {
                    let ch_name = cp.name().await.unwrap_or_default();
                    if ch_name == title {
                        exact_matches.push((child_bus.to_string(), child_path.to_string()));
                    } else if !ch_name.is_empty()
                        && (ch_name.to_ascii_lowercase().contains(&title_lower)
                            || title_lower.contains(&ch_name.to_ascii_lowercase()))
                    {
                        partial_matches.push((child_bus.to_string(), child_path.to_string()));
                    }
                }
            }
        }

        if !exact_matches.is_empty() {
            exact_matches
        } else if !partial_matches.is_empty() {
            partial_matches
        } else {
            vec![(app_bus.to_string(), app_path.to_string())]
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_node<'a>(
        &'a self,
        window_id: &'a str,
        pid: u32,
        bus_name: &'a str,
        object_path: &'a str,
        depth: usize,
        include_bboxes: bool,
        counter: &'a mut usize,
        refs: &'a mut HashMap<(String, String), ResolvedRef>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<A11yNode>> + Send + 'a>> {
        Box::pin(async move {
            if depth > MAX_DEPTH || *counter >= MAX_NODES {
                return Vec::new();
            }

            let Ok(proxy) = AccessibleProxy::builder(&self.conn)
                .destination(bus_name)
                .and_then(|b| b.path(object_path))
                .map(|b| b.cache_properties(zbus::proxy::CacheProperties::No).build())
            else {
                return Vec::new();
            };
            let Ok(proxy) = proxy.await else {
                return Vec::new();
            };

            let role = proxy.get_role().await.unwrap_or(Role::Invalid);
            let name = proxy.name().await.unwrap_or_default();
            let state_set = proxy.get_state().await.unwrap_or_default();
            let interfaces = proxy.get_interfaces().await.unwrap_or_default();
            let children_refs = proxy.get_children().await.unwrap_or_default();

            let mut states = Vec::new();
            for (st, label) in [
                (State::Focused, "focused"),
                (State::Enabled, "enabled"),
                (State::Checked, "checked"),
                (State::Selected, "selected"),
                (State::Editable, "editable"),
                (State::Expanded, "expanded"),
            ] {
                if state_set.contains(st) {
                    states.push(label.to_string());
                }
            }

            // Query actions only when the accessible advertises org.a11y.atspi.Action
            // (avoids ATK_IS_ACTION CRITICAL spam on GTK3 widgets).
            let actions: Vec<String> = if interfaces.contains(Interface::Action) {
                if let Ok(act_builder) = ActionProxy::builder(&self.conn)
                    .destination(bus_name)
                    .and_then(|b| b.path(object_path))
                {
                    if let Ok(act_proxy) = act_builder
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build()
                        .await
                    {
                        act_proxy
                            .get_actions()
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|a| a.name)
                            .collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

            // Query text length (never leak password contents)
            let value_len = if interfaces.contains(Interface::Text)
                && matches!(
                    role,
                    Role::Text
                        | Role::Entry
                        | Role::PasswordText
                        | Role::DocumentText
                        | Role::SpinButton
                ) {
                if let Ok(tb) = TextProxy::builder(&self.conn)
                    .destination(bus_name)
                    .and_then(|b| b.path(object_path))
                {
                    if let Ok(tp) = tb
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build()
                        .await
                    {
                        tp.character_count().await.ok().map(|n| n.max(0) as usize)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            // Recurse into children first
            let mut child_nodes = Vec::new();
            for ch in children_refs {
                let child_bus = ch.name().map(|n| n.as_str()).unwrap_or(bus_name);
                let mut sub = self
                    .walk_node(
                        window_id,
                        pid,
                        child_bus,
                        ch.path().as_str(),
                        depth + 1,
                        include_bboxes,
                        counter,
                        refs,
                    )
                    .await;
                child_nodes.append(&mut sub);
            }

            // Prune anonymous layout containers
            let is_layout_box = matches!(
                role,
                Role::Application
                    | Role::Panel
                    | Role::Filler
                    | Role::Section
                    | Role::Grouping
                    | Role::ScrollPane
                    | Role::Viewport
                    | Role::Frame
                    | Role::Window
                    | Role::Unknown
            );
            if is_layout_box && name.trim().is_empty() && actions.is_empty() && value_len.is_none()
            {
                return child_nodes;
            }

            // Query bounding box if requested or if node is interactive
            let bbox = if interfaces.contains(Interface::Component)
                && (include_bboxes || !actions.is_empty() || value_len.is_some())
            {
                if let Ok(cb) = ComponentProxy::builder(&self.conn)
                    .destination(bus_name)
                    .and_then(|b| b.path(object_path))
                {
                    if let Ok(cp) = cb
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build()
                        .await
                    {
                        cp.get_extents(CoordType::Window)
                            .await
                            .ok()
                            .and_then(|(x, y, w, h)| {
                                // Filter out ATK's INT32_MIN sentinel and empty/negative extents.
                                if x == i32::MIN || y == i32::MIN || w <= 0 || h <= 0 {
                                    None
                                } else {
                                    Some(Rect {
                                        x,
                                        y,
                                        width: w,
                                        height: h,
                                    })
                                }
                            })
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            *counter += 1;
            let ref_id = format!("r{}", *counter);
            refs.insert(
                (window_id.to_string(), ref_id.clone()),
                ResolvedRef {
                    window_id: window_id.to_string(),
                    pid,
                    bus_name: bus_name.to_string(),
                    object_path: object_path.to_string(),
                    bbox,
                    actions: actions.clone(),
                },
            );

            vec![A11yNode {
                ref_id,
                role: role_to_snake(role),
                name,
                states,
                value_len,
                bbox: if include_bboxes { bbox } else { None },
                actions,
                children: child_nodes,
            }]
        })
    }

    /// Execute a semantic click (`Action::DoAction`) on `ref_id` within `window_id`,
    /// or return its bbox center for pointer fallback.
    pub async fn click_ref(&self, window_id: &str, ref_id: &str) -> Result<ClickRefOutcome> {
        let resolved = self
            .ref_table
            .read()
            .await
            .get(&(window_id.to_string(), ref_id.to_string()))
            .cloned()
            .ok_or_else(|| anyhow!("ref_id {ref_id} not found in window {window_id}"))?;

        if self.is_pid_locked(resolved.pid).await {
            return Err(anyhow!("ref_id {ref_id} is behind privacy curtain"));
        }

        if let Ok(builder) = ActionProxy::builder(&self.conn)
            .destination(resolved.bus_name.as_str())
            .and_then(|b| b.path(resolved.object_path.as_str()))
        {
            if let Ok(act_proxy) = builder.build().await {
                if let Ok(actions) = act_proxy.get_actions().await {
                    let chosen_idx = actions
                        .iter()
                        .position(|a| {
                            let n = a.name.to_ascii_lowercase();
                            n.contains("click") || n.contains("activate") || n.contains("press")
                        })
                        .or_else(|| if !actions.is_empty() { Some(0) } else { None });

                    if let Some(idx) = chosen_idx {
                        if let Ok(true) = act_proxy.do_action(idx as i32).await {
                            debug!(%ref_id, idx, "executed semantic AT-SPI2 DoAction");
                            return Ok(ClickRefOutcome::ExecutedSemantically);
                        }
                    }
                }
            }
        }

        if let Some(bbox) = resolved.bbox {
            let (cx, cy) = bbox.center();
            return Ok(ClickRefOutcome::FallbackClickPos(cx, cy));
        }

        Err(anyhow!(
            "ref_id {ref_id} supports no semantic action and has no bbox"
        ))
    }

    /// Execute semantic text replacement via `EditableText::SetTextContents`.
    /// Returns `Ok(true)` if executed semantically, `Ok(false)` to fall back to compositor typing.
    pub async fn type_text_ref(&self, window_id: &str, ref_id: &str, text: &str) -> Result<bool> {
        let resolved = self
            .ref_table
            .read()
            .await
            .get(&(window_id.to_string(), ref_id.to_string()))
            .cloned()
            .ok_or_else(|| anyhow!("ref_id {ref_id} not found in window {window_id}"))?;

        if self.is_pid_locked(resolved.pid).await {
            return Err(anyhow!("ref_id {ref_id} is behind privacy curtain"));
        }

        if let Ok(cb) = ComponentProxy::builder(&self.conn)
            .destination(resolved.bus_name.as_str())
            .and_then(|b| b.path(resolved.object_path.as_str()))
        {
            if let Ok(cp) = cb.build().await {
                let _ = cp.grab_focus().await;
            }
        }

        if let Ok(eb) = EditableTextProxy::builder(&self.conn)
            .destination(resolved.bus_name.as_str())
            .and_then(|b| b.path(resolved.object_path.as_str()))
        {
            if let Ok(ep) = eb.build().await {
                if let Ok(true) = ep.set_text_contents(text).await {
                    debug!(%ref_id, len = text.len(), "executed semantic EditableText::SetTextContents");
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub async fn ref_bbox(&self, window_id: &str, ref_id: &str) -> Option<Rect> {
        self.ref_table
            .read()
            .await
            .get(&(window_id.to_string(), ref_id.to_string()))
            .and_then(|r| r.bbox)
    }
}

fn role_to_snake(role: Role) -> String {
    let dbg = format!("{role:?}");
    let mut out = String::with_capacity(dbg.len() + 4);
    for (i, ch) in dbg.chars().enumerate() {
        if ch.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn hash_nodes(nodes: &[A11yNode], hasher: &mut blake3::Hasher) {
    for n in nodes {
        hasher.update(n.role.as_bytes());
        hasher.update(b"\0");
        hasher.update(n.name.as_bytes());
        hasher.update(b"\0");
        for st in &n.states {
            hasher.update(st.as_bytes());
            hasher.update(b",");
        }
        if let Some(len) = n.value_len {
            hasher.update(b"len=");
            hasher.update(&len.to_le_bytes());
        }
        hasher.update(b"[");
        hash_nodes(&n.children, hasher);
        hasher.update(b"]");
    }
}

fn format_nodes(nodes: &[A11yNode], indent: usize, out: &mut String) {
    for n in nodes {
        for _ in 0..indent {
            out.push_str("  ");
        }
        out.push_str(&format!("[{}] {}", n.ref_id, n.role));
        if !n.name.is_empty() {
            out.push_str(&format!(" \"{}\"", n.name.replace('"', "\\\"")));
        }
        for st in &n.states {
            out.push(' ');
            out.push_str(st);
        }
        if let Some(len) = n.value_len {
            out.push_str(&format!(" value_len={len}"));
        }
        if let Some(b) = n.bbox {
            out.push_str(&format!(" bbox={},{},{},{}", b.x, b.y, b.width, b.height));
        }
        out.push('\n');
        format_nodes(&n.children, indent + 1, out);
    }
}
