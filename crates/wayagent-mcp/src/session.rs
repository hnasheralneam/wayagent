//! What the agent has already been shown, so that every answer can carry just the news.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};
use tokio::sync::Mutex;
use wayagent_proto::{A11yTree, Action, ClientMessage, ServerEvent, ServerResponse, WaitCondition, WindowInfo};

use crate::client::WayagentClient;

/// Time for the application to answer an action before the first look.
const NOTHING_NEW: &str = "nothing visible in the trees";
const REST_AS_BEFORE: &str = "(new or changed lines, the rest is as before)";
const ANSWER_DELAY: Duration = Duration::from_millis(120);
/// With more, only their number is worth telling.
const MAX_GONE_LISTED: usize = 12;
/// How long the application may take to open the next window after closing its last one.
const SUCCESSOR_LIMIT: Duration = Duration::from_secs(4);
/// Looks at the desktop until two agree; a page that keeps moving is shown as it is.
const MAX_LOOKS: usize = 5;

/// How long to watch the desktop before answering.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// It has to stay the same for this long.
    interval: Duration,
    /// Wait this long for a first change.
    patience: Duration,
}

impl Pace {
    pub const QUICK: Self = Self { interval: Duration::from_millis(100), patience: Duration::ZERO };
    /// A browser shows an empty window before the page.
    pub const LAUNCH: Self = Self { interval: Duration::from_millis(400), patience: Duration::ZERO };

    /// For an agent that expects something slow.
    pub fn patient(patience: Duration) -> Self {
        Self { interval: Duration::from_millis(250), patience }
    }
}

#[derive(Debug, Default)]
struct Shown {
    rev: u64,
    windows: Vec<WindowInfo>,
    /// Lines of each window's tree.
    trees: BTreeMap<String, Vec<String>>,
}

/// One agent's connection. Over HTTP requests may come from several agents, so nothing is
/// remembered there: trees are sent whole and `expected_rev` is required.
#[derive(Debug)]
pub struct Session {
    pub client: WayagentClient,
    shown: Option<Mutex<Shown>>,
}

impl Session {
    pub fn remembering(client: WayagentClient) -> Self {
        Self { client, shown: Some(Mutex::default()) }
    }

    pub fn stateless(client: WayagentClient) -> Self {
        Self { client, shown: None }
    }

    pub async fn last_rev(&self) -> Option<u64> {
        let shown = self.shown.as_ref()?.lock().await;
        (shown.rev > 0).then_some(shown.rev)
    }

    /// The window an action without `window_id` means: the only one there is.
    pub async fn only_window(&self) -> Result<String> {
        let windows = match &self.shown {
            Some(shown) => shown.lock().await.windows.clone(),
            None => Vec::new(),
        };
        match windows.as_slice() {
            [one] => Ok(one.window_id.clone()),
            [] => Err(anyhow!("missing window_id; call desktop_state to list the windows")),
            many => {
                let list: Vec<_> = many.iter().map(|w| format!("{} {:?}", w.window_id, w.title)).collect();
                Err(anyhow!("missing window_id; open windows: {}", list.join(", ")))
            }
        }
    }

