//! Dashboard state, kept separate from rendering.
//!
//! Everything the UI shows lives here as plain data with plain transitions, so
//! the interesting behaviour — selection, filtering, what happens when the peer
//! list changes under a moved cursor — is testable without a terminal.

use std::time::{Duration, Instant};

use lmm_core::{Capabilities, Limits};
use lmm_net::Advertisement;

/// Which pane has focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Peers,
    Jobs,
    Machine,
}

impl Tab {
    pub const ALL: [Tab; 3] = [Tab::Peers, Tab::Jobs, Tab::Machine];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Peers => "Peers",
            Tab::Jobs => "Jobs",
            Tab::Machine => "Machine",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    pub fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Whether this node is currently offering capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeState {
    Off,
    Starting,
    Serving { accepting: bool },
    Stopping,
}

impl ServeState {
    pub fn label(self) -> &'static str {
        match self {
            ServeState::Off => "off",
            ServeState::Starting => "starting…",
            ServeState::Serving { accepting: true } => "serving",
            ServeState::Serving { accepting: false } => "paused",
            ServeState::Stopping => "stopping…",
        }
    }

    /// Whether a toggle keypress should be accepted right now.
    ///
    /// Refusing during a transition prevents a fast double-press from
    /// interleaving a start and a stop.
    pub fn is_settled(self) -> bool {
        matches!(self, ServeState::Off | ServeState::Serving { .. })
    }
}

/// A transient message shown to the user.
#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    shown_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

impl Toast {
    pub fn new(text: impl Into<String>, kind: ToastKind) -> Self {
        Self {
            text: text.into(),
            kind,
            shown_at: Instant::now(),
        }
    }

    /// How long this toast stays up.
    ///
    /// Errors linger, because a message that vanishes before it is read is
    /// worse than none — the user knows something happened but not what.
    pub fn lifetime(&self) -> Duration {
        match self.kind {
            ToastKind::Error => Duration::from_secs(10),
            _ => Duration::from_secs(4),
        }
    }

    pub fn is_expired(&self) -> bool {
        self.shown_at.elapsed() > self.lifetime()
    }
}

/// The whole dashboard state.
pub struct App {
    pub tab: Tab,
    pub peers: Vec<Advertisement>,
    pub jobs: Vec<lmm_core::Job>,
    pub capabilities: Capabilities,
    pub limits: Limits,
    pub serve_state: ServeState,
    pub peer_id: String,

    /// Index into the current list. Kept valid by [`Self::clamp_selection`].
    pub selected: usize,
    pub toast: Option<Toast>,
    pub should_quit: bool,
    pub show_help: bool,

    /// When peers were last refreshed, for the status line.
    pub last_refresh: Option<Instant>,
}

impl App {
    pub fn new(capabilities: Capabilities, limits: Limits, peer_id: String) -> Self {
        Self {
            tab: Tab::Peers,
            peers: Vec::new(),
            jobs: Vec::new(),
            capabilities,
            limits,
            serve_state: ServeState::Off,
            peer_id,
            selected: 0,
            toast: None,
            should_quit: false,
            show_help: false,
            last_refresh: None,
        }
    }

    /// Number of rows in the focused list.
    pub fn row_count(&self) -> usize {
        match self.tab {
            Tab::Peers => self.peers.len(),
            Tab::Jobs => self.jobs.len(),
            Tab::Machine => 0,
        }
    }

    pub fn select_next(&mut self) {
        let n = self.row_count();
        if n == 0 {
            return;
        }
        // Wrap, so holding the key never dead-ends at the bottom.
        self.selected = (self.selected + 1) % n;
    }

    pub fn select_prev(&mut self) {
        let n = self.row_count();
        if n == 0 {
            return;
        }
        self.selected = (self.selected + n - 1) % n;
    }

    pub fn select_first(&mut self) {
        self.selected = 0;
    }

    pub fn select_last(&mut self) {
        self.selected = self.row_count().saturating_sub(1);
    }

    pub fn next_tab(&mut self) {
        self.tab = self.tab.next();
        self.selected = 0;
    }

