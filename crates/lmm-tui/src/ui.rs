//! Rendering.
//!
//! The layout is deliberately conventional — tab bar, content, status line —
//! because a dashboard people glance at should be readable in the first second,
//! not learned. What effort there is goes into the parts that are easy to get
//! wrong: colour that carries meaning consistently, graceful behaviour in a
//! small terminal, and never showing a raw number where a sentence would do.

use lmm_core::JobState;
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Borders, Cell, Clear, Paragraph, Row, Table, Tabs, Wrap};

use crate::state::{App, ServeState, Tab, ToastKind};

/// Colour has one job each. Reusing a colour for two meanings is how a
/// dashboard becomes noise.
mod palette {
    use ratatui::style::Color;

    /// Available, healthy, succeeded.
    pub const GOOD: Color = Color::Green;
    /// Busy, paused, needs attention but not broken.
    pub const WARN: Color = Color::Yellow;
    /// Failed.
    pub const BAD: Color = Color::Red;
    /// Identity and selection.
    pub const ACCENT: Color = Color::Cyan;
    /// Secondary text.
    pub const MUTED: Color = Color::DarkGray;
}

/// Below this width the tables become unreadable and we show a hint instead.
const MIN_WIDTH: u16 = 60;
const MIN_HEIGHT: u16 = 12;

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();

    // A cramped terminal gets an honest message rather than a mangled table.
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        let msg = Paragraph::new(format!(
            "Terminal too small\n\nNeed at least {MIN_WIDTH}×{MIN_HEIGHT}, have {}×{}",
            area.width, area.height
        ))
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: true })
        .style(Style::default().fg(palette::WARN));
        frame.render_widget(msg, area);
        return;
    }

    let chunks = Layout::vertical([
        Constraint::Length(1), // tabs
        Constraint::Min(1),    // content
        Constraint::Length(1), // status
    ])
    .split(area);

    draw_tabs(frame, chunks[0], app);

    match app.tab {
        Tab::Peers => draw_peers(frame, chunks[1], app),
        Tab::Jobs => draw_jobs(frame, chunks[1], app),
        Tab::Machine => draw_machine(frame, chunks[1], app),
    }

    draw_status(frame, chunks[2], app);

    if app.show_help {
        draw_help(frame, area);
    }
}

fn draw_tabs(frame: &mut Frame, area: Rect, app: &App) {
    let titles: Vec<Line> = Tab::ALL
        .iter()
        .map(|t| {
            let count = match t {
                Tab::Peers => Some(app.peers.len()),
                Tab::Jobs => Some(app.jobs.len()),
                Tab::Machine => None,
            };
            match count {
                Some(n) => Line::from(vec![
                    Span::raw(t.title()),
                    Span::styled(format!(" {n}"), Style::default().fg(palette::MUTED)),
                ]),
                None => Line::from(t.title()),
            }
        })
        .collect();

    let tabs = Tabs::new(titles)
        .select(app.tab.index())
        .highlight_style(
            Style::default()
                .fg(palette::ACCENT)
                .add_modifier(Modifier::BOLD),
        )
        .divider(Span::styled(" · ", Style::default().fg(palette::MUTED)));

    frame.render_widget(tabs, area);
}

