//! `lmm-gui` — the desktop shell.

use anyhow::Result;
use gpui::{
    App, AppContext, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};
use lmm_core::{Capabilities, Config, Limits, Paths};
use lmm_net::identity;

use lmm_gui::LmmApp;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    // Resolve identity and capabilities before opening a window, so a failure
    // is a readable message on stderr rather than an empty window.
    let paths = Paths::resolve()?;
    paths.ensure_dirs()?;

    let config = Config::load(&paths)?;
    let key = identity::load_or_create_secret_key(&paths.secret_key_file())?;
    let peer_id = key.public().to_string();

    let caps = Capabilities::detect();
    let limits = config
        .serve
        .limits
        .clone()
        .unwrap_or_else(|| Limits::from_capabilities(&caps));

    Application::new().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(900.0), px(640.0)), cx);

        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("lmm".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_, cx| cx.new(|_| LmmApp::new(caps.clone(), limits.clone(), peer_id.clone())),
        );

        if let Err(e) = window {
            tracing::error!(error = %e, "could not open window");
            cx.quit();
            return;
        }

        cx.activate(true);
    });

    Ok(())
}