    /// The ref of the one element with this name, for agents that name what they see.
    pub async fn ref_named(&self, window_id: &str, name: &str, for_text: bool) -> Result<String> {
        let is_ref = |s: &str| s.strip_prefix('r').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        let name = name.trim().trim_matches(['[', ']']);
        if is_ref(name) {
            return Ok(name.to_string());
        }
        let lines = match &self.shown {
            Some(shown) => shown.lock().await.trees.get(window_id).cloned().unwrap_or_default(),
            None => Vec::new(),
        };
        let lines: Vec<String> = lines.iter().flat_map(|l| elements(l)).collect();
        let lines: Vec<String> = lines.into_iter().filter(|l| !is_window(role(l))).collect();
        let quoted = format!("\"{}\"", name.replace('"', "\\\""));
        let mut found: Vec<&String> = lines.iter().filter(|l| name_of(l) == quoted).collect();
        if found.is_empty() {
            let quoted = quoted.to_lowercase();
            found = lines.iter().filter(|l| name_of(l).to_lowercase() == quoted).collect();
        }
        if found.is_empty() && name.chars().count() > 2 {
            // Browsers often join a control's name with its label or state.
            let part = quoted.trim_matches('"').to_lowercase();
            found = lines.iter().filter(|l| name_of(l).to_lowercase().contains(&part)).collect();
        }
        let editable = |l: &&String| l.split_once(name_of(l)).is_some_and(|(_, state)| state.contains(" editable"));
        if for_text && found.len() > 1 && found.iter().any(editable) {
            found.retain(editable);
        }
        // A label usually repeats the name of the control it belongs to.
        let control = |l: &&String| {
            !matches!(role(l), "label" | "static" | "paragraph" | "section" | "panel" | "heading" | "image")
        };
        if found.len() > 1 && found.iter().any(control) {
            found.retain(control);
        }
        match found.as_slice() {
            [first, _, ..] if nested(&lines, &found) => Ok(ref_of(first).to_string()),
            [one] => Ok(ref_of(one).to_string()),
            [] => Err(anyhow!("no element named {name:?} in {window_id}; use a ref such as \"r5\" from its tree")),
            many => {
                let list: Vec<_> = many.iter().take(8).map(|l| l.trim()).collect();
                Err(anyhow!("{} elements are named {name:?}; use the ref of one: {}", many.len(), list.join("; ")))
            }
        }
    }

    /// An element as the trees show it, without its state: `[r4] button "Continue"`.
    pub async fn labels(&self, window_id: &str) -> BTreeMap<String, String> {
        let Some(shown) = &self.shown else { return BTreeMap::new() };
        let shown = shown.lock().await;
        let lines = shown.trees.get(window_id).into_iter().flatten().flat_map(|l| elements(l));
        lines.map(|l| (ref_of(&l).to_string(), format!("[{}] {} {}", ref_of(&l), role(&l), name_of(&l)).trim_end().to_string())).collect()
    }

    /// Remember a complete answer of `desktop_state`.
    pub async fn remember(&self, response: &ServerResponse) {
        let (Some(shown), ServerResponse::State { state_rev, windows, trees }) = (&self.shown, response) else {
            return;
        };
        let mut shown = shown.lock().await;
        shown.rev = *state_rev;
        shown.windows = windows.clone();
        for tree in trees {
            shown.trees.insert(tree.window_id.clone(), lines_of(&tree.compact_text));
        }
        let open: Vec<_> = windows.iter().map(|w| w.window_id.clone()).collect();
        shown.trees.retain(|id, _| open.contains(id));
    }

    /// The state of the desktop once it stops changing.
    async fn look(&self, pace: Pace) -> Option<(u64, Vec<WindowInfo>, Vec<A11yTree>)> {
        tokio::time::sleep(ANSWER_DELAY).await;
        if self.shown.is_none() {
            // Nothing to compare with, so no way to tell when the change has come.
            tokio::time::sleep(pace.patience).await;
        }
        let deadline = tokio::time::Instant::now() + pace.patience;
        let known = self.last_rev().await;
        let started = tokio::time::Instant::now();
        let had_windows = match &self.shown {
            Some(shown) => !shown.lock().await.windows.is_empty(),
            None => false,
        };
        let mut latest = None;
        let mut looks = 0;
        while looks < MAX_LOOKS {
            if latest.is_some() {
                tokio::time::sleep(pace.interval).await;
            }
            let all = ClientMessage::GetState { window_id: None, include_bboxes: false };
            let Ok((ServerResponse::State { state_rev, windows, trees }, _)) = self.client.call(all).await else {
                break;
            };
            let same = matches!(&latest, Some((rev, _, _)) if *rev == state_rev);
            latest = Some((state_rev, windows, trees));
            // A start window can close before the main one opens.
            if had_windows && latest.as_ref().is_some_and(|(_, w, _)| w.is_empty()) && started.elapsed() < SUCCESSOR_LIMIT {
                continue;
            }
            if known == Some(state_rev) && tokio::time::Instant::now() < deadline {
                continue;
            }
            if same {
                break;
            }
            looks += 1;
        }
        latest
    }