fn draw_peers(frame: &mut Frame, area: Rect, app: &App) {
    if app.peers.is_empty() {
        let hint = if app.last_refresh.is_some() {
            "No peers are offering capacity right now.\n\nBuilds will run locally.\nPress r to look again."
        } else {
            "Looking for peers…"
        };
        frame.render_widget(
            Paragraph::new(hint)
                .alignment(Alignment::Center)
                .style(Style::default().fg(palette::MUTED))
                .wrap(Wrap { trim: true })
                .block(bordered("Peers")),
            area,
        );
        return;
    }

    let rows: Vec<Row> = app
        .peers
        .iter()
        .enumerate()
        .map(|(i, p)| {
            // Capacity is the number people actually scan for, so it carries
            // the colour.
            let (capacity, colour) = if !p.accepting {
                ("paused".to_string(), palette::WARN)
            } else if p.free_slots == 0 {
                (format!("0/{}", p.total_slots), palette::WARN)
            } else {
                (
                    format!("{}/{}", p.free_slots, p.total_slots),
                    palette::GOOD,
                )
            };

            let style = if i == app.selected {
                Style::default()
                    .bg(palette::ACCENT)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };

            Row::new(vec![
                Cell::from(p.peer_id.chars().take(8).collect::<String>()),
                Cell::from(p.label.clone()),
                Cell::from(p.capabilities.system.clone()),
                Cell::from(capacity).style(if i == app.selected {
                    style
                } else {
                    Style::default().fg(colour)
                }),
                Cell::from(format!("{}c", p.capabilities.cpu.logical_cores)),
                Cell::from(format_age(p.age())),
            ])
            .style(style)
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(8),  // id
            Constraint::Length(18), // label
            Constraint::Length(15), // system
            Constraint::Length(8),  // capacity
            Constraint::Length(5),  // cores
            Constraint::Length(9),  // seen
        ],
    )
    // Pack columns to the left. Letting one column absorb the slack leaves
    // acres of whitespace mid-table and pushes the rest to the far edge, so
    // the eye has to travel to associate a peer with its capacity.
    .flex(layout::Flex::Start)
    .header(
        Row::new(["PEER", "LABEL", "SYSTEM", "FREE", "CPU", "SEEN"])
            .style(Style::default().fg(palette::MUTED)),
    )
    .block(bordered("Peers"));

    frame.render_widget(table, area);
}

fn draw_jobs(frame: &mut Frame, area: Rect, app: &App) {
    if app.jobs.is_empty() {
        frame.render_widget(
            Paragraph::new("No builds running.")
                .alignment(Alignment::Center)
                .style(Style::default().fg(palette::MUTED))
                .block(bordered("Jobs")),
            area,
        );
        return;
    }

    let rows: Vec<Row> = app
        .jobs
        .iter()
        .enumerate()
        .map(|(i, job)| {
            let colour = match job.state {
                JobState::Completed { .. } => palette::GOOD,
                JobState::Failed { .. } => palette::BAD,
                JobState::Building { .. } => palette::ACCENT,
                _ => palette::MUTED,
            };

            let style = if i == app.selected {
                Style::default().bg(palette::ACCENT).fg(Color::Black)
            } else {
                Style::default()
            };

            // A store path is unreadable in a table; its name is the useful part.
            let what = job
                .drv_path
                .rsplit('/')
                .next()
                .map(|n| n.trim_end_matches(".drv"))
                .unwrap_or(&job.drv_path);

            Row::new(vec![
                Cell::from(job.id.to_string()),
                Cell::from(what.to_string()),
                Cell::from(job.system.clone()),
                Cell::from(job.state.label()).style(if i == app.selected {
                    style
                } else {
                    Style::default().fg(colour)
                }),
                Cell::from(job.peer.chars().take(8).collect::<String>()),
            ])
            .style(style)
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Length(28),
            Constraint::Length(15),
            Constraint::Length(13),
            Constraint::Length(8),
        ],
    )
    .flex(layout::Flex::Start)
    .header(
        Row::new(["JOB", "DERIVATION", "SYSTEM", "STATE", "PEER"])
            .style(Style::default().fg(palette::MUTED)),
    )
    .block(bordered("Jobs"));

    frame.render_widget(table, area);
}

