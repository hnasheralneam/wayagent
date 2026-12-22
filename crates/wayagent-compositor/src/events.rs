use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use tokio::sync::{broadcast, watch};
use wayagent_proto::ServerEvent;

/// Maximum number of events kept for replay by `desktop_wait`.
const HISTORY_CAP: usize = 512;

/// `broadcast::Sender` plus a bounded replay buffer.
///
/// A plain broadcast channel only delivers events to receivers that subscribed
/// *before* they were sent, so `desktop_wait` used to miss anything that
/// happened while the agent was doing other work (only portals replayed their
/// pending requests). Keeping a short history lets waits match events that
/// already happened, which is what `window_opened` / `tree_changed` callers
/// expect from the handbook workflow.
#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<ServerEvent>,
    history: Arc<Mutex<VecDeque<ServerEvent>>>,
    commits: watch::Sender<()>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity);
        Self {
            tx,
            history: Arc::new(Mutex::new(VecDeque::new())),
            commits: watch::Sender::new(()),
        }
    }

    /// Tell active `tree_changed` waits that some window content changed.
    pub fn notify_commit(&self) {
        self.commits.send_replace(());
    }

    pub fn subscribe_commits(&self) -> watch::Receiver<()> {
        self.commits.subscribe()
    }

    /// Record + broadcast an event. Mirrors `broadcast::Sender::send` so
    /// existing `let _ = ...send(...)` call sites keep working unchanged.
    pub fn send(&self, event: ServerEvent) -> Result<usize, broadcast::error::SendError<ServerEvent>> {
        {
            let mut history = self.history.lock().unwrap();
            if history.len() >= HISTORY_CAP {
                history.pop_front();
            }
            history.push_back(event.clone());
        }
        self.tx.send(event)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.tx.subscribe()
    }

    /// Raw sender for crates that only need to *publish* (e.g. the portal).
    pub fn sender(&self) -> broadcast::Sender<ServerEvent> {
        self.tx.clone()
    }

    /// Replay buffer, oldest first.
    pub fn history(&self) -> Vec<ServerEvent> {
        self.history.lock().unwrap().iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened(rev: u64, id: &str) -> ServerEvent {
        ServerEvent::WindowOpened {
            state_rev: rev,
            window_id: id.to_string(),
            app_id: "org.example.App".to_string(),
            title: id.to_string(),
        }
    }

    #[test]
    fn history_replays_every_event_oldest_first() {
        let bus = EventBus::new(16);
        let _rx = bus.subscribe();
        bus.send(opened(1, "w1")).unwrap();
        bus.send(opened(2, "w2")).unwrap();
        let history = bus.history();
        assert_eq!(history.len(), 2);
        assert!(matches!(&history[0], ServerEvent::WindowOpened { state_rev: 1, .. }));
        assert!(matches!(&history[1], ServerEvent::WindowOpened { state_rev: 2, .. }));
    }

    #[test]
    fn history_stays_bounded() {
        let bus = EventBus::new(16);
        let _rx = bus.subscribe();
        for rev in 0..(HISTORY_CAP as u64 + 50) {
            let _ = bus.send(opened(rev, "w1"));
        }
        let history = bus.history();
        assert_eq!(history.len(), HISTORY_CAP);
        // Oldest events were dropped, newest retained.
        assert!(matches!(&history[0], ServerEvent::WindowOpened { state_rev: 50, .. }));
    }

    #[test]
    fn subscribers_still_receive_live_events() {
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe();
        bus.send(opened(7, "w1")).unwrap();
        let ev = rx.try_recv().unwrap();
        assert!(matches!(ev, ServerEvent::WindowOpened { state_rev: 7, .. }));
    }
}