    /// The desktop changed, but does it matter for `actions`? If their elements are what the
    /// agent was shown and no window or dialog opened, returns the revision to go on with.
    /// `started`: the change came after the agent's own first actions.
    pub async fn unaffected(&self, window_id: &str, actions: &[Action], started: bool) -> Option<u64> {
        let refs: Vec<&str> = actions.iter().flat_map(targets).collect();
        if !started && actions.first().is_none_or(|first| targets(first).is_empty()) {
            return None;
        }
        let (rev, windows, trees) = self.look(Pace::QUICK).await?;
        let shown = self.shown.as_ref()?.lock().await;
        if windows.iter().any(|w| shown.windows.iter().all(|old| old.window_id != w.window_id)) {
            return None;
        }
        let before = shown.trees.get(window_id)?;
        let now = lines_of(&trees.iter().find(|t| t.window_id == window_id)?.compact_text);
        same_targets(before, &now, &refs).then_some(rev)
    }

    /// Add to `answer` what is on the desktop now, as far as the agent has not seen it.
    pub async fn add_news(&self, answer: &mut Map<String, Value>, pace: Pace) -> News {
        let Some((rev, windows, mut trees)) = self.look(pace).await else {
            return News::default();
        };
        // A dialog has to be dealt with before the window it covers.
        let is_dialog = |id: &str| windows.iter().any(|w| w.window_id == id && w.parent_window_id.is_some());
        trees.sort_by_key(|t| !is_dialog(&t.window_id));
        let nothing = Shown::default();
        let mut guard = match &self.shown {
            Some(shown) => Some(shown.lock().await),
            None => None,
        };
        let before = guard.as_deref().unwrap_or(&nothing);

        answer.insert("state_rev".into(), json!(rev));
        let outline = |w: &[WindowInfo]| w.iter().map(|w| (w.window_id.clone(), w.title.clone())).collect::<Vec<_>>();
        if outline(&windows) != outline(&before.windows) {
            answer.insert("windows".into(), json!(windows.iter().map(describe).collect::<Vec<_>>()));
        }
        let mut now = BTreeMap::new();
        let mut news = Vec::new();
        let mut unlisted = None;
        for tree in &trees {
            let lines = lines_of(&tree.compact_text);
            if !before.trees.contains_key(&tree.window_id) && !lines.iter().any(|l| can_be_used(l)) {
                unlisted = Some(tree.window_id.clone());
            }
            if let Some(text) = difference(before.trees.get(&tree.window_id), &lines) {
                news.push(format!("{} {:?} {text}", tree.window_id, tree.title));
            }
            now.insert(tree.window_id.clone(), lines);
        }
        let nothing_new = news.is_empty();
        let news = if nothing_new { NOTHING_NEW.to_string() } else { news.join("\n") };
        answer.insert("changes".into(), json!(news));

        if let Some(shown) = guard.as_deref_mut() {
            *shown = Shown { rev, windows, trees: now };
        }
        drop(guard);
        if let Some(request) = self.pending_portal().await {
            answer.insert("portal_request".into(), request);
        }
        News { nothing_new, unlisted }
    }

    async fn pending_portal(&self) -> Option<Value> {
        let now = ClientMessage::WaitFor { condition: WaitCondition::PortalRequest, timeout_ms: 0 };
        match self.client.call(now).await {
            Ok((ServerResponse::WaitResult { matched: true, event: Some(event) }, _)) => {
                matches!(event, ServerEvent::PortalRequest { .. }).then(|| json!(event))
            }
            _ => None,
        }
    }
}

/// What `add_news` found, for deciding whether a picture says more.
#[derive(Debug, Default)]
pub struct News {
    pub nothing_new: bool,
    /// A new window whose tree has nothing to operate, such as a canvas.
    pub unlisted: Option<String>,
}