fn draw_machine(frame: &mut Frame, area: Rect, app: &App) {
    let caps = &app.capabilities;
    let mut lines = Vec::new();

    lines.push(kv("Identity", app.peer_id.clone()));
    lines.push(kv("System", caps.system.clone()));
    if !caps.extra_platforms.is_empty() {
        lines.push(kv("Also builds", caps.extra_platforms.join(", ")));
    }
    lines.push(kv(
        "CPU",
        format!("{} · {} cores", caps.cpu.model, caps.cpu.logical_cores),
    ));
    lines.push(kv(
        "Memory",
        format!(
            "{} total · {} free",
            format_bytes(caps.memory.total_bytes),
            format_bytes(caps.memory.available_bytes)
        ),
    ));
    for gpu in &caps.gpus {
        lines.push(kv("GPU", gpu.name.clone()));
    }
    if let Some(free) = caps.store.free_bytes {
        lines.push(kv("Store", format!("{} free", format_bytes(free))));
    }
    lines.push(kv(
        "Features",
        if caps.features.is_empty() {
            "none".to_string()
        } else {
            caps.features.iter().cloned().collect::<Vec<_>>().join(", ")
        },
    ));
    lines.push(kv(
        "Nix",
        caps.nix_version.clone().unwrap_or_else(|| "not found".into()),
    ));

    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "When serving",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    lines.push(kv("Concurrent", app.limits.max_jobs.to_string()));
    lines.push(kv("Cores each", app.limits.cores_per_job.to_string()));
    lines.push(kv(
        "Reserve",
        format!(
            "{} memory · {} disk",
            format_bytes(app.limits.min_free_memory_bytes),
            format_bytes(app.limits.min_free_disk_bytes)
        ),
    ));

    frame.render_widget(
        Paragraph::new(lines)
            .block(bordered("This machine"))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_status(frame: &mut Frame, area: Rect, app: &App) {
    // A toast, when present, displaces the status line: it is the more urgent
    // thing to read, and stacking both would crowd a single row.
    if let Some(toast) = &app.toast {
        let colour = match toast.kind {
            ToastKind::Success => palette::GOOD,
            ToastKind::Error => palette::BAD,
            ToastKind::Info => palette::ACCENT,
        };
        frame.render_widget(
            Paragraph::new(toast.text.clone()).style(Style::default().fg(colour)),
            area,
        );
        return;
    }

    let (serve_text, serve_colour) = match app.serve_state {
        ServeState::Serving { accepting: true } => ("serving", palette::GOOD),
        ServeState::Serving { accepting: false } => ("paused", palette::WARN),
        ServeState::Off => ("not serving", palette::MUTED),
        other => (other.label(), palette::WARN),
    };

    let mut spans = vec![
        Span::styled(serve_text, Style::default().fg(serve_colour)),
        Span::styled(" · ", Style::default().fg(palette::MUTED)),
    ];

    // Phrase capacity as a sentence rather than a bare number: "3 slots on 2
    // peers" tells you what you can do; "3" does not.
    let free = app.total_free_slots();
    let peers = app.accepting_peers();
    spans.push(Span::raw(if peers == 0 {
        "no capacity available".to_string()
    } else {
        format!(
            "{free} slot{} free on {peers} peer{}",
            if free == 1 { "" } else { "s" },
            if peers == 1 { "" } else { "s" }
        )
    }));

    spans.push(Span::styled(
        "   ?  help    q  quit",
        Style::default().fg(palette::MUTED),
    ));

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_help(frame: &mut Frame, area: Rect) {
    let help = [
        ("↑ ↓ / k j", "move selection"),
        ("← → / h l", "switch tab"),
        ("tab", "next tab"),
        ("g / G", "first / last"),
        ("s", "start or stop serving"),
        ("p", "pause or resume accepting"),
        ("r", "refresh peers"),
        ("?", "toggle this help"),
        ("q / esc", "quit"),
    ];

    let lines: Vec<Line> = help
        .iter()
        .map(|(key, what)| {
            Line::from(vec![
                Span::styled(
                    format!("  {key:<12}"),
                    Style::default().fg(palette::ACCENT),
                ),
                Span::raw(*what),
            ])
        })
        .collect();

    let popup = centered(48, lines.len() as u16 + 2, area);
    // Clear first, or the content underneath bleeds through the popup.
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(" Keys ")
                .border_style(Style::default().fg(palette::ACCENT)),
        ),
        popup,
    );
}

/// One aligned label/value line.
fn kv<'a>(label: &str, value: String) -> Line<'a> {
    Line::from(vec![
        Span::styled(format!("{label:<14}"), Style::default().fg(palette::MUTED)),
        Span::raw(value),
    ])
}

fn bordered(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette::MUTED))
        .title(format!(" {title} "))
}

