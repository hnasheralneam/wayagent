use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use atspi::proxy::accessible::AccessibleProxy;
use atspi::proxy::action::ActionProxy;
use atspi::proxy::application::ApplicationProxy;
use atspi::proxy::component::ComponentProxy;
use atspi::proxy::editable_text::EditableTextProxy;
use atspi::proxy::table::TableProxy;
use atspi::proxy::text::TextProxy;
use atspi::{CoordType, Interface, RelationType, Role, State};
use futures_util::StreamExt;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};
use wayagent_proto::{A11yNode, A11yTree, Modifier, Rect};
use zbus::Connection;

/// Web pages nest deeply, and WebKitGTK only starts them some 20 levels down.
const MAX_DEPTH: usize = 100;
const MAX_NODES: usize = 1000;
const MAX_VISITED_NODES: usize = 4000;
/// Children listed per node, and the count beyond which asking for the list is unsafe.
const MAX_CHILDREN: usize = 500;
/// Longest text field contents shown to agents, in characters.
const MAX_VALUE_CHARS: usize = 200;
const MAX_ACTIONS: i32 = 10;
const MAX_TOOLTIP_CHARS: usize = 100;
/// Longest plain text of a web page element, in characters.
const MAX_TEXT_CHARS: usize = 400;
const TYPING_LAND_LIMIT: std::time::Duration = std::time::Duration::from_millis(400);
/// A maximised spreadsheet window shows several hundred cells.
const MAX_CELLS: usize = 1500;
const MAX_PAGE_CHARS: usize = 4000;
/// How much of the end of a terminal is shown, in characters.
const MAX_TERMINAL_CHARS: usize = 2000;
/// Web pages with more elements than this are listed only as far as they are on screen.
const MAX_WHOLE_PAGE_NODES: usize = 400;
const LONG_PAGE_NOTE: &str = "[long page: only what is on screen is listed. Scroll to see the rest]\n";
/// How long applications take to scroll an element into view.
const SCROLL_DELAY: Duration = Duration::from_millis(150);
const SCROLL_CHECKS: usize = 10;
/// More indistinguishable siblings than this are counted instead of listed.
const MAX_BLANK_ITEMS: usize = 12;
const MAX_LISTABLE_CHILDREN: usize = 10_000;
const CRAWL_CONCURRENCY: usize = 16;
const NODE_TIMEOUT: Duration = Duration::from_secs(2);
const CRAWL_TIMEOUT: Duration = Duration::from_secs(8);
/// An application that takes this long to list its windows is not going to answer.
const APP_TIMEOUT: Duration = Duration::from_secs(4);
const NOT_ANSWERING: &str = "[not listed: this application does not answer accessibility requests, \
usually because it is busy or a dialog just opened. Work from desktop_snapshot with click_pos, \
type_text without ref_id and press_key; closing the dialog brings this list back.]\n";

/// Bus name and object path of an accessible.
type ObjectId = (String, String);

/// Build an uncached proxy for `$id`, or `None` if its address is invalid.
macro_rules! proxy {
    ($bridge:expr, $proxy:ident, $id:expr) => {
        async {
            $proxy::builder(&$bridge.conn)
                .destination($id.0.as_str())
                .ok()?
                .path($id.1.as_str())
                .ok()?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .ok()
        }
        .await
    };
}

/// The atspi crate accepts only unique bus names here. WebKit refers to the process that
/// draws the page by a well-known one, and the whole list would be lost.
async fn children_of(proxy: &AccessibleProxy<'_>) -> Vec<ObjectId> {
    let children: Vec<(String, zbus::zvariant::OwnedObjectPath)> =
        proxy.inner().call("GetChildren", &()).await.unwrap_or_default();
    let own_bus = proxy.inner().destination();
    children
        .into_iter()
        .filter(|(_, path)| path.as_str() != "/org/a11y/atspi/null")
        .map(|(bus, path)| {
            let bus = if bus.is_empty() { own_bus.to_string() } else { bus };
            (bus, path.to_string())
        })
        .collect()
}

/// One accessible as fetched, before pruning. `children` indexes into the fetched list.
struct RawNode {
    id: ObjectId,
    role: Role,
    name: String,
    states: Vec<String>,
    value_len: Option<usize>,
    value: Option<String>,
    showing: bool,
    /// Inside a visible scroll area, so off-screen content can be scrolled to.
    scrolls: bool,
    /// Part of a web page.
    web: bool,
    /// Outer container of content from another process, taken to be showing.
    embedded: bool,
    bbox: Option<Rect>,
    actions: Vec<String>,
    omitted_children: Option<usize>,
    /// Set for a table whose children are its cells, row by row.
    columns: Option<usize>,
    child_ids: Vec<ObjectId>,
    children: Vec<usize>,
}

struct CrawlState {
    emitted: usize,
    next_seq: usize,
    existing_ids: HashMap<(String, String), String>,
    seen_ids: HashMap<(String, String), String>,
    refs: HashMap<(String, String), ResolvedRef>,
}

