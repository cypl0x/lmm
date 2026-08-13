//! The desktop shell.

use gpui::prelude::*;
use gpui::{Context, IntoElement, SharedString, Window, div, px};
use lmm_core::{Capabilities, Limits};
use lmm_net::Advertisement;

use crate::theme::{Theme, radius, space, text};

/// Which view is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Peers,
    Machine,
}

impl View {
    pub const ALL: [View; 2] = [View::Peers, View::Machine];

    pub fn title(self) -> &'static str {
        match self {
            View::Peers => "Network",
            View::Machine => "This machine",
        }
    }
}

/// Whether this machine is offering capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeState {
    Off,
    Starting,
    Serving { accepting: bool },
    Stopping,
}

impl ServeState {
    /// Label for the primary action button.
    ///
    /// Phrased as what pressing it will *do*, not as the current state — a
    /// button labelled with its own state is the classic ambiguous toggle.
    pub fn button_label(self) -> &'static str {
        match self {
            ServeState::Off => "Start sharing",
            ServeState::Starting => "Starting…",
            ServeState::Serving { .. } => "Stop sharing",
            ServeState::Stopping => "Stopping…",
        }
    }

    /// Description of the current state, for the status area.
    pub fn description(self) -> &'static str {
        match self {
            ServeState::Off => "Not sharing this machine",
            ServeState::Starting => "Connecting to the network…",
            ServeState::Serving { accepting: true } => "Sharing — accepting builds",
            ServeState::Serving { accepting: false } => "Sharing — paused",
            ServeState::Stopping => "Finishing running builds…",
        }
    }

    /// Whether the toggle should respond right now.
    pub fn is_settled(self) -> bool {
        matches!(self, ServeState::Off | ServeState::Serving { .. })
    }

    pub fn is_serving(self) -> bool {
        matches!(self, ServeState::Serving { .. })
    }
}

/// The shell's state.
pub struct LmmApp {
    pub theme: Theme,
    pub view: View,
    pub peers: Vec<Advertisement>,
    pub capabilities: Capabilities,
    pub limits: Limits,
    pub serve_state: ServeState,
    pub peer_id: SharedString,
    pub status: Option<SharedString>,
}

impl LmmApp {
    pub fn new(capabilities: Capabilities, limits: Limits, peer_id: String) -> Self {
        Self {
            theme: Theme::dark(),
            view: View::Peers,
            peers: Vec::new(),
            capabilities,
            limits,
            serve_state: ServeState::Off,
            peer_id: peer_id.into(),
            status: None,
        }
    }

    /// Toggle sharing, ignoring presses mid-transition.
    pub fn toggle_serve(&mut self) {
        if !self.serve_state.is_settled() {
            return;
        }
        self.serve_state = match self.serve_state {
            ServeState::Off => ServeState::Serving { accepting: true },
            ServeState::Serving { .. } => ServeState::Off,
            other => other,
        };
    }

    pub fn set_peers(&mut self, peers: Vec<Advertisement>) {
        self.peers = peers;
    }

    /// Peers with capacity right now.
    pub fn available_peers(&self) -> usize {
        self.peers
            .iter()
            .filter(|p| p.accepting && p.free_slots > 0)
            .count()
    }

    pub fn total_free_slots(&self) -> usize {
        self.peers
            .iter()
            .filter(|p| p.accepting)
            .map(|p| p.free_slots)
            .sum()
    }

    /// One-line summary of what the network can do for you.
    ///
    /// Phrased as a sentence with correct plurals, because a bare count reads
    /// as a metric rather than as an answer to "can I build right now?".
    pub fn capacity_summary(&self) -> String {
        let peers = self.available_peers();
        if peers == 0 {
            return "No capacity available — builds will run locally".to_string();
        }
        let slots = self.total_free_slots();
        format!(
            "{slots} build slot{} free across {peers} machine{}",
            if slots == 1 { "" } else { "s" },
            if peers == 1 { "" } else { "s" }
        )
    }
}

impl Render for LmmApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(t.background)
            .text_color(t.text)
            .font_family("system-ui")
            .child(self.render_header(cx))
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .p(px(space::XL))
                    // Each arm is a distinct opaque type, so erase to AnyElement.
                    .child(match self.view {
                        View::Peers => self.render_peers().into_any_element(),
                        View::Machine => self.render_machine().into_any_element(),
                    }),
            )
            .child(self.render_status_bar())
    }
}

impl LmmApp {
    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;

