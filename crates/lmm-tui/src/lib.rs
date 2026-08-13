//! The `lmm` terminal dashboard.
//!
//! Shows who is on the network, what is building, and what this machine offers
//! — and lets the owner start or stop serving without leaving the terminal.

pub mod state;
pub mod ui;

use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use lmm_core::{Capabilities, Config, Limits, Paths, Scheduler};
use lmm_net::{AccessPolicy, Node, identity};

use state::{App, ServeState, ToastKind};

/// How often peers are refreshed.
const REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// How often the UI redraws when nothing has happened.
///
/// Slow enough to be invisible in a battery graph, fast enough that relative
/// timestamps ("2m ago") do not visibly lag.
const TICK_INTERVAL: Duration = Duration::from_millis(500);

/// What a key press asked for.
///
/// Separating intent from the key that produced it keeps the keymap in one
/// place and makes the actions testable without synthesising terminal events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    NextTab,
    PrevTab,
    SelectNext,
    SelectPrev,
    SelectFirst,
    SelectLast,
    ToggleServe,
    TogglePause,
    Refresh,
    ToggleHelp,
    None,
}

/// Map a key press to an intent.
///
/// Both arrow keys and vi keys are accepted; in a terminal tool, insisting on
/// one is a needless argument with half the users.
pub fn action_for(key: KeyEvent) -> Action {
    // Only act on presses. Terminals that report releases and repeats would
    // otherwise trigger everything two or three times.
    if key.kind != KeyEventKind::Press {
        return Action::None;
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('c') => Action::Quit,
            _ => Action::None,
        };
    }

    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => Action::Quit,
        KeyCode::Tab => Action::NextTab,
        KeyCode::BackTab => Action::PrevTab,
        KeyCode::Right | KeyCode::Char('l') => Action::NextTab,
        KeyCode::Left | KeyCode::Char('h') => Action::PrevTab,
        KeyCode::Down | KeyCode::Char('j') => Action::SelectNext,
        KeyCode::Up | KeyCode::Char('k') => Action::SelectPrev,
        KeyCode::Home | KeyCode::Char('g') => Action::SelectFirst,
        KeyCode::End | KeyCode::Char('G') => Action::SelectLast,
        KeyCode::Char('s') => Action::ToggleServe,
        KeyCode::Char('p') => Action::TogglePause,
        KeyCode::Char('r') => Action::Refresh,
        KeyCode::Char('?') => Action::ToggleHelp,
        _ => Action::None,
    }
}

/// Apply an action to the state.
///
/// Pure with respect to the terminal, so the whole keymap is testable.
pub fn apply(app: &mut App, action: Action) {
    // While help is open, most keys should dismiss it rather than act
    // underneath an overlay the user cannot see past.
    if app.show_help {
        match action {
            Action::None => {}
            Action::Quit | Action::ToggleHelp => app.show_help = false,
            _ => app.show_help = false,
        }
        return;
    }

    match action {
        Action::Quit => app.should_quit = true,
        Action::NextTab => app.next_tab(),
        Action::PrevTab => app.prev_tab(),
        Action::SelectNext => app.select_next(),
        Action::SelectPrev => app.select_prev(),
        Action::SelectFirst => app.select_first(),
        Action::SelectLast => app.select_last(),
        Action::ToggleHelp => app.show_help = true,

        Action::ToggleServe => {
            // Refuse mid-transition so a fast double-press cannot interleave a
            // start and a stop.
            if !app.serve_state.is_settled() {
                return;
            }
            match app.serve_state {
                ServeState::Off => {
                    app.serve_state = ServeState::Serving { accepting: true };
                    app.notify("Now offering this machine.", ToastKind::Success);
                }
                ServeState::Serving { .. } => {
                    app.serve_state = ServeState::Off;
                    app.notify("Stopped serving.", ToastKind::Info);
                }
                _ => {}
            }
        }

        Action::TogglePause => match app.serve_state {
            ServeState::Serving { accepting } => {
                app.serve_state = ServeState::Serving {
                    accepting: !accepting,
                };
                app.notify(
                    if accepting {
                        "Paused — running builds will finish."
                    } else {
                        "Accepting builds again."
                    },
                    ToastKind::Info,
                );
            }
            _ => app.notify("Not serving; press s to start.", ToastKind::Info),
        },

        Action::Refresh => app.notify("Refreshing…", ToastKind::Info),
        Action::None => {}
    }
}

/// Run the dashboard.
pub async fn run(config: Config, paths: Paths) -> Result<()> {
    paths.ensure_dirs()?;
    let key = identity::load_or_create_secret_key(&paths.secret_key_file())?;
    let peer_id = key.public().to_string();

    let caps = Capabilities::detect();
    let limits = config
        .serve
        .limits
        .clone()
        .unwrap_or_else(|| Limits::from_capabilities(&caps));

    let mut app = App::new(caps.clone(), limits.clone(), peer_id.clone());

    // Join the network before taking over the terminal, so any failure prints
    // normally instead of into a raw-mode screen.
    let scheduler = Scheduler::new(caps, limits);
    let node = Node::spawn(key, scheduler.clone(), AccessPolicy::default()).await?;

    let bootstrap: Vec<_> = config
        .network
        .bootstrap
        .iter()
        .filter_map(|s| identity::parse_peer_id(s).ok())
        .collect();

    let discovery = lmm_net::discovery::Discovery::join(
        node.gossip(),
        &config.network.network,
        bootstrap,
        peer_id,
    )
    .await
    .ok();

    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, &mut app, discovery.as_ref(), &scheduler).await;

    // Restore the terminal before propagating any error, or the user is left
    // with a broken shell and no visible message.
    ratatui::restore();
    let _ = node.shutdown().await;

    result
}

async fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    discovery: Option<&lmm_net::discovery::Discovery>,
    scheduler: &Scheduler,
) -> Result<()> {
    let mut events = crossterm::event::EventStream::new();
    let mut ticker = tokio::time::interval(TICK_INTERVAL);
    let mut refresher = tokio::time::interval(REFRESH_INTERVAL);

    loop {
        terminal.draw(|frame| ui::draw(frame, app))?;

        tokio::select! {
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(Event::Key(key))) => {
                        let action = action_for(key);
                        apply(app, action);

                        if action == Action::Refresh {
                            if let Some(d) = discovery {
                                app.set_peers(d.peers().await);
                            }
                        }
                    }
                    // A resize just needs a redraw, which happens at the top
                    // of the loop.
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(e.into()),
                    None => break,
                }
            }

            _ = ticker.tick() => {
                app.tick();
                app.set_jobs(scheduler.jobs().await);
            }

            _ = refresher.tick() => {
                if let Some(d) = discovery {
                    app.set_peers(d.peers().await);
                }
            }
        }

        if app.should_quit {
            break;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmm_core::Capabilities;

    fn app() -> App {
        let caps = Capabilities::detect();
        App::new(caps.clone(), Limits::from_capabilities(&caps), "me".into())
    }

    fn press(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn arrow_keys_and_vi_keys_are_equivalent() {
        // Insisting on one would be a needless argument with half the users.
        assert_eq!(action_for(press('j')), Action::SelectNext);
        assert_eq!(
            action_for(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            Action::SelectNext
        );
        assert_eq!(action_for(press('h')), Action::PrevTab);
        assert_eq!(
            action_for(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            Action::PrevTab
        );
    }

    #[test]
    fn key_releases_and_repeats_are_ignored() {
        // Terminals that report these would otherwise fire every action twice.
        let mut key = press('j');
        key.kind = KeyEventKind::Release;
        assert_eq!(action_for(key), Action::None);

        key.kind = KeyEventKind::Repeat;
        assert_eq!(action_for(key), Action::None);
    }

    #[test]
    fn ctrl_c_quits_but_other_ctrl_chords_do_nothing() {
        assert_eq!(
            action_for(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::Quit
        );
        // Ctrl-S must not toggle serving; that would be a nasty surprise given
        // Ctrl-S is flow control in many terminals.
        assert_eq!(
            action_for(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            Action::None
        );
    }

    #[test]
    fn quit_is_reachable_the_obvious_ways() {
        for key in [
            press('q'),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            assert_eq!(action_for(key), Action::Quit);
        }
    }

    #[test]
    fn toggling_serve_reports_what_happened() {
        let mut a = app();
        assert_eq!(a.serve_state, ServeState::Off);

        apply(&mut a, Action::ToggleServe);
        assert_eq!(a.serve_state, ServeState::Serving { accepting: true });
        assert!(a.toast.is_some(), "a state change should be confirmed");

        apply(&mut a, Action::ToggleServe);
        assert_eq!(a.serve_state, ServeState::Off);
    }

    #[test]
    fn a_double_press_during_a_transition_is_ignored() {
        let mut a = app();
        a.serve_state = ServeState::Starting;

        apply(&mut a, Action::ToggleServe);
        assert_eq!(
            a.serve_state,
            ServeState::Starting,
            "must not interleave a start and a stop"
        );
    }

    #[test]
    fn pausing_keeps_serving_but_stops_accepting() {
        let mut a = app();
        apply(&mut a, Action::ToggleServe);

        apply(&mut a, Action::TogglePause);
        assert_eq!(a.serve_state, ServeState::Serving { accepting: false });

        // The message must make clear running builds are not killed.
        let text = &a.toast.as_ref().unwrap().text;
        assert!(text.contains("finish"), "unclear message: {text}");

        apply(&mut a, Action::TogglePause);
        assert_eq!(a.serve_state, ServeState::Serving { accepting: true });
    }

    #[test]
    fn pausing_while_off_explains_what_to_do_instead() {
        let mut a = app();
        apply(&mut a, Action::TogglePause);

        assert_eq!(a.serve_state, ServeState::Off);
        let text = &a.toast.as_ref().unwrap().text;
        assert!(text.contains("press s"), "unhelpful message: {text}");
    }

    #[test]
    fn any_key_dismisses_the_help_overlay() {
        // Acting underneath an overlay the user cannot see past would be
        // disorienting.
        let mut a = app();
        apply(&mut a, Action::ToggleHelp);
        assert!(a.show_help);

        apply(&mut a, Action::SelectNext);
        assert!(!a.show_help);
        assert!(!a.should_quit, "dismissing help should not also quit");
    }

    #[test]
    fn quitting_from_help_closes_the_overlay_first() {
        let mut a = app();
        apply(&mut a, Action::ToggleHelp);
        apply(&mut a, Action::Quit);

        assert!(!a.show_help);
        assert!(
            !a.should_quit,
            "first escape should close help, not the app"
        );

        apply(&mut a, Action::Quit);
        assert!(a.should_quit);
    }

    #[test]
    fn unmapped_keys_do_nothing() {
        assert_eq!(action_for(press('z')), Action::None);

        let mut a = app();
        apply(&mut a, Action::None);
        assert!(!a.should_quit);
        assert!(a.toast.is_none());
    }
}