/// Say what was done last if nothing in the trees shows it: no line changed, or only those of
/// the fields that were typed into. Without that, agents doubt that a click arrived.
pub fn without_effect(actions: &[Action], changes: &str, name: impl Fn(&str) -> String) -> Option<String> {
    let typed: Vec<&str> = actions.iter().filter(|a| matches!(a, Action::TypeText { .. })).flat_map(targets).collect();
    let quiet = changes == NOTHING_NEW
        || !changes.contains("(whole tree)")
            && changes.lines().all(|l| l.ends_with(REST_AS_BEFORE) || typed.contains(&ref_of(l)));
    let done = match actions.last().filter(|_| quiet)? {
        Action::ClickRef { ref_id, .. } => format!("clicked {}", name(ref_id)),
        Action::DoubleClick { ref_id: Some(ref_id), .. } => format!("double-clicked {}", name(ref_id)),
        Action::ClickPos { x, y, .. } => format!("clicked at {x},{y}"),
        Action::Drag { x1, y1, x2, y2, .. } => format!("dragged from {x1},{y1} to {x2},{y2}"),
        Action::PressKey { keysym, modifiers } if modifiers.is_empty() => format!("pressed {keysym}"),
        Action::TypeText { submit: true, .. } => "pressed Return".into(),
        _ => return None,
    };
    Some(if changes == NOTHING_NEW {
        format!("{done}; {NOTHING_NEW}")
    } else {
        format!("{changes}\n{done}; nothing else changed in the trees")
    })
}

fn targets(action: &Action) -> Vec<&str> {
    match action {
        Action::ClickRef { ref_id, .. } | Action::DoubleClick { ref_id: Some(ref_id), .. } => vec![ref_id],
        Action::TypeText { ref_id: Some(ref_id), .. } => vec![ref_id],
        Action::DragRef { from_ref, to_ref, .. } => vec![from_ref, to_ref],
        _ => Vec::new(),
    }
}

/// Whether the elements are still what they were and no dialog appeared inside the window.
fn same_targets(before: &[String], now: &[String], refs: &[&str]) -> bool {
    let identity = |lines: &[String]| -> BTreeMap<String, String> {
        let elements = lines.iter().flat_map(|l| elements(l));
        elements.map(|e| (ref_of(&e).to_string(), format!("{} {}", role(&e), name_of(&e)))).collect()
    };
    let (before, now) = (identity(before), identity(now));
    let dialog = |what: &str| ["dialog", "alert", "file_chooser"].contains(&what.split(' ').next().unwrap_or(""));
    refs.iter().all(|r| before.contains_key(*r) && before.get(*r) == now.get(*r))
        && !now.iter().any(|(id, what)| dialog(what) && !before.contains_key(id))
}

fn can_be_used(line: &str) -> bool {
    match role(line) {
        "button" => !matches!(name_of(line), "\"Close\"" | "\"Minimize\"" | "\"Maximize\""),
        "application" | "frame" | "window" | "panel" | "label" | "static" | "image" | "icon" | "drawing_area"
        | "canvas" | "section" | "separator" | "heading" => false,
        _ => true,
    }
}

/// The name of the element with its quotes.
fn name_of(line: &str) -> &str {
    let Some(start) = line.find(" \"").map(|i| i + 1) else {
        return "";
    };
    let mut escaped = false;
    for (i, c) in line[start + 1..].char_indices() {
        match c {
            '"' if !escaped => return &line[start..start + i + 2],
            _ => escaped = c == '\\' && !escaped,
        }
    }
    ""
}