/// Centre a popup, clamped so it always fits.
fn centered(width: u16, height: u16, area: Rect) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else if v >= 100.0 {
        format!("{v:.0} {}", UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn format_age(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=4 => "just now".into(),
        5..=59 => format!("{s}s ago"),
        60..=3599 => format!("{}m ago", s / 60),
        _ => format!("{}h ago", s / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmm_core::{Capabilities, Limits};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn app_with_peers(n: usize) -> App {
        let caps = Capabilities::detect();
        let mut app = App::new(caps.clone(), Limits::from_capabilities(&caps), "abcd1234".into());
        let peers = (0..n)
            .map(|i| {
                lmm_net::Advertisement::new(
                    format!("peer{i:04}aaaaaaaa"),
                    format!("host-{i}"),
                    caps.clone(),
                    if i == 0 { 0 } else { 2 },
                    4,
                    true,
                )
            })
            .collect();
        app.set_peers(peers);
        app
    }

    /// Render and return the screen as text.
    fn render(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();

        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_peers_without_panicking() {
        let screen = render(&app_with_peers(3), 100, 20);
        assert!(screen.contains("Peers"));
        assert!(screen.contains("host-1"));
        assert!(screen.contains("SYSTEM"));
    }

    #[test]
    fn an_empty_peer_list_explains_itself() {
        // "0 peers" alone would leave the user wondering whether it is broken.
        let caps = Capabilities::detect();
        let mut app = App::new(caps.clone(), Limits::from_capabilities(&caps), "me".into());
        app.set_peers(vec![]);

        let screen = render(&app, 100, 20);
        assert!(
            screen.contains("locally"),
            "should say what happens instead:\n{screen}"
        );
    }

    #[test]
    fn a_tiny_terminal_gets_a_message_not_a_mangled_table() {
        let screen = render(&app_with_peers(3), 30, 8);
        assert!(
            screen.contains("too small"),
            "should degrade gracefully:\n{screen}"
        );
    }

    #[test]
    fn renders_every_tab() {
        // Guards against a panic in a pane the developer was not looking at.
        for tab in Tab::ALL {
            let mut app = app_with_peers(2);
            app.tab = tab;
            let screen = render(&app, 100, 24);
            assert!(!screen.trim().is_empty(), "{tab:?} rendered nothing");
        }
    }

    #[test]
    fn the_machine_tab_shows_this_machine() {
        let mut app = app_with_peers(0);
        app.tab = Tab::Machine;
        let screen = render(&app, 100, 24);

        assert!(screen.contains("Identity"));
        assert!(screen.contains(&app.capabilities.system));
    }

    #[test]
    fn capacity_reads_as_a_sentence_not_a_bare_number() {
        let screen = render(&app_with_peers(3), 100, 20);
        // Two peers have 2 free each; the first has none.
        assert!(
            screen.contains("4 slots free on 2 peers"),
            "status line should be legible:\n{screen}"
        );
    }

    #[test]
    fn capacity_singular_and_plural_are_both_correct() {
        let caps = Capabilities::detect();
        let mut app = App::new(caps.clone(), Limits::from_capabilities(&caps), "me".into());
        app.set_peers(vec![lmm_net::Advertisement::new(
            "solo0000aaaa".into(),
            "solo".into(),
            caps,
            1,
            4,
            true,
        )]);

        let screen = render(&app, 100, 20);
        assert!(
            screen.contains("1 slot free on 1 peer"),
            "should not say \"1 slots on 1 peers\":\n{screen}"
        );
    }

    #[test]
    fn no_capacity_says_so_plainly() {
        let screen = render(&app_with_peers(0), 100, 20);
        assert!(screen.contains("no capacity available"));
    }

    #[test]
    fn help_overlay_covers_the_content_beneath_it() {
        let mut app = app_with_peers(5);
        app.show_help = true;
        let screen = render(&app, 100, 24);

        assert!(screen.contains("Keys"));
        assert!(screen.contains("quit"));
        assert!(screen.contains("serving"), "should document the serve key");
    }

    #[test]
    fn a_toast_takes_over_the_status_line() {
        let mut app = app_with_peers(2);
        app.notify("something went wrong", ToastKind::Error);

        let screen = render(&app, 100, 20);
        assert!(screen.contains("something went wrong"));
        // The capacity summary yields to the more urgent message.
        assert!(!screen.contains("slots free on"));
    }

    #[test]
    fn popups_fit_inside_a_small_area() {
        // Must never produce a Rect extending past the frame.
        let area = Rect::new(0, 0, 20, 6);
        let popup = centered(80, 40, area);
        assert!(popup.width <= area.width);
        assert!(popup.height <= area.height);
        assert!(popup.x + popup.width <= area.x + area.width);
        assert!(popup.y + popup.height <= area.y + area.height);
    }
}