impl CrawlState {
    fn alloc_ref_id(&mut self, bus_name: &str, object_path: &str) -> String {
        let key = (bus_name.to_string(), object_path.to_string());
        if let Some(existing) = self.seen_ids.get(&key) {
            return existing.clone();
        }
        let ref_id = if let Some(prev) = self.existing_ids.get(&key) {
            prev.clone()
        } else {
            self.next_seq += 1;
            format!("r{}", self.next_seq)
        };
        self.seen_ids.insert(key, ref_id.clone());
        ref_id
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedRef {
    pub window_id: String,
    pub pid: u32,
    pub bus_name: String,
    pub object_path: String,
    pub bbox: Option<Rect>,
    pub actions: Vec<String>,
    pub is_text: bool,
    /// A visible button whose position can be relied on.
    pub is_plain_button: bool,
    /// A paragraph of a document that is being edited.
    pub is_prose: bool,
    /// A spreadsheet: typing goes to its active cell.
    pub is_sheet: bool,
    /// Size of the window.
    pub canvas: (i32, i32),
}

#[derive(Debug, Clone)]
pub enum ClickRefOutcome {
    ExecutedSemantically,
    FallbackClickPos(i32, i32),
    /// Press this shortcut of the item instead.
    PressShortcut(String, Vec<Modifier>),
    /// Move this far down (or up) an open list, then confirm.
    PickOption(i32),
}

/// A dialog can be larger than the screen. Its buttons outside are pressed by key; they have
/// been given the focus by [`A11yBridge::leave_text_field`].
fn click_or_press(node: &ResolvedRef, x: i32, y: i32) -> ClickRefOutcome {
    let (width, height) = node.canvas;
    if node.is_plain_button && !((0..width).contains(&x) && (0..height).contains(&y)) {
        return ClickRefOutcome::PressShortcut("space".into(), Vec::new());
    }
    ClickRefOutcome::FallbackClickPos(x, y)
}

#[derive(Clone)]
pub struct A11yBridge {
    conn: Connection,
    locked_pids: Arc<RwLock<HashSet<u32>>>,
    ref_table: Arc<RwLock<HashMap<(String, String), ResolvedRef>>>,
    identity_to_ref: Arc<RwLock<HashMap<(String, String, String), String>>>,
    next_ref_seq: Arc<RwLock<HashMap<String, usize>>>,
    last_hashes: Arc<RwLock<HashMap<String, String>>>,
    /// Serializes crawls of one window so concurrent callers cannot hand out clashing refs.
    crawl_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// Where the window shows the content of processes that draw into it, by bus name.
    embedded_origins: Arc<RwLock<HashMap<String, (i32, i32)>>>,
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
            identity_to_ref: Arc::new(RwLock::new(HashMap::new())),
            next_ref_seq: Arc::new(RwLock::new(HashMap::new())),
            last_hashes: Arc::new(RwLock::new(HashMap::new())),
            crawl_locks: Arc::default(),
            embedded_origins: Arc::default(),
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
        let window_lock = self
            .crawl_locks
            .lock()
            .await
            .entry(window_id.to_string())
            .or_default()
            .clone();
        let _crawling = window_lock.lock().await;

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

        let children = children_of(&root).await;
        let mut target_app: Option<(String, String)> = None;

        for child in children {
            let (bus_name, obj_path) = child;
            if let Ok(bus_name_typed) = zbus::names::BusName::try_from(bus_name.as_str()) {
                if let Ok(app_pid) = dbus.get_connection_unix_process_id(bus_name_typed).await {
                    if app_pid == pid {
                        target_app = Some((bus_name, obj_path));
                        break;
                    }
                }
            }
        }

        let existing_ids: HashMap<(String, String), String> = {
            let map = self.identity_to_ref.read().await;
            map.iter()
                .filter(|((wid, _, _), _)| wid == window_id)
                .map(|((_, bus, path), rid)| ((bus.clone(), path.clone()), rid.clone()))
                .collect()
        };
        let next_seq = self
            .next_ref_seq
            .read()
            .await
            .get(window_id)
            .copied()
            .unwrap_or(0);

        let mut crawl = CrawlState {
            emitted: 0,
            next_seq,
            existing_ids,
            seen_ids: HashMap::new(),
            refs: HashMap::new(),
        };

        let mut long_page = false;
        let nodes = if let Some((bus_name, obj_path)) = target_app {
            // If the application has multiple top-level frames/dialogs, match the one
            // corresponding to this window's title so refs and trees stay per-window.
            let roots = self.select_window_roots(&bus_name, &obj_path, title);
            let Ok(roots) = tokio::time::timeout(APP_TIMEOUT, roots).await else {
                warn!(%window_id, pid, "application does not answer accessibility requests");
                return Ok((
                    A11yTree {
                        state_rev,
                        window_id: window_id.to_string(),
                        app_id: app_id.to_string(),
                        title: title.to_string(),
                        width,
                        height,
                        hash: String::new(),
                        compact_text: NOT_ANSWERING.to_string(),
                        node_count: 0,
                        nodes: Vec::new(),
                    },
                    false,
                ));
            };
            let mut raw = self.fetch_nodes(roots.clone(), include_bboxes).await;
            long_page = limit_to_screen(&mut raw);
            build_tree(&mut raw, &roots, window_id, pid, (width, height), include_bboxes, &mut crawl)
        } else {
            Vec::new()
        };

        // Compute Blake3 structural hash including object identity, bbox, and actions
        let mut hasher = blake3::Hasher::new();
        hash_nodes(&nodes, window_id, &crawl.refs, &mut hasher);
        let hash = hasher.finalize().to_hex().to_string();

        // Update ref table and identity mappings for this window (monotonic, no stale reuse)
        {
            let mut seqs = self.next_ref_seq.write().await;
            let entry = seqs.entry(window_id.to_string()).or_insert(0);
            if crawl.next_seq > *entry {
                *entry = crawl.next_seq;
            }
        }
        {
            let mut id_map = self.identity_to_ref.write().await;
            id_map.retain(|(wid, _, _), _| wid != window_id);
            for ((bus, path), rid) in crawl.seen_ids {
                id_map.insert((window_id.to_string(), bus, path), rid);
            }
        }
        {
            let mut table = self.ref_table.write().await;
            table.retain(|(wid, _), _| wid != window_id);
            table.extend(crawl.refs);
        }

        let changed = {
            let mut hashes = self.last_hashes.write().await;
            let prev = hashes.insert(window_id.to_string(), hash.clone());
            prev.as_deref() != Some(hash.as_str())
        };

        let mut compact = format!(
            "# rev={state_rev} win={window_id} app=\"{app_id}\" title=\"{title}\" size={width}x{height}\n"
        );
        if long_page {
            compact.push_str(LONG_PAGE_NOTE);
        }
        format_nodes(&nodes, 0, false, &mut compact);

        let tree = A11yTree {
            state_rev,
            window_id: window_id.to_string(),
            app_id: app_id.to_string(),
            title: title.to_string(),
            width,
            height,
            hash,
            compact_text: compact,
            node_count: crawl.emitted,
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

        let children = children_of(&proxy).await;
        if children.len() <= 1 {
            return vec![(app_bus.to_string(), app_path.to_string())];
        }

        let mut exact_matches = Vec::new();
        let mut partial_matches = Vec::new();
        let title_lower = title.to_ascii_lowercase();

        for ch in &children {
            let (child_bus, child_path) = (ch.0.as_str(), ch.1.as_str());
            if let Ok(Ok(cp)) = AccessibleProxy::builder(&self.conn)
                .destination(child_bus)
                .and_then(|b| b.path(child_path))
                .map(|b| b.cache_properties(zbus::proxy::CacheProperties::No).build())
                .map(|fut| Ok::<_, zbus::Error>(fut))
            {
                if let Ok(cp) = cp.await {
                    let ch_name = cp.name().await.unwrap_or_default();
                    if title.is_empty() {
                        // Questions often have no title, neither here nor as a window.
                        let role = cp.get_role().await;
                        if ch_name.is_empty() && matches!(role, Ok(Role::Dialog | Role::Alert)) {
                            exact_matches.push((child_bus.to_string(), child_path.to_string()));
                        }
                    } else if ch_name == title {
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

    /// Fetch the subtrees under `roots` breadth-first, several nodes at a time.
    /// Stops at the depth, node and time limits, so shallow nodes always win.
    async fn fetch_nodes(&self, roots: Vec<ObjectId>, include_bboxes: bool) -> Vec<RawNode> {
        let deadline = tokio::time::Instant::now() + CRAWL_TIMEOUT;
        let mut nodes: Vec<RawNode> = Vec::new();
        let mut seen: HashSet<ObjectId> = roots.iter().cloned().collect();
        // Parent, whether another process than the parent's draws it, and address.
        let mut level: Vec<(Option<usize>, bool, ObjectId)> =
            roots.into_iter().map(|id| (None, false, id)).collect();

        let mut listed_of_page = 0;
        for _ in 0..=MAX_DEPTH {
            level.truncate(MAX_VISITED_NODES.saturating_sub(nodes.len()));
            if level.is_empty() {
                break;
            }
            let mut fetched = futures_util::stream::iter(level)
                .map(|(parent, crosses, id)| async move {
                    let node = self.fetch_node(&id, crosses, include_bboxes);
                    let node = tokio::time::timeout(NODE_TIMEOUT, node).await.ok().flatten();
                    (parent, node)
                })
                .buffered(CRAWL_CONCURRENCY);
            let mut next = Vec::new();
            while let Ok(Some((parent, node))) =
                tokio::time::timeout_at(deadline, fetched.next()).await
            {
                let Some(mut node) = node else { continue };
                let index = nodes.len();
                // Submenus of closed menus can be most of an application's tree and push
                // its visible controls over the node limit. They appear once opened.
                let parent_node = parent.map(|p: usize| &nodes[p]);
                if let Some(p) = parent_node {
                    let crosses = node.id.0 != p.id.0;
                    if crosses && p.showing {
                        self.locate_embedded(&mut node, p).await;
                    }
                    // The outer containers of a WebKit page do not say that they are showing.
                    node.embedded = p.showing && !node.showing && (crosses || p.embedded);
                    node.showing |= node.embedded;
                }
                let in_menu = parent_node.is_some_and(|p| p.role == Role::Menu);
                // A showing scroll area makes its whole content worth listing.
                node.web = parent_node.is_some_and(|p| p.web)
                    || (node.showing && matches!(node.role, Role::DocumentWeb | Role::DocumentFrame));
                node.scrolls = node.web
                    || parent_node.is_some_and(|p| p.scrolls)
                    || (node.showing && matches!(node.role, Role::ScrollPane | Role::Viewport));
                if parent_node.is_some_and(|p| is_hidden_child(&node, p)) {
                    continue;
                }
                if node.role == Role::Menu && in_menu && !node.showing && !node.child_ids.is_empty() {
                    node.omitted_children = Some(node.child_ids.len());
                    node.child_ids.clear();
                }
                // The rest of a long page will not be listed, and asking for it takes long.
                listed_of_page += usize::from(node.web && !is_layout_box(&node));
                if node.web && !node.showing && listed_of_page > MAX_WHOLE_PAGE_NODES {
                    node.child_ids.clear();
                }
                for child in &node.child_ids {
                    if seen.insert(child.clone()) {
                        next.push((Some(index), child.0 != node.id.0, child.clone()));
                    }
                }
                if let Some(parent) = parent {
                    nodes[parent].children.push(index);
                }
                nodes.push(node);
            }
            if tokio::time::Instant::now() >= deadline {
                warn!(nodes = nodes.len(), "accessibility crawl hit its time limit; tree is partial");
                break;
            }
            level = next;
        }
        self.drop_unseen_menu_bars(&mut nodes).await;
        nodes
    }

    /// LibreOffice also lists the menu bar that GTK's replaces. It has no height, its entries
    /// do nothing, and it makes their names ambiguous.
    async fn drop_unseen_menu_bars(&self, nodes: &mut [RawNode]) {
        let bars: Vec<usize> = (0..nodes.len()).filter(|&i| nodes[i].role == Role::MenuBar).collect();
        if bars.len() < 2 {
            return;
        }
        let mut unseen = Vec::new();
        for &bar in &bars {
            if self.reported_extents(&nodes[bar].id).await.is_none() {
                unseen.push(bar);
            }
        }
        if unseen.len() < bars.len() {
            nodes.iter_mut().for_each(|n| n.children.retain(|c| !unseen.contains(c)));
        }
    }

    /// A page drawn by another process gives positions relative to itself. Remember where
    /// the application shows it, for [`Self::extents`].
    async fn locate_embedded(&self, node: &mut RawNode, parent: &RawNode) {
        // Containers inside the page move as it scrolls, so its own position says nothing,
        // unless it is that of the parent: then it is relative to the window already.
        let outer = self.embedded_origins.read().await.get(&parent.id.0).copied();
        let (dx, dy) = match outer {
            Some(origin) => origin,
            None => {
                let Some(at) = self.extents(&parent.id).await else { return };
                let same_place = self.reported_extents(&node.id).await == Some(at);
                if same_place { (0, 0) } else { (at.x, at.y) }
            }
        };
        self.embedded_origins.write().await.insert(node.id.0.clone(), (dx, dy));
        node.bbox = node.bbox.map(|b| Rect { x: b.x + dx, y: b.y + dy, ..b });
    }

    /// WebKitGTK never answers a request for the whole list, but does name single actions.
    async fn action_names(&self, id: &ObjectId, crosses: bool) -> Vec<String> {
        let Some(proxy) = proxy!(self, ActionProxy, id) else {
            return Vec::new();
        };
        if !crosses && !self.embedded_origins.read().await.contains_key(&id.0) {
            let actions = proxy.get_actions().await.unwrap_or_default();
            return actions.into_iter().map(|a| a.name).collect();
        }
        let mut names = Vec::new();
        for index in 0..proxy.n_actions().await.unwrap_or(0).min(MAX_ACTIONS) {
            names.push(proxy.get_name(index).await.unwrap_or_default());
        }
        // Text that does nothing when clicked has one action without a name.
        if names.iter().all(|n| n.is_empty()) {
            names.clear();
        }
        names
    }

    /// Read one accessible. `None` if it vanished or its application went away.
    async fn fetch_node(
        &self,
        id: &ObjectId,
        crosses: bool,
        include_bboxes: bool,
    ) -> Option<RawNode> {
        let proxy = proxy!(self, AccessibleProxy, id)?;
        let (role, name, state_set, interfaces, child_count) = tokio::join!(
            proxy.get_role(),
            proxy.name(),
            proxy.get_state(),
            proxy.get_interfaces(),
            proxy.child_count(),
        );
        let role = role.ok()?;
        let state_set = state_set.unwrap_or_default();
        let interfaces = interfaces.unwrap_or_default();
        let showing = state_set.contains(State::Showing);
        let mut name = one_line(&name.unwrap_or_default());
        let is_field = matches!(role, Role::Text | Role::Entry | Role::PasswordText);
        let takes_label = is_control(role) || is_field || role == Role::MenuItem;
        if name.trim().is_empty() && takes_label && showing {
            name = self.label_of(&proxy).await.unwrap_or_default();
        }
        // Icon-only controls usually carry their label in the tooltip.
        if name.trim().is_empty() && is_control(role) {
            name = one_line(&proxy.description().await.unwrap_or_default());
            name = name.chars().take(MAX_TOOLTIP_CHARS).collect();
        }
        // WebKitGTK collects key presses in an invisible field, including those for passwords.
        if role == Role::Text && name.is_empty() && showing && self.is_empty_area(id).await {
            return None;
        }
        if name.trim().is_empty() && is_field {
            let attributes = proxy.get_attributes().await.unwrap_or_default();
            name = one_line(attributes.get("placeholder-text").map_or("", String::as_str));
            name = name.chars().take(MAX_TOOLTIP_CHARS).collect();
        }
        let child_count = child_count.map(|n| n.max(0) as usize).ok();

        let is_sheet = role == Role::Table && child_count.is_some_and(|n| n > MAX_LISTABLE_CHILDREN);
        let (filled, active) = if is_sheet {
            self.cells_on_screen(id).await.unwrap_or_default()
        } else {
            (None, None)
        };

        let mut states: Vec<String> = [
            (State::Focused, "focused"),
            (State::Enabled, "enabled"),
            (State::Checked, "checked"),
            (State::Selected, "selected"),
            (State::Editable, "editable"),
            (State::Expanded, "expanded"),
        ]
        .into_iter()
        .filter(|(state, _)| state_set.contains(*state))
        .map(|(_, label)| label.to_string())
        .collect();
        // Typing goes there, and the cells themselves are not listed.
        states.extend(active.map(|cell| format!("active={cell}")));

        // Query actions only when the accessible advertises org.a11y.atspi.Action
        // (avoids ATK_IS_ACTION CRITICAL spam on GTK3 widgets).
        let actions = async {
            if !interfaces.contains(Interface::Action) {
                return Vec::new();
            }
            self.action_names(id, crosses).await
        };
        // Firefox and WebKit give the text of paragraphs, list items and plain boxes only here.
        // Links and controls inside it are separate nodes, marked by U+FFFC.
        let own_text = async {
            let holds_text = matches!(
                role,
                Role::Paragraph
                    | Role::Section
                    | Role::ListItem
                    | Role::TableCell
                    | Role::Static
                    | Role::Label
                    | Role::Heading
                    | Role::BlockQuote
                    | Role::Caption
                    | Role::Article
                    | Role::DescriptionTerm
                    | Role::DescriptionValue
                    | Role::Alert
                    | Role::Dialog
                    | Role::Page
            );
            // A page of a document viewer is one element.
            let max = if role == Role::Page { MAX_PAGE_CHARS } else { MAX_TEXT_CHARS };
            if !name.trim().is_empty()
                || !holds_text
                || state_set.contains(State::Editable)
                || !interfaces.contains(Interface::Text)
            {
                return None;
            }
            let proxy = proxy!(self, TextProxy, id)?;
            let len = proxy.character_count().await.ok()?;
            let text = proxy.get_text(0, len.min(max as i32)).await.ok()?;
            let text = one_line(text.replace('\u{fffc}', " ").trim());
            Some(text).filter(|t| !t.is_empty())
        };
        // Password contents are never read, only their length.
        let value = async {
            if is_sheet {
                return (None, filled);
            }
            if role == Role::Terminal && interfaces.contains(Interface::Text) {
                let Some(proxy) = proxy!(self, TextProxy, id) else {
                    return (None, None);
                };
                let len = proxy.character_count().await.unwrap_or(0);
                // Below the prompt a terminal is padded with empty lines.
                let from = (len - 3 * MAX_TERMINAL_CHARS as i32).max(0);
                let text = proxy.get_text(from, len).await.ok();
                return (None, text.map(|t| last_chars(t.trim_end(), MAX_TERMINAL_CHARS)));
            }
            // A drop-down built from plain elements has its choice only as text.
            if role == Role::ComboBox && !name.is_empty() && interfaces.contains(Interface::Text) {
                let text = async { proxy!(self, TextProxy, id)?.get_text(0, MAX_VALUE_CHARS as i32).await.ok() };
                let text = one_line(text.await.unwrap_or_default().replace('\u{fffc}', " ").trim());
                return (None, Some(text).filter(|t| !t.is_empty() && *t != name));
            }
            let holds_text = matches!(
                role,
                Role::Text
                    | Role::Entry
                    | Role::PasswordText
                    | Role::DocumentText
                    | Role::SpinButton
            ) || (role == Role::Paragraph && state_set.contains(State::Editable));
            if !holds_text || !interfaces.contains(Interface::Text) {
                return (None, None);
            }
            let Some(proxy) = proxy!(self, TextProxy, id) else {
                return (None, None);
            };
            let Ok(len) = proxy.character_count().await else {
                return (None, None);
            };
            let len = len.max(0) as usize;
            if role == Role::PasswordText || len == 0 {
                return (Some(len), None);
            }
            let text = proxy.get_text(0, len.min(MAX_VALUE_CHARS) as i32).await.ok();
            (Some(len), text.map(|t| t.chars().take(MAX_VALUE_CHARS).collect::<String>()))
        };
        let children = async {
            match child_count {
                Some(0) => Vec::new(),
                // A spreadsheet reports billions of cells; listing them hangs the application.
                Some(n) if n > MAX_LISTABLE_CHILDREN => Vec::new(),
                _ => children_of(&proxy).await,
            }
        };
        let (actions, (value_len, value), children, own_text) =
            tokio::join!(actions, value, children, own_text);
        let name = own_text.unwrap_or(name);

        let columns = if role == Role::Table && (4..=MAX_CHILDREN).contains(&children.len()) {
            self.columns_of(id, children.len()).await
        } else {
            None
        };

        let bbox = if interfaces.contains(Interface::Component)
            && (include_bboxes || !actions.is_empty() || value_len.is_some() || is_canvas(role))
        {
            self.extents(id).await
        } else {
            None
        };

        let child_ids: Vec<ObjectId> = children
            .iter()
            .take(MAX_CHILDREN)
            .cloned()
            .collect();
        let omitted_children = child_count
            .unwrap_or(0)
            .max(children.len())
            .checked_sub(child_ids.len())
            .filter(|n| *n > 0 && (child_ids.len() == MAX_CHILDREN || child_ids.is_empty()));

        Some(RawNode {
            id: id.clone(),
            role,
            name,
            states,
            value_len,
            value,
            showing,
            scrolls: false,
            web: false,
            embedded: false,
            bbox,
            actions,
            omitted_children,
            columns,
            child_ids,
            children: Vec::new(),
        })
    }

    async fn extents(&self, id: &ObjectId) -> Option<Rect> {
        let rect = self.reported_extents(id).await?;
        let (dx, dy) = self.embedded_origins.read().await.get(&id.0).copied().unwrap_or_default();
        Some(Rect { x: rect.x + dx, y: rect.y + dy, ..rect })
    }

    /// The text of the element that labels this one. GTK4 names the items of its context
    /// menus only this way, by labels that are not in the tree.
    async fn label_of(&self, element: &AccessibleProxy<'_>) -> Option<String> {
        let relations = element.get_relation_set().await.ok()?;
        let (_, labels) = relations.into_iter().find(|(kind, _)| *kind == RelationType::LabelledBy)?;
        let mut words = Vec::new();
        for label in labels.iter().take(3) {
            let id = (label.name_as_str()?.to_string(), label.path_as_str().to_string());
            let name = proxy!(self, AccessibleProxy, &id)?.name().await.unwrap_or_default();
            if !name.trim().is_empty() {
                words.push(name);
            } else if let Some(text) = proxy!(self, TextProxy, &id) {
                words.push(text.get_text(0, MAX_TOOLTIP_CHARS as i32).await.unwrap_or_default());
            }
        }
        Some(one_line(words.join(" ").trim()))
    }

    async fn is_empty_area(&self, id: &ObjectId) -> bool {
        let Some(proxy) = proxy!(self, ComponentProxy, id) else {
            return false;
        };
        matches!(proxy.get_extents(CoordType::Window).await, Ok((_, _, 0, 0)))
    }

    async fn reported_extents(&self, id: &ObjectId) -> Option<Rect> {
        let proxy = proxy!(self, ComponentProxy, id)?;
        let (x, y, width, height) = proxy.get_extents(CoordType::Window).await.ok()?;
        // Filter out ATK's INT32_MIN sentinel and empty/negative extents.
        let valid = x != i32::MIN && y != i32::MIN && width > 0 && height > 0;
        valid.then_some(Rect { x, y, width, height })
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

        let bbox = self.visible_bbox(&resolved).await;
        if self.is_embedded(&resolved.bus_name).await {
            if let Some(outcome) = self.embedded_click(&resolved, bbox).await {
                return Ok(outcome);
            }
        }
        if self.is_gtk3(&resolved).await {
            if let Some(outcome) = self.gtk3_click(&resolved, bbox).await {
                return Ok(outcome);
            }
        }

        if let Ok(builder) = ActionProxy::builder(&self.conn)
            .destination(resolved.bus_name.as_str())
            .and_then(|b| b.path(resolved.object_path.as_str()))
        {
            if let Ok(act_proxy) = builder.build().await {
                let id = (resolved.bus_name.clone(), resolved.object_path.clone());
                // Anything else ("select", "clipboard.copy", "window.close") would
                // report success without doing what a click does. "activate" on a text
                // field submits it, so those are clicked by position too.
                let chosen_idx = self
                    .action_names(&id, false)
                    .await
                    .iter()
                    .position(|name| is_click_action(name))
                    .filter(|_| !(resolved.is_text && bbox.is_some()));

                if let Some(idx) = chosen_idx {
                    // An application may answer only once the dialog it opened is closed.
                    let done = tokio::time::timeout(NODE_TIMEOUT, act_proxy.do_action(idx as i32)).await;
                    if matches!(done, Ok(Ok(true)) | Err(_)) {
                        debug!(%ref_id, idx, "executed semantic AT-SPI2 DoAction");
                        return Ok(ClickRefOutcome::ExecutedSemantically);
                    }
                }
            }
        }

        if let Ok(Some(outcome)) =
            tokio::time::timeout(NODE_TIMEOUT, self.dropdown_click(&resolved)).await
        {
            return Ok(outcome);
        }

        if let Some(bbox) = bbox {
            self.leave_text_field(&resolved).await;
            let (dx, dy) = self.duplicated_offset(&resolved).await;
            let (cx, cy) = bbox.center();
            return Ok(click_or_press(&resolved, cx - dx, cy - dy));
        }

        Err(anyhow!(
            "ref_id {ref_id} has no click action and no position on screen"
        ))
    }

    async fn is_embedded(&self, bus_name: &str) -> bool {
        self.embedded_origins.read().await.contains_key(bus_name)
    }

    /// WebKitGTK shows text and choices made through accessibility without telling the page,
    /// and stops answering while the page shows a dialog. Use real input, except for links:
    /// the middle of one that wraps can be outside it.
    async fn embedded_click(&self, resolved: &ResolvedRef, bbox: Option<Rect>) -> Option<ClickRefOutcome> {
        let id = (resolved.bus_name.clone(), resolved.object_path.clone());
        let proxy = proxy!(self, AccessibleProxy, id)?;
        let role = proxy.get_role().await.ok()?;
        if role == Role::Link {
            return None;
        }
        if role == Role::MenuItem {
            if let Some(steps) = self.steps_to_option(&id, &proxy, State::Selected).await {
                return Some(ClickRefOutcome::PickOption(steps));
            }
        }
        let (x, y) = bbox?.center();
        Some(ClickRefOutcome::FallbackClickPos(x, y))
    }

    /// GTK4 before 4.16 reports the options of an open drop-down list several pixels too
    /// high, so a click can hit the one above. The focus is in the list: use the keyboard.
    async fn dropdown_click(&self, resolved: &ResolvedRef) -> Option<ClickRefOutcome> {
        let id = (resolved.bus_name.clone(), resolved.object_path.clone());
        let option = proxy!(self, AccessibleProxy, &id)?;
        if option.get_role().await.ok()? != Role::ListItem {
            return None;
        }
        // combo_box > list_box > list > list_item, with layout boxes in between
        let mut ancestor = id.clone();
        for _ in 0..8 {
            let parent = proxy!(self, AccessibleProxy, &ancestor)?.parent().await.ok()?;
            ancestor = (parent.name_as_str()?.to_string(), parent.path_as_str().to_string());
            if proxy!(self, AccessibleProxy, &ancestor)?.get_role().await.ok()? == Role::ComboBox {
                let steps = self.steps_to_option(&id, &option, State::Focused).await?;
                return Some(ClickRefOutcome::PickOption(steps));
            }
        }
        None
    }

    /// How far below the option of its list that is in this state this one is.
    async fn steps_to_option(
        &self,
        id: &ObjectId,
        option: &AccessibleProxy<'_>,
        state: State,
    ) -> Option<i32> {
        let parent = option.parent().await.ok()?;
        let parent = (parent.name_as_str()?.to_string(), parent.path_as_str().to_string());
        let options = children_of(&proxy!(self, AccessibleProxy, &parent)?).await;
        let target = options.iter().position(|o| o.1 == id.1)?;
        for (index, option) in options.iter().enumerate() {
            let states = proxy!(self, AccessibleProxy, option)?.get_state().await.ok()?;
            if states.contains(state) {
                return Some(target as i32 - index as i32);
            }
        }
        None
    }

    /// A list of suggestions, still open below a text field, can cover the element or
    /// take the click for itself. It closes when the focus moves on.
    async fn leave_text_field(&self, resolved: &ResolvedRef) {
        let id = (resolved.bus_name.clone(), resolved.object_path.clone());
        let focus = async {
            let role = proxy!(self, AccessibleProxy, &id)?.get_role().await.ok()?;
            if matches!(role, Role::TableCell | Role::TreeItem | Role::Icon) || resolved.is_plain_button {
                proxy!(self, ComponentProxy, &id)?.grab_focus().await.ok()?;
            }
            Some(())
        };
        let _ = tokio::time::timeout(NODE_TIMEOUT, focus).await;
    }

    /// Where to double click an element.
    pub async fn double_click_point(&self, window_id: &str, ref_id: &str) -> Option<(i32, i32)> {
        let key = (window_id.to_string(), ref_id.to_string());
        let resolved = self.ref_table.read().await.get(&key).cloned()?;
        if !self.is_pid_locked(resolved.pid).await {
            self.leave_text_field(&resolved).await;
        }
        Some(self.ref_bbox(window_id, ref_id).await?.center())
    }

    async fn is_gtk3(&self, resolved: &ResolvedRef) -> bool {
        let version = async {
            let id = (resolved.bus_name.clone(), "/org/a11y/atspi/accessible/root".to_string());
            let app = proxy!(self, ApplicationProxy, id)?;
            let name = app.toolkit_name().await.ok()?;
            Some((name, app.version().await.ok()?))
        };
        matches!(
            tokio::time::timeout(NODE_TIMEOUT, version).await,
            Ok(Some((name, version))) if name.eq_ignore_ascii_case("gtk") && version.starts_with("3.")
        )
    }

    /// GTK3 runs actions inside its accessibility handler. If one opens a dialog that
    /// blocks, the application answers no further requests until the dialog closes, so
    /// use real input where possible.
    async fn gtk3_click(&self, resolved: &ResolvedRef, bbox: Option<Rect>) -> Option<ClickRefOutcome> {
        if let Some(bbox) = bbox.filter(|_| resolved.is_plain_button) {
            self.leave_text_field(resolved).await;
            let (x, y) = bbox.center();
            return Some(click_or_press(resolved, x, y));
        }
        let id = (resolved.bus_name.clone(), resolved.object_path.clone());
        // "activate" of a row or cell reports success but selects nothing.
        if let (Some(bbox), Some(proxy)) = (bbox, proxy!(self, AccessibleProxy, id)) {
            if matches!(proxy.get_role().await, Ok(Role::TableCell)) {
                self.leave_text_field(resolved).await;
                let (dx, dy) = self.duplicated_offset(resolved).await;
                let (x, y) = bbox.center();
                return Some(ClickRefOutcome::FallbackClickPos(x - dx, y - dy));
            }
        }
        let id = (resolved.bus_name.clone(), resolved.object_path.clone());
        let role = proxy!(self, AccessibleProxy, id)?.get_role().await.ok()?;
        if role != Role::MenuItem {
            return None;
        }
        let binding = proxy!(self, ActionProxy, id)?.get_key_binding(0).await.ok()?;
        let (key, modifiers) = parse_gtk3_shortcut(&binding)?;
        Some(ClickRefOutcome::PressShortcut(key, modifiers))
    }

    /// Where to click to open the list that `ref_id` is an option of, if it is closed.
    pub async fn closed_list_of(&self, window_id: &str, ref_id: &str) -> Option<(i32, i32)> {
        let key = (window_id.to_string(), ref_id.to_string());
        let option = self.ref_table.read().await.get(&key).cloned()?;
        if self.is_pid_locked(option.pid).await {
            return None;
        }
        let mut id = (option.bus_name, option.object_path);
        let role = proxy!(self, AccessibleProxy, &id)?.get_role().await.ok()?;
        if !matches!(role, Role::MenuItem | Role::ListItem) {
            return None;
        }
        // combo_box > menu > menu_item
        for _ in 0..3 {
            let parent = proxy!(self, AccessibleProxy, &id)?.parent().await.ok()?;
            id = (parent.name_as_str()?.to_string(), parent.path_as_str().to_string());
            let proxy = proxy!(self, AccessibleProxy, &id)?;
            if proxy.get_role().await.ok()? == Role::ComboBox {
                let states = proxy.get_state().await.ok()?;
                let closed = states.contains(State::Expandable) && !states.contains(State::Expanded);
                return if closed { Some(self.extents(&id).await?.center()) } else { None };
            }
        }
        None
    }

    /// Replace the text of `ref_id`, or append to it, via the `EditableText` interface.
    /// Returns `Ok(true)` if executed semantically, `Ok(false)` to fall back to compositor typing.
    pub async fn type_text_ref(
        &self,
        window_id: &str,
        ref_id: &str,
        text: &str,
        replace: bool,
    ) -> Result<bool> {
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
        if self.is_embedded(&resolved.bus_name).await {
            return Ok(false);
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
                let id = (resolved.bus_name.clone(), resolved.object_path.clone());
                let before = self.contents(&id).await;
                let done = if replace {
                    ep.set_text_contents(text).await.unwrap_or(false)
                } else {
                    match self.char_count(&id).await {
                        // Toolkits disagree on whether the length is bytes or characters,
                        // so only ASCII is unambiguous.
                        Some(end) if text.is_ascii() => ep
                            .insert_text(end, text, text.len() as i32)
                            .await
                            .unwrap_or(false),
                        _ => false,
                    }
                };
                if done && self.text_arrived(&id, before, text, replace).await {
                    debug!(%ref_id, len = text.len(), replace, "executed semantic text edit");
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The number of columns, if the table's children are its cells and nothing else.
    async fn columns_of(&self, id: &ObjectId, children: usize) -> Option<usize> {
        let table = proxy!(self, TableProxy, id)?;
        let (rows, columns) = tokio::join!(table.n_rows(), table.n_columns());
        let (rows, columns) = (usize::try_from(rows.ok()?).ok()?, usize::try_from(columns.ok()?).ok()?);
        (rows > 1 && columns > 1 && rows.checked_mul(columns) == Some(children)).then_some(columns)
    }

    /// Whether the element is a field for one line of text.
    pub async fn is_one_line_field(&self, window_id: &str, ref_id: &str) -> bool {
        let key = (window_id.to_string(), ref_id.to_string());
        let Some(node) = self.ref_table.read().await.get(&key).cloned().filter(|node| node.is_text && !node.is_prose) else {
            return false;
        };
        let id = (node.bus_name, node.object_path);
        let states = async { proxy!(self, AccessibleProxy, &id)?.get_state().await.ok() }.await;
        // GTK4 does not mark the fields that hold one line, but all toolkits mark the others.
        states.is_some_and(|s| s.contains(State::Editable) && !s.contains(State::MultiLine))
    }

    /// The filled cells of a spreadsheet that are on screen, as `A1=15 B1=27`, and the
    /// address of the active cell.
    async fn cells_on_screen(&self, id: &ObjectId) -> Option<(Option<String>, Option<String>)> {
        let area = self.reported_extents(id).await?;
        let component = proxy!(self, ComponentProxy, id)?;
        let table = proxy!(self, TableProxy, id)?;
        let columns = table.n_columns().await.ok().filter(|n| *n > 0)?;
        let mut corners = [(0, 0); 2];
        let points = [(area.x + 2, area.y + 2), (area.x + area.width - 4, area.y + area.height - 4)];
        for (corner, (x, y)) in corners.iter_mut().zip(points) {
            let cell = component.get_accessible_at_point(x, y, CoordType::Window).await.ok()?;
            let cell = (cell.name_as_str()?.to_string(), cell.path_as_str().to_string());
            let index = proxy!(self, AccessibleProxy, cell)?.get_index_in_parent().await.ok()?;
            *corner = (index / columns, index % columns);
        }
        let [(top, left), (bottom, right)] = corners;
        let places = (top..=bottom).flat_map(|row| (left..=right).map(move |column| (row, column)));
        let cells = futures_util::stream::iter(places.take(MAX_CELLS)).map(|(row, column)| {
            let table = &table;
            async move {
                let cell = table.get_accessible_at(row, column).await.ok()?;
                let cell = (cell.name_as_str()?.to_string(), cell.path_as_str().to_string());
                let (text, element) = (proxy!(self, TextProxy, &cell)?, proxy!(self, AccessibleProxy, &cell)?);
                let (len, states) = tokio::join!(text.character_count(), element.get_state());
                let len = len.unwrap_or(0);
                let active = states.is_ok_and(|states| states.contains(State::Focused));
                if len <= 0 && !active {
                    return None;
                }
                let name = element.name().await.ok()?;
                // Some versions append the contents to the address.
                let address = name.split(' ').next().unwrap_or("").to_string();
                let text = match len {
                    1.. => text.get_text(0, len.min(MAX_VALUE_CHARS as i32)).await.ok(),
                    _ => None,
                };
                Some((address, text, active))
            }
        });
        let cells: Vec<_> = cells.buffered(16).filter_map(|cell| async move { cell }).collect().await;
        let active = cells.iter().find(|(_, _, active)| *active).map(|(address, ..)| address.clone());
        let filled = cells.iter().filter_map(|(address, text, _)| Some(format!("{address}={}", one_line(text.as_ref()?))));
        let filled: String = filled.collect::<Vec<_>>().join(" ").chars().take(MAX_PAGE_CHARS).collect();
        Some((Some(filled).filter(|s| !s.is_empty()), active.filter(|address| !address.is_empty())))
    }

    /// Length and text of a field. The text of a password field is not read.
    async fn contents(&self, id: &ObjectId) -> Option<(i32, Option<String>)> {
        let len = self.char_count(id).await?;
        let role = proxy!(self, AccessibleProxy, id)?.get_role().await.ok()?;
        if role == Role::PasswordText {
            return Some((len, None));
        }
        Some((len, proxy!(self, TextProxy, id)?.get_text(0, len).await.ok()))
    }

    /// Firefox accepts an edit without making it, so a reported success needs checking.
    /// Fields may reformat what they get: any change counts.
    async fn text_arrived(
        &self,
        id: &ObjectId,
        before: Option<(i32, Option<String>)>,
        text: &str,
        replace: bool,
    ) -> bool {
        if before.is_none() || (text.is_empty() && !replace) {
            return true;
        }
        for _ in 0..10 {
            let now = self.contents(id).await;
            let already_there = replace
                && matches!(&now, Some((_, Some(value))) if value.trim_end() == text.trim_end());
            if now != before || already_there {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        false
    }

    async fn char_count(&self, id: &ObjectId) -> Option<i32> {
        proxy!(self, TextProxy, id)?.character_count().await.ok()
    }

    pub async fn ref_bbox(&self, window_id: &str, ref_id: &str) -> Option<Rect> {
        let key = (window_id.to_string(), ref_id.to_string());
        let resolved = self.ref_table.read().await.get(&key).cloned()?;
        let bbox = self.visible_bbox(&resolved).await?;
        let (dx, dy) = self.duplicated_offset(&resolved).await;
        Some(Rect { x: bbox.x - dx, y: bbox.y - dy, ..bbox })
    }

    /// Where the element is now: it may have moved, or had no recorded position.
    /// Live equivalent of [`duplicated_offsets`] for one node, walking up its ancestors.
    async fn duplicated_offset(&self, node: &ResolvedRef) -> (i32, i32) {
        let mut id = (node.bus_name.clone(), node.object_path.clone());
        let mut chain = Vec::new();
        while chain.len() <= MAX_DEPTH {
            let Some(rect) = self.extents(&id).await else { break };
            chain.push(rect);
            let Some(proxy) = proxy!(self, AccessibleProxy, &id) else { break };
            let Ok(parent) = proxy.parent().await else { break };
            let Some(bus) = parent.name_as_str() else { break };
            id = (bus.to_string(), parent.path_as_str().to_string());
        }
        chain
            .windows(3)
            .map(|w| duplicated_step(w[0], w[1], w[2]))
            .fold((0, 0), |sum, step| (sum.0 + step.0, sum.1 + step.1))
    }

    /// Like [`Self::current_bbox`], after scrolling the element into view if necessary.
    async fn visible_bbox(&self, node: &ResolvedRef) -> Option<Rect> {
        let bbox = self.current_bbox(node).await?;
        let (x, y) = bbox.center();
        let (width, height) = node.canvas;
        if (0..width).contains(&x) && (0..height).contains(&y) {
            return Some(bbox);
        }
        let id = (node.bus_name.clone(), node.object_path.clone());
        let scrolled = match proxy!(self, ComponentProxy, id) {
            Some(proxy) => proxy.scroll_to(atspi::ScrollType::Anywhere).await.unwrap_or(false),
            None => false,
        };
        if !scrolled {
            return Some(bbox);
        }
        // Pages may scroll smoothly. Wait until the element is there and has stopped.
        let mut last = Some(bbox);
        for _ in 0..SCROLL_CHECKS {
            tokio::time::sleep(SCROLL_DELAY).await;
            let now = self.current_bbox(node).await;
            let arrived = now.map(|b| b.center()).is_some_and(|(x, y)| {
                (0..width).contains(&x) && (0..height).contains(&y)
            });
            if arrived && now == last {
                break;
            }
            last = now;
        }
        last
    }

    /// WebKitGTK drops the last character of pasted text. Returns what is missing.
    pub async fn missing_after_paste(&self, window_id: &str, ref_id: &str, text: &str) -> Option<String> {
        let key = (window_id.to_string(), ref_id.to_string());
        let node = self.ref_table.read().await.get(&key).cloned()?;
        if self.is_pid_locked(node.pid).await || !self.is_embedded(&node.bus_name).await {
            return None;
        }
        let last = text.chars().last()?;
        let contents = self.contents(&(node.bus_name, node.object_path)).await?.1?;
        let cut = &text[..text.len() - last.len_utf8()];
        (!contents.contains(text) && contents.ends_with(cut)).then(|| last.to_string())
    }

    /// WebKitGTK handles keys and clicks in separate queues, so a click can overtake the
    /// last keys typed before it. Wait until a field in such a page shows the text; a
    /// password or reformatted field never does, so stop after a while.
    pub async fn let_typing_land(&self, window_id: &str, ref_id: &str, text: &str) {
        let key = (window_id.to_string(), ref_id.to_string());
        let Some(node) = self.ref_table.read().await.get(&key).cloned() else {
            return;
        };
        if self.is_pid_locked(node.pid).await || !self.is_embedded(&node.bus_name).await {
            return;
        }
        let id = (node.bus_name, node.object_path);
        let typed = async {
            loop {
                let contents = self.contents(&id).await.and_then(|c| c.1);
                if contents.is_some_and(|c| c.contains(text)) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        let _ = tokio::time::timeout(TYPING_LAND_LIMIT, typed).await;
    }

    /// Put the caret at the end of a paragraph of a document, after emptying it if `clear`.
    /// `false`: the element is something else.
    pub async fn write_at_paragraph(&self, window_id: &str, ref_id: &str, clear: bool) -> bool {
        let key = (window_id.to_string(), ref_id.to_string());
        let Some(node) = self.ref_table.read().await.get(&key).cloned() else {
            return false;
        };
        if !node.is_prose || self.is_pid_locked(node.pid).await || self.is_embedded(&node.bus_name).await {
            return false;
        }
        let id = (node.bus_name, node.object_path);
        let write = async {
            if clear {
                proxy!(self, EditableTextProxy, &id)?.set_text_contents("").await.ok()?;
            }
            proxy!(self, ComponentProxy, &id)?.grab_focus().await.ok()?;
            let text = proxy!(self, TextProxy, &id)?;
            let end = text.character_count().await.ok()?;
            text.set_caret_offset(end).await.ok()
        };
        write.await == Some(true)
    }

    /// Whether the element is a spreadsheet and the keyboard is elsewhere.
    pub async fn off_sheet(&self, window_id: &str, ref_id: &str) -> bool {
        let key = (window_id.to_string(), ref_id.to_string());
        let Some(node) = self.ref_table.read().await.get(&key).cloned().filter(|node| node.is_sheet) else {
            return false;
        };
        let id = (node.bus_name, node.object_path);
        let states = async { proxy!(self, AccessibleProxy, &id)?.get_state().await.ok() }.await;
        states.is_some_and(|s| !s.contains(State::Focused))
    }

    /// Give a spreadsheet the keyboard, unless it has it.
    /// `false`: the element is something else, or does not take the focus.
    pub async fn focus_sheet(&self, window_id: &str, ref_id: &str) -> bool {
        let key = (window_id.to_string(), ref_id.to_string());
        let Some(node) = self.ref_table.read().await.get(&key).cloned().filter(|node| node.is_sheet) else {
            return false;
        };
        if self.is_pid_locked(node.pid).await {
            return false;
        }
        let id = (node.bus_name, node.object_path);
        let focus = async {
            let sheet = proxy!(self, AccessibleProxy, &id)?;
            let focused = || async { Some(sheet.get_state().await.ok()?.contains(State::Focused)) };
            for look in 0.. {
                if focused().await? {
                    break;
                }
                if look == 5 {
                    proxy!(self, ComponentProxy, &id)?.grab_focus().await.ok()?;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Some(())
        };
        matches!(tokio::time::timeout(TYPING_LAND_LIMIT, focus).await, Ok(Some(())))
    }

    /// Whether a key would overwrite the active cell of a spreadsheet, rather than write
    /// into a cell that is being edited or into another field.
    pub async fn on_sheet(&self, window_id: &str) -> bool {
        let table = self.ref_table.read().await;
        let sheet = table.iter().find(|((window, _), node)| window == window_id && node.is_sheet);
        let Some(id) = sheet.map(|(_, n)| (n.bus_name.clone(), n.object_path.clone())) else {
            return false;
        };
        drop(table);
        let states = async { proxy!(self, AccessibleProxy, &id)?.get_state().await.ok() }.await;
        states.is_some_and(|s| s.contains(State::Focused) && s.contains(State::Editable))
    }

    /// Whether the keyboard writes into a paragraph of a document. The input line of a
    /// spreadsheet is none, though it looks like one.
    pub async fn writes_prose(&self, window_id: &str) -> bool {
        let table = self.ref_table.read().await;
        if table.iter().any(|((window, _), node)| window == window_id && node.is_sheet) {
            return false;
        }
        let prose = table.iter().filter(|((window, _), node)| window == window_id && node.is_prose);
        let ids: Vec<ObjectId> =
            prose.take(MAX_CHILDREN).map(|(_, n)| (n.bus_name.clone(), n.object_path.clone())).collect();
        drop(table);
        let focused = futures_util::stream::iter(ids).map(|id| async move {
            let states = proxy!(self, AccessibleProxy, &id)?.get_state().await.ok()?;
            Some(states.contains(State::Focused))
        });
        focused.buffer_unordered(16).any(|focused| async move { focused == Some(true) }).await
    }

    /// Whether key presses go to an element of a web page: `ref_id` if given, else the
    /// focused text field. Not in WebKitGTK, which handles pasted text worse than keys.
    pub async fn types_into_page(&self, window_id: &str, ref_id: Option<&str>) -> bool {
        let table = self.ref_table.read().await;
        let nodes = table.iter().filter(|((window, id), node)| {
            window == window_id && ref_id.map_or(node.is_text, |ref_id| id == ref_id)
        });
        let nodes: Vec<ResolvedRef> = nodes.map(|(_, node)| node.clone()).take(MAX_CHILDREN).collect();
        drop(table);
        let targets = futures_util::stream::iter(nodes).map(|node| async move {
            if self.is_pid_locked(node.pid).await || self.is_embedded(&node.bus_name).await {
                return None;
            }
            let id = (node.bus_name, node.object_path);
            let element = proxy!(self, AccessibleProxy, &id)?;
            if ref_id.is_none() && !element.get_state().await.ok()?.contains(State::Focused) {
                return None;
            }
            // Browsers name the HTML tag of what belongs to a page, unlike their own fields.
            Some(element.get_attributes().await.ok()?.contains_key("tag"))
        });
        targets.buffer_unordered(16).any(|in_page| async move { in_page == Some(true) }).await
    }

    /// Where an element is now, without scrolling to it.
    pub async fn position(&self, window_id: &str, ref_id: &str) -> Option<Rect> {
        let key = (window_id.to_string(), ref_id.to_string());
        let node = self.ref_table.read().await.get(&key).cloned()?;
        if self.is_pid_locked(node.pid).await {
            return None;
        }
        self.current_bbox(&node).await
    }

    async fn current_bbox(&self, node: &ResolvedRef) -> Option<Rect> {
        let id = (node.bus_name.clone(), node.object_path.clone());
        self.extents(&id).await.or(node.bbox)
    }
}

/// Prune layout boxes, cap the node count (dropping the deepest nodes first), then
/// assign refs and nest the nodes.
/// GTK4 lists each notebook or stack page as an extra node with the position of the
/// widget inside it, and then adds that position twice for everything in the page.
/// A real child cannot have both its parent's size and its parent's non-zero offset
/// without overflowing it, so that combination marks the duplicate.
fn duplicated_step(child: Rect, parent: Rect, grandparent: Rect) -> (i32, i32) {
    let offset = (parent.x - grandparent.x, parent.y - grandparent.y);
    let duplicate = (child.width, child.height) == (parent.width, parent.height)
        && (child.x - parent.x, child.y - parent.y) == offset;
    if duplicate { offset } else { (0, 0) }
}

/// How far each node's reported position is off, in fetch order (parents first).
fn duplicated_offsets(raw: &[RawNode]) -> Vec<(i32, i32)> {
    let mut parents = vec![None; raw.len()];
    let mut offsets = vec![(0, 0); raw.len()];
    for (index, node) in raw.iter().enumerate() {
        for &child in &node.children {
            parents[child] = Some(index);
        }
    }
    for index in 0..raw.len() {
        let Some(parent) = parents[index] else { continue };
        let grandparent = parents[parent].and_then(|g: usize| raw[g].bbox);
        let step = match (raw[index].bbox, raw[parent].bbox, grandparent) {
            (Some(c), Some(p), Some(g)) => duplicated_step(c, p, g),
            _ => (0, 0),
        };
        offsets[index] = (offsets[parent].0 + step.0, offsets[parent].1 + step.1);
    }
    offsets
}

/// Long runs of items with nothing to tell them apart, such as colour swatches, only cost
/// tokens and room. Replaces them with a count and returns which nodes were dropped.
fn drop_blank_items(raw: &mut [RawNode]) -> Vec<bool> {
    let mut blank = vec![false; raw.len()];
    // Children always come after their parent, so go backwards.
    for index in (0..raw.len()).rev() {
        let n = &raw[index];
        blank[index] = matches!(
            n.role,
            Role::ListItem | Role::DrawingArea | Role::Icon | Role::Image | Role::Menu | Role::TableCell
        )
            && n.name.trim().is_empty()
            && n.value_len.is_none()
            && n.omitted_children.is_none()
            && !n.states.iter().any(|s| matches!(s.as_str(), "focused" | "checked" | "selected"))
            && n.children.iter().all(|&c| blank[c]);
    }
    let mut dropped = vec![false; raw.len()];
    for index in 0..raw.len() {
        let children = std::mem::take(&mut raw[index].children);
        let count = children.iter().filter(|&&c| blank[c]).count();
        // A row that has text says what it is without its empty cells.
        let row = raw[index].role == Role::TableCell && count < children.len();
        let drop_blanks = dropped[index] || row || count > MAX_BLANK_ITEMS;
        if !dropped[index] && drop_blanks && count > 0 {
            *raw[index].omitted_children.get_or_insert(0) += count;
        }
        for &c in &children {
            dropped[c] = dropped[index] || (drop_blanks && blank[c]);
        }
        raw[index].children = children.into_iter().filter(|&c| !dropped[c]).collect();
    }
    dropped
}

/// On long web pages, drop what is scrolled out of view. Returns whether anything was dropped.
fn limit_to_screen(raw: &mut [RawNode]) -> bool {
    let listed = raw.iter().filter(|n| n.web && !is_layout_box(n)).count();
    if listed <= MAX_WHOLE_PAGE_NODES {
        return false;
    }
    let mut on_screen: Vec<bool> = raw.iter().map(|n| !n.web || n.showing).collect();
    for index in (0..raw.len()).rev() {
        on_screen[index] |= raw[index].children.iter().any(|&c| on_screen[c]);
    }
    let mut dropped = false;
    for node in raw.iter_mut() {
        let before = node.children.len();
        node.children.retain(|&c| on_screen[c]);
        let gone = before - node.children.len();
        if gone > 0 {
            dropped = true;
            *node.omitted_children.get_or_insert(0) += gone;
        }
    }
    dropped
}

fn is_layout_box(n: &RawNode) -> bool {
    should_prune_layout_box(n.role, &n.name, &n.actions, n.value_len, &n.states)
}

/// Labels and icons that only repeat the control they are in: button "Save" > label "Save".
fn repeated_labels(raw: &[RawNode]) -> Vec<bool> {
    let mut repeated = vec![false; raw.len()];
    for parent in raw.iter().filter(|p| !p.name.trim().is_empty()) {
        for &c in &parent.children {
            let n = &raw[c];
            repeated[c] = matches!(n.role, Role::Label | Role::Static | Role::Icon | Role::Image)
                && n.children.is_empty()
                && n.actions.is_empty()
                && n.value_len.is_none()
                && n.omitted_children.is_none()
                && !n.states.iter().any(|s| matches!(s.as_str(), "focused" | "checked" | "selected"))
                && (n.name.trim() == parent.name.trim()
                    || (n.name.trim().is_empty() && is_control(parent.role)));
        }
    }
    repeated
}

fn build_tree(
    raw: &mut [RawNode],
    roots: &[ObjectId],
    window_id: &str,
    pid: u32,
    canvas: (i32, i32),
    include_bboxes: bool,
    crawl: &mut CrawlState,
) -> Vec<A11yNode> {
    let offsets = duplicated_offsets(raw);
    let dropped = drop_blank_items(raw);
    let repeated = repeated_labels(raw);
    let mut reachable: Vec<bool> = raw.iter().map(|n| roots.contains(&n.id)).collect();
    for index in 0..raw.len() {
        if reachable[index] {
            raw[index].children.iter().for_each(|&c| reachable[c] = true);
        }
    }
    let mut budget = MAX_NODES;
    let keep: Vec<bool> = raw
        .iter()
        .enumerate()
        .zip(dropped.into_iter().zip(repeated))
        .map(|((index, n), (dropped, repeated))| {
            let keep = budget > 0
                && reachable[index]
                && !dropped
                && !repeated
                && (n.omitted_children.is_some()
                    || !is_layout_box(n));
            budget -= keep as usize;
            keep
        })
        .collect();

    // Post-order, so every node's children are built (and numbered) before it.
    let mut built: Vec<Vec<A11yNode>> = Vec::new();
    built.resize_with(raw.len(), Vec::new);
    let mut order = Vec::with_capacity(raw.len());
    fn visit(raw: &[RawNode], index: usize, order: &mut Vec<usize>) {
        for &child in &raw[index].children {
            visit(raw, child, order);
        }
        order.push(index);
    }
    for (index, _) in raw.iter().enumerate().filter(|(_, n)| roots.contains(&n.id)) {
        visit(raw, index, &mut order);
    }

    let mut top = Vec::new();
    for index in order {
        let node = &mut raw[index];
        let complete = node.children.iter().all(|&child| keep[child]);
        let children: Vec<A11yNode> = std::mem::take(&mut node.children)
            .into_iter()
            .flat_map(|child| std::mem::take(&mut built[child]))
            .collect();
        built[index] = if keep[index] {
            crawl.emitted += 1;
            let (bus_name, object_path) = node.id.clone();
            let ref_id = crawl.alloc_ref_id(&bus_name, &object_path);
            crawl.refs.insert(
                (window_id.to_string(), ref_id.clone()),
                ResolvedRef {
                    window_id: window_id.to_string(),
                    pid,
                    bus_name,
                    object_path,
                    bbox: node.bbox,
                    actions: node.actions.clone(),
                    is_text: node.value_len.is_some(),
                    is_prose: node.role == Role::Paragraph && node.value_len.is_some(),
                    is_sheet: node.role == Role::Table
                        && node.omitted_children.is_some_and(|n| n > MAX_LISTABLE_CHILDREN),
                    is_plain_button: node.showing
                        && !node.scrolls
                        && matches!(node.role, Role::Button | Role::ToggleButton),
                    canvas,
                },
            );
            vec![A11yNode {
                ref_id,
                role: role_to_snake(node.role),
                name: std::mem::take(&mut node.name),
                states: std::mem::take(&mut node.states),
                value_len: node.value_len,
                value: node.value.take(),
                // Refs keep the reported box: without the panels' boxes there is no correction,
                // and the tree hash must not depend on whether boxes were requested.
                bbox: node.bbox.filter(|b| include_bboxes || (is_canvas(node.role) && b.width > 150 && b.height > 150)).map(|b| Rect {
                    x: b.x - offsets[index].0,
                    y: b.y - offsets[index].1,
                    ..b
                }),
                actions: std::mem::take(&mut node.actions),
                omitted_children: node.omitted_children,
                columns: node.columns.filter(|_| complete),
                children,
            }]
        } else {
            children
        };
        if roots.contains(&node.id) {
            top.append(&mut built[index]);
        }
    }
    top
}

/// Applications keep whole panels and dialogs' alternative buttons around unshown. Clicking
/// them does nothing, and they can outnumber the visible controls. Only trusted when the
/// parent is marked as showing, since not every toolkit reports that state.
fn is_hidden_child(node: &RawNode, parent: &RawNode) -> bool {
    parent.showing
        && !node.showing
        && !node.scrolls
        && !matches!(node.role, Role::Menu | Role::MenuItem | Role::PageTab)
        && !matches!(parent.role, Role::Menu | Role::MenuBar | Role::ComboBox)
}

/// What it shows is not in the tree, so agents need to know where it is.
fn is_canvas(role: Role) -> bool {
    matches!(role, Role::DrawingArea | Role::Canvas)
}

fn is_control(role: Role) -> bool {
    matches!(
        role,
        Role::Button
            | Role::ToggleButton
            | Role::RadioButton
            | Role::CheckBox
            | Role::ComboBox
            | Role::SpinButton
            | Role::Slider
            | Role::Entry
            | Role::Text
    )
}

/// The shortcut in a GTK3 key binding, "mnemonic;menu path;shortcut", such as
/// "a;<Alt>f:a;<Primary><Shift>s". Keys that a text field would take do not count.
fn parse_gtk3_shortcut(binding: &str) -> Option<(String, Vec<Modifier>)> {
    let mut rest = binding.split(';').nth(2)?;
    let mut modifiers = Vec::new();
    while let Some((name, after)) = rest.strip_prefix('<').and_then(|r| r.split_once('>')) {
        modifiers.push(match name.to_ascii_lowercase().as_str() {
            "primary" | "control" | "ctrl" => Modifier::Ctrl,
            "alt" | "mod1" => Modifier::Alt,
            "shift" => Modifier::Shift,
            _ => return None,
        });
        rest = after;
    }
    let safe = modifiers.contains(&Modifier::Ctrl) || modifiers.contains(&Modifier::Alt);
    (safe && !rest.is_empty()).then(|| (rest.to_string(), modifiers))
}

/// The tree has one line per node: "Pen Tool\nDraw lines (B)" -> "Pen Tool - Draw lines (B)"
fn one_line(text: &str) -> String {
    if !text.contains('\n') {
        return text.to_string();
    }
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines.join(" - ")
}

fn last_chars(text: &str, max: usize) -> String {
    text.chars().skip(text.chars().count().saturating_sub(max)).collect()
}

/// Exact names only: GTK4 also lists actions like "window.close" or "clipboard.copy".
fn is_click_action(name: &str) -> bool {
    ["click", "press", "activate", "toggle", "jump"]
        .iter()
        .any(|verb| name.eq_ignore_ascii_case(verb))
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

fn should_prune_layout_box(
    role: Role,
    name: &str,
    actions: &[String],
    value_len: Option<usize>,
    states: &[String],
) -> bool {
    if role == Role::Separator {
        return actions.is_empty();
    }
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
    let has_meaningful_state = states.iter().any(|s| {
        matches!(
            s.as_str(),
            "focused" | "selected" | "checked" | "editable" | "expanded"
        )
    });
    is_layout_box
        && name.trim().is_empty()
        && actions.is_empty()
        && value_len.is_none()
        && !has_meaningful_state
}

fn hash_nodes(
    nodes: &[A11yNode],
    window_id: &str,
    refs: &HashMap<(String, String), ResolvedRef>,
    hasher: &mut blake3::Hasher,
) {
    for n in nodes {
        hasher.update(n.ref_id.as_bytes());
        hasher.update(b"\0");
        let resolved = refs.get(&(window_id.to_string(), n.ref_id.clone()));
        if let Some(r) = resolved {
            hasher.update(r.bus_name.as_bytes());
            hasher.update(b"\0");
            hasher.update(r.object_path.as_bytes());
            hasher.update(b"\0");
        }
        hasher.update(n.role.as_bytes());
        hasher.update(b"\0");
        hasher.update(n.name.as_bytes());
        hasher.update(b"\0");
        for st in &n.states {
            hasher.update(st.as_bytes());
            hasher.update(b",");
        }
        hasher.update(b"\0");
        for act in &n.actions {
            hasher.update(act.as_bytes());
            hasher.update(b",");
        }
        hasher.update(b"\0");
        if let Some(len) = n.value_len {
            hasher.update(b"len=");
            hasher.update(&len.to_le_bytes());
        }
        if let Some(value) = &n.value {
            hasher.update(b"value=");
            hasher.update(value.as_bytes());
            hasher.update(b"\0");
        }
        // Other nodes only carry a bbox when the caller asked for one, and asking
        // must not look like a change.
        let interactive = !n.actions.is_empty() || n.value_len.is_some();
        let bbox = resolved.and_then(|r| r.bbox).or(n.bbox);
        if let Some(b) = bbox.filter(|_| interactive) {
            hasher.update(b"bbox=");
            hasher.update(&b.x.to_le_bytes());
            hasher.update(&b.y.to_le_bytes());
            hasher.update(&b.width.to_le_bytes());
            hasher.update(&b.height.to_le_bytes());
        }
        hasher.update(b"[");
        hash_nodes(&n.children, window_id, refs, hasher);
        hasher.update(b"]");
    }
}

/// An entry of a menu, without anything below it.
fn is_plain_entry(n: &A11yNode) -> bool {
    n.children.is_empty() && matches!(n.role.as_str(), "menu_item" | "check_menu_item" | "radio_menu_item" | "menu")
}

/// Browsers and toolkits give the text of a heading, cell or button a node of its own.
fn repeats(parent: &A11yNode, child: &A11yNode) -> bool {
    matches!(child.role.as_str(), "static" | "label")
        && child.children.is_empty()
        && child.name == parent.name
        && child.value.is_none()
        && child.states.iter().all(|state| state == "enabled")
}

/// A cell that says all there is to it in its name.
fn is_plain_cell(n: &A11yNode) -> bool {
    matches!(n.role.as_str(), "text" | "label" | "static" | "table_cell")
        && n.children.is_empty()
        && n.bbox.is_none()
        && n.omitted_children.is_none()
        && !n.states.iter().any(|state| state == "editable")
        && n.value.as_ref().is_none_or(|value| *value == n.name)
}

/// The cells of a table, one line per row: `[r1] row "North" | [r2] "120"`.
fn format_rows(cells: &[A11yNode], columns: usize, indent: usize, out: &mut String) {
    for row in cells.chunks(columns) {
        for (i, cell) in row.iter().enumerate() {
            out.push_str(&if i == 0 { "  ".repeat(indent) } else { " | ".into() });
            out.push_str(&format!("[{}]{}", cell.ref_id, if i == 0 { " row" } else { "" }));
            out.push_str(&format!(" \"{}\"", cell.name.replace('"', "\\\"")));
            for st in cell.states.iter().filter(|st| *st != "enabled") {
                out.push(' ');
                out.push_str(st);
            }
        }
        out.push('\n');
    }
}

/// One line per element. The entries of a menu bar's menus share the line of their menu:
/// office applications have hundreds, one line each would be most of the tree.
fn format_nodes(nodes: &[A11yNode], indent: usize, in_menu_bar: bool, out: &mut String) {
    for n in nodes {
        for _ in 0..indent {
            out.push_str("  ");
        }
        out.push_str(&format!("[{}] {}", n.ref_id, n.role));
        if !n.name.is_empty() {
            out.push_str(&format!(" \"{}\"", n.name.replace('"', "\\\"")));
        }
        // "enabled" is on nearly every node, so it says nothing worth its tokens.
        for st in n.states.iter().filter(|st| *st != "enabled") {
            out.push(' ');
            out.push_str(st);
        }
        if let Some(value) = &n.value {
            out.push_str(&format!(" value={value:?}"));
        }
        // Redundant next to a complete value.
        let shown = n.value.as_ref().map(|v| v.chars().count());
        if let Some(len) = n.value_len.filter(|len| shown != Some(*len)) {
            out.push_str(&format!(" value_len={len}"));
        }
        if let Some(b) = n.bbox {
            out.push_str(&format!(" bbox={},{},{},{}", b.x, b.y, b.width, b.height));
        }
        if let Some(n) = n.omitted_children {
            out.push_str(&format!(" children_not_listed={n}"));
        }
        let in_menu_bar = in_menu_bar || n.role == "menu_bar";
        let folds = in_menu_bar && n.role == "menu";
        let (entries, below): (Vec<&A11yNode>, Vec<&A11yNode>) =
            n.children.iter().partition(|child| folds && is_plain_entry(child));
        for (i, entry) in entries.iter().filter(|entry| !entry.name.trim().is_empty()).enumerate() {
            out.push_str(if i == 0 { " items: " } else { " " });
            out.push_str(&format!("[{}] \"{}\"", entry.ref_id, entry.name.trim().replace('"', "\\\"")));
            for st in entry.states.iter().filter(|st| *st != "enabled") {
                out.push(' ');
                out.push_str(st);
            }
            if entry.role == "menu" {
                out.push_str(" submenu");
            }
        }
        out.push('\n');
        if let Some(columns) = n.columns.filter(|_| n.children.iter().all(is_plain_cell)) {
            format_rows(&n.children, columns, indent + 1, out);
            continue;
        }
        // What the window shows comes first: readers who cut a long tree short lose the menus.
        let (menus, content): (Vec<&A11yNode>, Vec<&A11yNode>) =
            below.into_iter().partition(|child| child.role == "menu_bar");
        for child in content.into_iter().chain(menus).filter(|child| !repeats(n, child)) {
            format_nodes(std::slice::from_ref(child), indent + 1, in_menu_bar, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_node(ref_id: &str, name: &str, actions: Vec<&str>, bbox: Option<Rect>) -> A11yNode {
        A11yNode {
            ref_id: ref_id.into(),
            role: "push_button".into(),
            name: name.into(),
            states: vec!["enabled".into()],
            value_len: None,
            value: None,
            bbox,
            actions: actions.into_iter().map(String::from).collect(),
            omitted_children: None,
            columns: None,
            children: vec![],
        }
    }

    fn mk_ref(path: &str, bbox: Option<Rect>) -> ResolvedRef {
        ResolvedRef {
            window_id: "w1".into(),
            pid: 42,
            bus_name: ":1.99".into(),
            object_path: path.into(),
            bbox,
            actions: vec![],
            is_text: false,
            is_plain_button: false,
            is_prose: false,
            is_sheet: false,
            canvas: (1280, 720),
        }
    }

    fn compute_hash(nodes: &[A11yNode], refs: &HashMap<(String, String), ResolvedRef>) -> String {
        let mut h = blake3::Hasher::new();
        hash_nodes(nodes, "w1", refs, &mut h);
        h.finalize().to_hex().to_string()
    }

    #[test]
    fn menu_bar_entries_share_a_line() {
        let node = |id: &str, role: &str, name: &str, children| A11yNode {
            role: role.into(),
            children,
            ..mk_node(id, name, vec![], None)
        };
        let file = node("r1", "menu", "File", vec![
            node("r2", "menu_item", "Open...   ", vec![]),
            node("r3", "menu_item", "", vec![]),
            node("r4", "menu", "Recent", vec![]),
            node("r5", "menu", "Export", vec![node("r6", "menu_item", "PDF", vec![])]),
        ]);
        let title = node("r10", "heading", "Orders", vec![node("r11", "static", "Orders", vec![])]);
        let mut out = String::new();
        format_nodes(&[title], 0, false, &mut out);
        assert_eq!(out, "[r10] heading \"Orders\"\n");
        let choice = node("r7", "menu", "Colour", vec![node("r8", "menu_item", "Red", vec![])]);
        let mut out = String::new();
        format_nodes(&[node("r9", "menu_bar", "", vec![file]), choice], 0, false, &mut out);
        assert_eq!(out, "[r9] menu_bar\n  [r1] menu \"File\" items: [r2] \"Open...\" [r4] \"Recent\" submenu\n    \
                         [r5] menu \"Export\" items: [r6] \"PDF\"\n[r7] menu \"Colour\"\n  [r8] menu_item \"Red\"\n");
    }

    #[test]
    fn plain_tables_are_listed_by_row() {
        let cell = |id: &str, name: &str| A11yNode { role: "text".into(), ..mk_node(id, name, vec![], None) };
        let cells = vec![cell("r1", "1"), cell("r2", "Region"), cell("r3", "2"), cell("r4", "North")];
        let mut table = mk_node("r5", "Preview", vec![], None);
        (table.role, table.columns, table.children) = ("table".into(), Some(2), cells);
        let mut out = String::new();
        format_nodes(&[table.clone()], 0, false, &mut out);
        assert_eq!(out, "[r5] table \"Preview\"\n  [r1] row \"1\" | [r2] \"Region\"\n  [r3] row \"2\" | [r4] \"North\"\n");
        table.children[3].states.push("editable".into());
        out.clear();
        format_nodes(&[table], 0, false, &mut out);
        assert_eq!(out.lines().count(), 5);
    }

    #[test]
    fn menu_bars_come_last() {
        let node = |id: &str, role: &str, children| A11yNode { role: role.into(), children, ..mk_node(id, "", vec![], None) };
        let frame = node("r1", "frame", vec![node("r2", "menu_bar", vec![]), node("r3", "table", vec![])]);
        let mut out = String::new();
        format_nodes(&[frame], 0, false, &mut out);
        assert_eq!(out, "[r1] frame\n  [r3] table\n  [r2] menu_bar\n");
    }

    #[test]
    fn hash_nodes_detects_identity_reorder_bbox_and_action_changes() {
        let bbox_a = Some(Rect { x: 10, y: 10, width: 50, height: 20 });
        let bbox_b = Some(Rect { x: 20, y: 10, width: 50, height: 20 });

        let n1 = mk_node("r1", "OK", vec!["click"], bbox_a);
        let n2 = mk_node("r2", "OK", vec!["click"], bbox_a);
        let mut refs = HashMap::new();
        refs.insert(("w1".into(), "r1".into()), mk_ref("/obj/1", bbox_a));
        refs.insert(("w1".into(), "r2".into()), mk_ref("/obj/2", bbox_a));

        let h_orig = compute_hash(&[n1.clone(), n2.clone()], &refs);
        // Swapping identical siblings must change the hash (A2)
        let h_swapped = compute_hash(&[n2.clone(), n1.clone()], &refs);
        assert_ne!(h_orig, h_swapped, "sibling reorder must change hash");

        // Moving bbox only (even when node.bbox is None, resolved.bbox changes) must change hash (A3)
        let n1_no_bbox = mk_node("r1", "OK", vec!["click"], None);
        let mut refs_moved = refs.clone();
        refs_moved.insert(("w1".into(), "r1".into()), mk_ref("/obj/1", bbox_b));
        let h_before_move = compute_hash(&[n1_no_bbox.clone()], &refs);
        let h_after_move = compute_hash(&[n1_no_bbox], &refs_moved);
        assert_ne!(h_before_move, h_after_move, "bbox-only change must change hash");

        // Changing actions only must change hash (A3)
        let n1_alt_action = mk_node("r1", "OK", vec!["activate"], bbox_a);
        let h_alt_action = compute_hash(&[n1_alt_action, n2], &refs);
        assert_ne!(h_orig, h_alt_action, "action-only change must change hash");
    }

    #[test]
    fn pruner_preserves_stateful_anonymous_containers() {
        assert!(should_prune_layout_box(Role::Panel, "", &[], None, &[]));
        assert!(should_prune_layout_box(
            Role::Panel,
            "",
            &[],
            None,
            &["enabled".into()]
        ));
        assert!(!should_prune_layout_box(
            Role::Panel,
            "",
            &[],
            None,
            &["enabled".into(), "focused".into()]
        ));
        assert!(!should_prune_layout_box(
            Role::Grouping,
            "",
            &[],
            None,
            &["selected".into()]
        ));
    }

    #[test]
    fn gtk3_shortcuts_are_parsed() {
        let parsed = parse_gtk3_shortcut("a;<Alt>f:a;<Primary><Shift>s");
        assert_eq!(parsed, Some(("s".into(), vec![Modifier::Ctrl, Modifier::Shift])));
        for unusable in ["", "u;<Alt>e:u;", "p;<Alt>t:p;p", "x;;<Hyper>x"] {
            assert_eq!(parse_gtk3_shortcut(unusable), None, "{unusable}");
        }
    }

    #[test]
    fn multi_line_names_are_joined() {
        assert_eq!(one_line("Pen Tool\n\n Draw lines (B)\n"), "Pen Tool - Draw lines (B)");
        assert_eq!(one_line(""), "");
    }

    #[test]
    fn notebook_page_offsets_are_counted_once() {
        let r = |x, y, width, height| Rect { x, y, width, height };
        // stack -> page -> its content, as reported by GTK4 for a 24px margin
        let (stack, page, content) = (r(0, 76, 1278, 642), r(24, 100, 1230, 594), r(48, 124, 1230, 594));
        assert_eq!(duplicated_step(content, page, stack), (24, 24));
        // an ordinary child filling its parent, and an ordinary inset child
        assert_eq!(duplicated_step(page, page, stack), (0, 0));
        assert_eq!(duplicated_step(r(48, 124, 1182, 546), page, stack), (0, 0));
    }

    #[test]
    fn long_runs_of_blank_items_are_counted() {
        let raw_node = |path: String, role, name: &str, children| RawNode {
            id: (":1.1".into(), path),
            role,
            name: name.into(),
            states: vec![],
            value_len: None,
            value: None,
            showing: true,
            scrolls: false,
            web: false,
            embedded: false,
            bbox: None,
            actions: vec![],
            omitted_children: None,
            columns: None,
            child_ids: vec![],
            children,
        };
        let mut raw = vec![raw_node("/t".into(), Role::Table, "", (1..=30).collect())];
        raw.extend((1..=30).map(|i| {
            let name = if i == 7 { "Red" } else { "" };
            raw_node(format!("/{i}"), Role::ListItem, name, if i == 1 { vec![31] } else { vec![] })
        }));
        raw.push(raw_node("/d".into(), Role::DrawingArea, "", vec![]));
        let dropped = drop_blank_items(&mut raw);
        assert_eq!(raw[0].children, vec![7]);
        assert_eq!(raw[0].omitted_children, Some(29));
        assert!(dropped[1] && dropped[31] && !dropped[7] && !dropped[0]);
    }

    #[test]
    fn build_tree_prunes_layout_and_drops_deepest_nodes_at_the_cap() {
        let raw_node = |path: String, role, name: &str, children| RawNode {
            id: (":1.1".into(), path),
            role,
            name: name.into(),
            states: vec![],
            value_len: None,
            value: None,
            showing: true,
            scrolls: false,
            web: false,
            embedded: false,
            bbox: None,
            actions: vec![],
            omitted_children: None,
            columns: None,
            child_ids: vec![],
            children,
        };
        // window -> [anonymous panel -> many labels, "Status"], in fetch (breadth-first) order
        let labels = MAX_NODES + 50;
        let mut raw = vec![
            raw_node("/win".into(), Role::Frame, "win", vec![1, 2]),
            raw_node("/panel".into(), Role::Panel, "", (3..3 + labels).collect()),
            raw_node("/status".into(), Role::Label, "Status", vec![]),
        ];
        raw.extend((0..labels).map(|i| raw_node(format!("/l{i}"), Role::Label, "x", vec![])));
        let mut crawl = CrawlState {
            emitted: 0,
            next_seq: 0,
            existing_ids: HashMap::new(),
            seen_ids: HashMap::new(),
            refs: HashMap::new(),
        };
        let roots = [(":1.1".to_string(), "/win".to_string())];
        let tree = build_tree(&mut raw, &roots, "w1", 1, (1280, 720), false, &mut crawl);

        assert_eq!(crawl.emitted, MAX_NODES);
        assert_eq!(tree.len(), 1);
        let window = &tree[0];
        assert_eq!(window.children.len(), MAX_NODES - 1, "panel is pruned, its labels move up");
        assert_eq!(window.children[0].ref_id, "r1", "refs follow reading order");
        assert_eq!(window.children.last().unwrap().name, "Status", "shallow nodes survive the cap");
    }

    #[test]
    fn only_plain_click_verbs_count_as_clicks() {
        for name in ["click", "Click", "Press", "activate", "Toggle", "jump"] {
            assert!(is_click_action(name), "{name}");
        }
        for name in ["window.close", "window.toggle-maximized", "clipboard.copy", "listitem.select"] {
            assert!(!is_click_action(name), "{name}");
        }
    }

    #[test]
    fn crawl_state_allocates_stable_monotonic_refs() {
        let mut c1 = CrawlState {
            emitted: 0,
            next_seq: 0,
            existing_ids: HashMap::new(),
            seen_ids: HashMap::new(),
            refs: HashMap::new(),
        };
        let a = c1.alloc_ref_id(":1.1", "/a");
        let b = c1.alloc_ref_id(":1.1", "/b");
        assert_eq!(a, "r1");
        assert_eq!(b, "r2");

        // Second crawl: /a vanished, /b stayed, /c appeared -> /b keeps r2, /c gets r3 (never reuses r1!)
        let mut c2 = CrawlState {
            emitted: 0,
            next_seq: c1.next_seq,
            existing_ids: c1.seen_ids,
            seen_ids: HashMap::new(),
            refs: HashMap::new(),
        };
        assert_eq!(c2.alloc_ref_id(":1.1", "/b"), "r2");
        assert_eq!(c2.alloc_ref_id(":1.1", "/c"), "r3");
    }

    #[test]
    fn long_web_pages_are_listed_as_far_as_they_are_on_screen() {
        let node = |i: usize, showing, children| RawNode {
            id: (":1.1".to_string(), format!("/n{i}")),
            role: Role::Paragraph,
            name: format!("Clause {i}"),
            states: vec![],
            value_len: None,
            value: None,
            showing,
            scrolls: true,
            web: true,
            embedded: false,
            bbox: None,
            actions: vec![],
            omitted_children: None,
            columns: None,
            child_ids: vec![],
            children,
        };
        let page = |count: usize| {
            let mut raw = vec![node(0, true, (1..=count).collect())];
            raw.extend((1..=count).map(|i| node(i, i <= 20, vec![])));
            raw
        };
        let mut short = page(100);
        assert!(!limit_to_screen(&mut short));
        assert_eq!(short[0].children.len(), 100);

        let mut long = page(600);
        assert!(limit_to_screen(&mut long));
        assert_eq!(long[0].children, (1..=20).collect::<Vec<_>>());
        assert_eq!(long[0].omitted_children, Some(580));
    }

    #[test]
    fn labels_that_repeat_their_control_are_left_out() {
        let node = |role, name: &str, children| RawNode {
            id: (":1.1".to_string(), format!("/{name}")),
            role,
            name: name.to_string(),
            states: vec![],
            value_len: None,
            value: None,
            showing: true,
            scrolls: false,
            web: false,
            embedded: false,
            bbox: None,
            actions: vec![],
            omitted_children: None,
            columns: None,
            child_ids: vec![],
            children,
        };
        let raw = [
            node(Role::Button, "Save", vec![1, 2, 3]),
            node(Role::Label, "Save", vec![]),
            node(Role::Icon, "", vec![]),
            node(Role::Label, "Ctrl+S", vec![]),
        ];
        assert_eq!(repeated_labels(&raw), [false, true, true, false]);
    }
}