fn depth(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Whether each element contains the next: rows often repeat the name of their cell.
fn nested(lines: &[String], found: &[&String]) -> bool {
    found.windows(2).all(|pair| {
        let at = |l: &String| lines.iter().position(|other| std::ptr::eq(other, l)).unwrap_or(0);
        lines[at(pair[0]) + 1..=at(pair[1])].iter().all(|l| depth(l) > depth(pair[0]))
    })
}

fn describe(w: &WindowInfo) -> Value {
    let mut about = json!({ "window_id": w.window_id, "title": w.title, "app_id": w.app_id });
    if let Some(parent) = &w.parent_window_id {
        about["dialog_of"] = json!(parent);
    }
    if w.privacy_locked {
        about["privacy_locked"] = json!(true);
    }
    about
}

fn lines_of(compact: &str) -> Vec<String> {
    compact.lines().filter(|l| !l.starts_with('#')).map(String::from).collect()
}

fn ref_of(line: &str) -> &str {
    line.trim_start().strip_prefix('[').and_then(|l| l.split(']').next()).unwrap_or("")
}

fn role(line: &str) -> &str {
    line.trim_start().split(' ').nth(1).unwrap_or("")
}

/// Windows often carry the name of the button that the agent means.
fn is_window(role: &str) -> bool {
    matches!(role, "application" | "frame" | "window" | "dialog" | "alert" | "file_chooser" | "root_pane")
}

/// The elements a line describes: itself, for a menu the entries it lists, for a row its cells.
fn elements(line: &str) -> Vec<String> {
    if role(line) == "row" {
        let cells = line.trim_start().split(" | [r").enumerate();
        return cells
            .filter_map(|(i, cell)| {
                let (id, rest) = cell.split_once("] ")?;
                let id = id.trim_start_matches("[r");
                Some(format!("[r{id}] cell {}", if i == 0 { rest.strip_prefix("row ")? } else { rest }))
            })
            .collect();
    }
    let Some((menu, items)) = menu_items(line) else {
        return vec![line.to_string()];
    };
    let mut all = vec![menu.to_string()];
    for item in items.split(" [r") {
        let item = item.strip_prefix("[r").unwrap_or(item);
        if let Some((number, rest)) = item.split_once("] ") {
            all.push(format!("[r{number}] menu_item {rest}"));
        }
    }
    all
}

fn menu_items(line: &str) -> Option<(&str, &str)> {
    (role(line) == "menu").then(|| line.split_once(" items: "))?
}

/// What to tell about a window: the whole tree if it is new or mostly different, otherwise
/// the lines that are new or changed and the refs that are gone.
fn difference(before: Option<&Vec<String>>, now: &[String]) -> Option<String> {
    let Some(before) = before else {
        return Some(format!("(whole tree)\n{}", now.join("\n")));
    };
    let old: BTreeMap<&str, &str> = before.iter().map(|l| (ref_of(l), l.trim())).collect();
    let is_news = |line: &&String| match old.get(ref_of(line)) {
        // Entries of closed menus change all the time ("Undo: Input").
        Some(was) => *was != line.trim() && !(menu_items(line).is_some() && menu_items(was).is_some()),
        None => true,
    };
    let new: Vec<&String> = now.iter().filter(is_news).collect();
    let listed: Vec<String> = now.iter().flat_map(|l| elements(l)).collect();
    let refs: std::collections::BTreeSet<&str> = listed.iter().map(|l| ref_of(l)).collect();
    let gone: Vec<&str> = before.iter().map(|l| ref_of(l)).filter(|r| !refs.contains(r)).collect();
    if new.is_empty() && gone.is_empty() {
        return None;
    }
    if new.len() * 10 > now.len() * 9 {
        return Some(format!("(whole tree)\n{}", now.join("\n")));
    }
    let mut text = String::from(REST_AS_BEFORE);
    for line in new {
        text.push('\n');
        text.push_str(line);
    }
    if gone.len() > MAX_GONE_LISTED {
        text.push_str(&format!("\ngone: {} elements", gone.len()));
    } else if !gone.is_empty() {
        text.push_str(&format!("\ngone: {}", gone.join(" ")));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(String::from).collect()
    }

    #[test]
    fn actions_without_effect_are_named() {
        let typed = Action::TypeText { ref_id: Some("r2".into()), text: "5".into(), replace: None, submit: false };
        let click = Action::ClickRef { ref_id: "r4".into(), button: Default::default() };
        let name = |r: &str| format!("[{r}] button \"Next\"");
        let field = format!("w1 \"x\" {REST_AS_BEFORE}\n  [r2] text \"Sum\" value=\"5\"");
        let both = [typed.clone(), click.clone()];
        let note = without_effect(&both, &field, name).unwrap();
        assert!(note.starts_with(&field) && note.ends_with("clicked [r4] button \"Next\"; nothing else changed in the trees"));
        assert_eq!(without_effect(&both, &format!("{field}\n  [r1] label \"Done\""), name), None);
        assert_eq!(without_effect(&both, &format!("{field}\ngone: r9"), name), None);
        assert_eq!(without_effect(&[typed], &field, name), None);
        assert!(without_effect(&[click], NOTHING_NEW, name).unwrap().starts_with("clicked [r4]"));
    }

    #[test]
    fn rows_list_their_cells() {
        let cells = elements("  [r1] row \"1\" | [r2] \"Region\" selected | [r3] \"\"");
        assert_eq!(cells, ["[r1] cell \"1\"", "[r2] cell \"Region\" selected", "[r3] cell \"\""]);
    }

    #[test]
    fn only_news_is_reported() {
        let before = lines("[r1] frame\n  [r2] entry \"Name\" value=\"a\"\n  [r3] button \"Save\"\n  [r4] label \"x\"");
        assert_eq!(difference(Some(&before), &before), None);
        let nested = lines("[r1] frame\n    [r2] entry \"Name\" value=\"a\"\n    [r3] button \"Save\"\n    [r4] label \"x\"");
        assert_eq!(difference(Some(&before), &nested), None, "indentation alone is no news");
        let after = lines("[r1] frame\n  [r2] entry \"Name\" value=\"b\"\n  [r3] button \"Save\"");
        assert_eq!(
            difference(Some(&before), &after).unwrap(),
            "(new or changed lines, the rest is as before)\n  [r2] entry \"Name\" value=\"b\"\ngone: r4"
        );
        let menu = lines("[r1] menu \"Edit\" items: [r2] \"Undo\" [r3] \"More\" submenu");
        let undo = lines("[r1] menu \"Edit\" items: [r2] \"Undo: Input\" [r3] \"More\" submenu");
        assert_eq!(difference(Some(&menu), &undo), None);
        assert!(difference(None, &after).unwrap().starts_with("(whole tree)\n[r1]"));
    }

    #[test]
    fn a_change_elsewhere_does_not_stop_actions() {
        let before = lines("[r1] frame \"Shop\"\n  [r2] combo_box \"Size\" expanded\n  [r3] button \"Buy\"");
        let closed = lines("[r1] frame \"Shop\"\n  [r2] combo_box \"Size\"\n  [r3] button \"Buy\" focused");
        assert!(same_targets(&before, &closed, &["r2", "r3"]));
        assert!(!same_targets(&before, &closed, &["r9"]));
        let renamed = lines("[r1] frame \"Shop\"\n  [r3] button \"Buy 10\"");
        assert!(!same_targets(&before, &renamed, &["r3"]));
        let asked = lines("[r1] frame \"Shop\"\n  [r3] button \"Buy\"\n  [r4] dialog \"Sure?\"");
        assert!(!same_targets(&before, &asked, &["r3"]));
        assert_eq!(name_of(r#"[r1] button "Say \"hi\"" focused"#), r#""Say \"hi\"""#);
    }

    #[tokio::test]
    async fn elements_are_found_by_name() {
        let session = Session::remembering(WayagentClient::new("/nonexistent"));
        let tree = "[r0] frame \"save\"\n[r20] file_chooser \"Save\"\n[r1] label \"Save\"\n[r2] button \"Save\"\n[r3] button \"Open\"\n[r4] button \"Open\"\n\
                    [r5] menu \"File\" items: [r6] \"Save As...\" [r8] \"Recent\" submenu\n\
                    [r9] table_cell \"a.txt\"\n  [r10] table_cell \"a.txt\"\n\
                    [r11] text \"Name\" focused editable value=\"x\"\n[r12] table_column_header \"Name\"";
        session.shown.as_ref().unwrap().lock().await.trees.insert("w1".into(), lines(tree));
        assert_eq!(session.ref_named("w1", "save", false).await.unwrap(), "r2");
        assert_eq!(session.ref_named("w1", "Open Rec", false).await.unwrap_err().to_string().contains("no element"), true);
        assert_eq!(session.ref_named("w1", "Save As...", false).await.unwrap(), "r6");
        assert_eq!(session.ref_named("w1", "a.txt", false).await.unwrap(), "r9");
        assert_eq!(session.ref_named("w1", "Recent", false).await.unwrap(), "r8");
        assert_eq!(session.ref_named("w1", "[r7]", false).await.unwrap(), "r7");
        assert!(session.ref_named("w1", "Open", false).await.unwrap_err().to_string().contains("r4"));
        assert!(session.ref_named("w1", "Name", false).await.is_err());
        assert_eq!(session.ref_named("w1", "Name", true).await.unwrap(), "r11");
        assert!(session.ref_named("w1", "Quit", false).await.is_err());
    }
}