        div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(space::XL))
            .py(px(space::MD))
            .border_b_1()
            .border_color(t.border)
            .bg(t.surface)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::XL))
                    .child(
                        div()
                            .text_size(px(text::LG))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("lmm"),
                    )
                    .children(View::ALL.map(|v| self.render_tab(v, cx))),
            )
            .child(self.render_serve_button(cx))
    }

    fn render_tab(&self, view: View, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let active = self.view == view;

        div()
            .id(SharedString::from(view.title()))
            .px(px(space::MD))
            .py(px(space::XS))
            .rounded(px(radius::MD))
            .text_size(px(text::BASE))
            .text_color(if active { t.text } else { t.text_muted })
            .when(active, |d| d.bg(t.surface_hover))
            .hover(|d| d.bg(t.surface_hover))
            .cursor_pointer()
            .child(view.title())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.view = view;
                cx.notify();
            }))
    }

    fn render_serve_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let serving = self.serve_state.is_serving();
        let enabled = self.serve_state.is_settled();

        div()
            .id("serve-toggle")
            .flex()
            .items_center()
            .gap(px(space::SM))
            .px(px(space::LG))
            .py(px(space::SM))
            .rounded(px(radius::MD))
            .text_size(px(text::BASE))
            .font_weight(gpui::FontWeight::MEDIUM)
            .when(enabled, |d| d.cursor_pointer())
            .map(|d| {
                if serving {
                    // Stopping is the destructive-ish action, so it is outlined
                    // rather than filled: the filled button should be the one
                    // you want people to press.
                    d.bg(t.surface_hover)
                        .border_1()
                        .border_color(t.border)
                        .text_color(t.text)
                } else {
                    d.bg(t.accent).text_color(t.text_on_accent)
                }
            })
            .when(enabled, |d| d.hover(|d| d.opacity(0.9)))
            .when(!enabled, |d| d.opacity(0.6))
            .child(
                // A dot carrying the live state, so the button communicates
                // even before its label is read.
                div().size(px(8.0)).rounded_full().bg(if serving {
                    t.success
                } else {
                    t.text_muted
                }),
            )
            .child(self.serve_state.button_label())
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_serve();
                cx.notify();
            }))
    }

    fn render_peers(&self) -> impl IntoElement {
        let t = self.theme;

        if self.peers.is_empty() {
            return div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .size_full()
                .gap(px(space::SM))
                .child(
                    div()
                        .text_size(px(text::LG))
                        .text_color(t.text)
                        .child("No machines available"),
                )
                .child(
                    // Say what happens instead, so an empty list does not read
                    // as a malfunction.
                    div()
                        .text_size(px(text::BASE))
                        .text_color(t.text_muted)
                        .child("Builds will run on this machine."),
                );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .children(self.peers.iter().map(|p| self.render_peer_card(p)))
    }

    fn render_peer_card(&self, peer: &Advertisement) -> impl IntoElement {
        let t = self.theme;
        let colour = t.capacity_colour(peer.accepting, peer.free_slots);

        let capacity = if !peer.accepting {
            "paused".to_string()
        } else {
            format!("{}/{} free", peer.free_slots, peer.total_slots)
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .p(px(space::LG))
            .rounded(px(radius::LG))
            .bg(t.surface)
            .border_1()
            .border_color(t.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .child(div().size(px(10.0)).rounded_full().bg(colour))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(space::XS))
                            .child(
                                div()
                                    .text_size(px(text::BASE))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .child(peer.label.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(text::SM))
                                    .text_color(t.text_muted)
                                    .child(format!(
                                        "{} · {} cores",
                                        peer.capabilities.system,
                                        peer.capabilities.cpu.logical_cores
                                    )),
                            ),
                    ),
            )
            .child(
                div()
                    .text_size(px(text::BASE))
                    .text_color(colour)
                    .child(capacity),
            )
    }

    fn render_machine(&self) -> impl IntoElement {
        let t = self.theme;
        let caps = &self.capabilities;

        let row = move |label: &str, value: String| {
            div()
                .flex()
                .justify_between()
                .py(px(space::SM))
                .border_b_1()
                .border_color(t.border)
                .child(
                    div()
                        .text_size(px(text::BASE))
                        .text_color(t.text_muted)
                        .child(label.to_string()),
                )
                .child(div().text_size(px(text::BASE)).child(value))
        };

        div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .child(
                div()
                    .p(px(space::LG))
                    .rounded(px(radius::LG))
                    .bg(t.surface)
                    .border_1()
                    .border_color(t.border)
                    .flex()
                    .flex_col()
                    .child(row("System", caps.system.clone()))
                    .child(row(
                        "Processor",
                        format!("{} · {} cores", caps.cpu.model, caps.cpu.logical_cores),
                    ))
                    .child(row("Memory", format!("{:.0} GiB", caps.memory.total_gib())))
                    .child(row(
                        "Capabilities",
                        if caps.features.is_empty() {
                            "none detected".to_string()
                        } else {
                            caps.features.iter().cloned().collect::<Vec<_>>().join(", ")
                        },
                    ))
                    .child(row(
                        "Nix",
                        caps.nix_version
                            .clone()
                            .unwrap_or_else(|| "not installed".into()),
                    ))
                    .child(row(
                        "When sharing",
                        format!(
                            "{} builds at once, {} cores each",
                            self.limits.max_jobs, self.limits.cores_per_job
                        ),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(space::XS))
                    .child(
                        div()
                            .text_size(px(text::SM))
                            .text_color(t.text_muted)
                            .child("Machine identity"),
                    )
                    .child(
                        div()
                            .text_size(px(text::SM))
                            .font_family("monospace")
                            .text_color(t.text_muted)
                            .child(self.peer_id.clone()),
                    ),
            )
    }

    fn render_status_bar(&self) -> impl IntoElement {
        let t = self.theme;

        div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(space::XL))
            .py(px(space::SM))
            .border_t_1()
            .border_color(t.border)
            .bg(t.surface)
            .text_size(px(text::SM))
            .text_color(t.text_muted)
            .child(
                self.status
                    .clone()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| self.capacity_summary()),
            )
            .child(self.serve_state.description())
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

    fn app() -> LmmApp {
        LmmApp::new(caps(), Limits::from_capabilities(&caps()), "abc123".into())
    }

    fn ad(id: &str, free: usize, accepting: bool) -> Advertisement {
        let mut a = Advertisement::new(id.into(), format!("host-{id}"), caps(), free, 4, accepting);
        a.accepting = accepting;
        a
    }

    #[test]
    fn the_toggle_says_what_it_will_do_not_what_it_is() {
        // A button labelled with its own state is the classic ambiguous toggle.
        assert_eq!(ServeState::Off.button_label(), "Start sharing");
        assert_eq!(
            ServeState::Serving { accepting: true }.button_label(),
            "Stop sharing"
        );
    }

    #[test]
    fn the_status_line_says_what_the_state_is() {
        // The label says what will happen; the description says what is true.
        assert!(ServeState::Off.description().contains("Not sharing"));
        assert!(
            ServeState::Serving { accepting: false }
                .description()
                .contains("paused")
        );
        assert!(
            ServeState::Stopping
                .description()
                .contains("Finishing running builds")
        );
    }

    #[test]
    fn toggling_is_ignored_mid_transition() {
        let mut a = app();
        a.serve_state = ServeState::Starting;
        a.toggle_serve();
        assert_eq!(a.serve_state, ServeState::Starting);

        a.serve_state = ServeState::Off;
        a.toggle_serve();
        assert_eq!(a.serve_state, ServeState::Serving { accepting: true });
        a.toggle_serve();
        assert_eq!(a.serve_state, ServeState::Off);
    }

    #[test]
    fn capacity_summary_reads_as_a_sentence() {
        let mut a = app();
        a.set_peers(vec![ad("a", 2, true), ad("b", 1, true)]);
        assert_eq!(a.capacity_summary(), "3 build slots free across 2 machines");
    }

    #[test]
    fn capacity_summary_gets_singulars_right() {
        let mut a = app();
        a.set_peers(vec![ad("solo", 1, true)]);
        assert_eq!(a.capacity_summary(), "1 build slot free across 1 machine");
    }

    #[test]
    fn an_empty_network_explains_what_happens_instead() {
        // "0 machines" alone reads as a malfunction.
        let a = app();
        assert!(a.capacity_summary().contains("run locally"));
    }

    #[test]
    fn paused_and_full_peers_are_not_counted_as_available() {
        let mut a = app();
        a.set_peers(vec![
            ad("busy", 0, true),
            ad("paused", 4, false),
            ad("free", 2, true),
        ]);

        assert_eq!(a.available_peers(), 1);
        // A paused peer's slots are not usable, so they are not offered.
        assert_eq!(a.total_free_slots(), 2);
    }

    #[test]
    fn views_have_human_titles() {
        // "Peers" is jargon; "Network" is what a person is looking for.
        assert_eq!(View::Peers.title(), "Network");
        assert_eq!(View::Machine.title(), "This machine");
    }
}