    pub fn prev_tab(&mut self) {
        self.tab = self.tab.prev();
        self.selected = 0;
    }

    /// Replace the peer list, preserving the user's cursor where possible.
    ///
    /// Peers refresh on a timer. Resetting the selection each time would yank
    /// the cursor out from under someone mid-scroll, so it follows the peer it
    /// was on and only falls back to an index when that peer disappears.
    pub fn set_peers(&mut self, peers: Vec<Advertisement>) {
        let anchor = self
            .peers
            .get(self.selected)
            .map(|p| p.peer_id.clone())
            .filter(|_| self.tab == Tab::Peers);

        self.peers = peers;
        self.last_refresh = Some(Instant::now());

        if let Some(id) = anchor {
            if let Some(idx) = self.peers.iter().position(|p| p.peer_id == id) {
                self.selected = idx;
                return;
            }
        }
        self.clamp_selection();
    }

    pub fn set_jobs(&mut self, jobs: Vec<lmm_core::Job>) {
        self.jobs = jobs;
        self.clamp_selection();
    }

    /// Keep the cursor inside the list after it shrinks.
    fn clamp_selection(&mut self) {
        let n = self.row_count();
        if n == 0 {
            self.selected = 0;
        } else if self.selected >= n {
            self.selected = n - 1;
        }
    }

    /// The peer under the cursor, if the peers tab is focused.
    pub fn selected_peer(&self) -> Option<&Advertisement> {
        (self.tab == Tab::Peers)
            .then(|| self.peers.get(self.selected))
            .flatten()
    }

    pub fn notify(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.toast = Some(Toast::new(text, kind));
    }

    /// Drop the toast once its lifetime has passed.
    pub fn tick(&mut self) {
        if self.toast.as_ref().is_some_and(|t| t.is_expired()) {
            self.toast = None;
        }
    }

    /// Free capacity across all known peers.
    pub fn total_free_slots(&self) -> usize {
        self.peers
            .iter()
            .filter(|p| p.accepting)
            .map(|p| p.free_slots)
            .sum()
    }

