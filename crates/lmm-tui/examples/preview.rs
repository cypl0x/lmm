//! Render the dashboard to stdout with sample data, for reviewing the design
//! without a live network.
//!
//! `cargo run -p lmm-tui --example preview`

use lmm_core::{Capabilities, Limits};
use lmm_tui::state::{App, ServeState, Tab};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

fn main() {
    let caps = Capabilities::detect();
    let mut app = App::new(
        caps.clone(),
        Limits::from_capabilities(&caps),
        "90914ef98828ccdac3f997a403bcd4c5073e62b21edceb2b6c5e00e946ee536c".into(),
    );

    let peers = [
        ("7f2a91ccdd00aaaa", "workstation", 3usize, 4usize, true),
        ("b41e02aa8891bbbb", "buildbox-01", 0, 8, true),
        ("c9d7113faa20cccc", "mbp-m3", 2, 2, true),
        ("1a0b8899cc31dddd", "spare-laptop", 4, 4, false),
    ];

    app.set_peers(
        peers
            .iter()
            .map(|(id, label, free, total, accepting)| {
                let mut ad = lmm_net::Advertisement::new(
                    (*id).into(),
                    (*label).into(),
                    caps.clone(),
                    *free,
                    *total,
                    *accepting,
                );
                ad.accepting = *accepting;
                ad
            })
            .collect(),
    );
    app.selected = 1;
    app.serve_state = ServeState::Serving { accepting: true };

    for (tab, label) in [(Tab::Peers, "PEERS"), (Tab::Machine, "MACHINE")] {
        app.tab = tab;
        println!("\n══════════════ {label} ══════════════");
        print!("{}", render(&app, 92, 16));
    }

    app.tab = Tab::Peers;
    app.show_help = true;
    println!("\n══════════════ HELP OVERLAY ══════════════");
    print!("{}", render(&app, 92, 16));
}

fn render(app: &App, w: u16, h: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal.draw(|f| lmm_tui::ui::draw(f, app)).unwrap();

    let buf = terminal.backend().buffer();
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}