    pub fn accepting_peers(&self) -> usize {
        self.peers
            .iter()
            .filter(|p| p.accepting && p.free_slots > 0)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmm_core::capabilities::{CpuInfo, MemoryInfo, StoreInfo};

    fn caps() -> Capabilities {
        Capabilities {
            system: "x86_64-linux".into(),
            extra_platforms: vec![],
            features: Default::default(),
            cpu: CpuInfo {
                logical_cores: 8,
                physical_cores: Some(4),
                model: "Test".into(),
                arch: "x86_64".into(),
                frequency_mhz: None,
            },
            memory: MemoryInfo {
                total_bytes: 16 << 30,
                available_bytes: 8 << 30,
            },
            gpus: vec![],
            store: StoreInfo {
                store_dir: "/nix/store".into(),
                free_bytes: Some(100 << 30),
            },
            nix_version: Some("2.34.8".into()),
        }
    }

    fn app() -> App {
        App::new(caps(), Limits::from_capabilities(&caps()), "me".into())
    }

    fn ad(id: &str, free: usize) -> Advertisement {
        Advertisement::new(id.into(), format!("host-{id}"), caps(), free, 4, true)
    }

    #[test]
    fn tabs_cycle_in_both_directions() {
        assert_eq!(Tab::Peers.next(), Tab::Jobs);
        assert_eq!(Tab::Machine.next(), Tab::Peers, "should wrap");
        assert_eq!(Tab::Peers.prev(), Tab::Machine, "should wrap backwards");
    }

    #[test]
    fn selection_wraps_and_never_leaves_the_list() {
        let mut a = app();
        a.set_peers(vec![ad("a", 1), ad("b", 1), ad("c", 1)]);

        assert_eq!(a.selected, 0);
        a.select_next();
        a.select_next();
        assert_eq!(a.selected, 2);

        // Holding the key should not dead-end at the bottom.
        a.select_next();
        assert_eq!(a.selected, 0);

        a.select_prev();
        assert_eq!(a.selected, 2);

        a.select_first();
        assert_eq!(a.selected, 0);
        a.select_last();
        assert_eq!(a.selected, 2);
    }

    #[test]
    fn selection_is_a_no_op_on_an_empty_list() {
        // Must not panic or produce an out-of-range index.
        let mut a = app();
        a.select_next();
        a.select_prev();
        a.select_last();
        assert_eq!(a.selected, 0);
        assert!(a.selected_peer().is_none());
    }

    #[test]
    fn the_cursor_follows_its_peer_across_a_refresh() {
        // Peers refresh on a timer; yanking the cursor mid-scroll would be
        // infuriating.
        let mut a = app();
        a.set_peers(vec![ad("a", 1), ad("b", 1), ad("c", 1)]);
        a.selected = 2;
        assert_eq!(a.selected_peer().unwrap().peer_id, "c");

        // "a" drops out; "c" is now at a different index.
        a.set_peers(vec![ad("b", 1), ad("c", 1)]);
        assert_eq!(
            a.selected_peer().unwrap().peer_id,
            "c",
            "cursor should have followed the peer, not the index"
        );
    }

    #[test]
    fn the_cursor_clamps_when_its_peer_disappears() {
        let mut a = app();
        a.set_peers(vec![ad("a", 1), ad("b", 1), ad("c", 1)]);
        a.selected = 2;

        a.set_peers(vec![ad("a", 1)]);
        assert_eq!(a.selected, 0);
        assert_eq!(a.selected_peer().unwrap().peer_id, "a");

        // And an empty refresh must not leave a dangling index.
        a.set_peers(vec![]);
        assert_eq!(a.selected, 0);
        assert!(a.selected_peer().is_none());
    }

    #[test]
    fn switching_tabs_resets_the_cursor() {
        // Index 3 in the peer list is meaningless in the jobs list.
        let mut a = app();
        a.set_peers(vec![ad("a", 1), ad("b", 1)]);
        a.selected = 1;

        a.next_tab();
        assert_eq!(a.tab, Tab::Jobs);
        assert_eq!(a.selected, 0);
    }

    #[test]
    fn selected_peer_is_only_meaningful_on_the_peers_tab() {
        let mut a = app();
        a.set_peers(vec![ad("a", 1)]);
        assert!(a.selected_peer().is_some());

        a.tab = Tab::Machine;
        assert!(a.selected_peer().is_none());
    }

    #[test]
    fn errors_stay_up_longer_than_confirmations() {
        // A message that vanishes before it is read is worse than none.
        let info = Toast::new("done", ToastKind::Success);
        let error = Toast::new("failed", ToastKind::Error);
        assert!(error.lifetime() > info.lifetime());
    }

    #[test]
    fn toasts_expire_on_tick() {
        let mut a = app();
        a.notify("hello", ToastKind::Info);
        assert!(a.toast.is_some());

        a.tick();
        assert!(a.toast.is_some(), "should not expire immediately");

        // Force expiry by backdating.
        if let Some(t) = &mut a.toast {
            t.shown_at = Instant::now() - Duration::from_secs(3600);
        }
        a.tick();
        assert!(a.toast.is_none());
    }

    #[test]
    fn serve_state_rejects_toggles_mid_transition() {
        // Without this, a fast double-press could interleave a start and stop.
        assert!(ServeState::Off.is_settled());
        assert!(ServeState::Serving { accepting: true }.is_settled());
        assert!(!ServeState::Starting.is_settled());
        assert!(!ServeState::Stopping.is_settled());
    }

    #[test]
    fn serve_state_labels_distinguish_paused_from_serving() {
        assert_eq!(ServeState::Serving { accepting: true }.label(), "serving");
        assert_eq!(ServeState::Serving { accepting: false }.label(), "paused");
    }

    #[test]
    fn capacity_totals_ignore_paused_and_full_peers() {
        let mut a = app();
        let mut paused = ad("paused", 4);
        paused.accepting = false;

        a.set_peers(vec![ad("a", 2), ad("b", 0), paused]);

        // Only "a" has usable capacity.
        assert_eq!(a.total_free_slots(), 2);
        assert_eq!(a.accepting_peers(), 1);
    }
}
