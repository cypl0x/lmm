//! `lmm` — lend my machine.

mod cli;
mod commands;
mod nix;
mod ui;

use anyhow::Result;
use clap::Parser;

use cli::{Cli, Command};

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    init_tracing(&cli);

    // Build the runtime explicitly rather than via #[tokio::main] so that
    // failures during startup are reported through the same error path as
    // everything else.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start async runtime: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };

    match runtime.block_on(run(cli)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            report(&e);
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    let ctx = commands::Ctx::load(cli.config.as_deref(), cli.json)?;

    match &cli.command {
        Some(Command::Build(args)) => commands::build(&ctx, args).await,
        Some(Command::Serve(args)) => commands::serve(&ctx, args).await,
        Some(Command::Peers(args)) => commands::peers(&ctx, args).await,
        Some(Command::Status) => commands::status(&ctx).await,
        Some(Command::Id) => commands::id(&ctx).await,
        Some(Command::Builders(args)) => commands::builders(&ctx, args).await,
        Some(Command::Config(args)) => commands::config(&ctx, args).await,

        Some(Command::Mcp) => {
            // The MCP transport owns stdout, so nothing else may write to it.
            lmm_mcp::serve_stdio(ctx.config.clone(), ctx.paths.clone()).await
        }
        Some(Command::Tui) => lmm_tui::run(ctx.config.clone(), ctx.paths.clone()).await,

        // A bare `lmm`, or `lmm <installable>`, means build.
        None => {
            let args = cli::BuildArgs {
                installable: cli.installable.clone().unwrap_or_else(|| ".".to_string()),
                local: false,
                remote_only: false,
                peer: None,
                no_substitute: false,
                dry_run: false,
            };
            commands::build(&ctx, &args).await
        }
    }
}

fn init_tracing(cli: &Cli) {
    use tracing_subscriber::{EnvFilter, fmt};

    // An explicit RUST_LOG always wins; the flags only set the default.
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(cli.log_filter()));

    fmt()
        .with_env_filter(filter)
        // Diagnostics go to stderr so stdout stays clean for `--json` and for
        // piping build output.
        .with_writer(std::io::stderr)
        .with_target(cli.verbose > 1)
        .without_time()
        .init();
}

/// Print an error and its causes.
///
/// The chain matters: "no flake.nix here" is the useful part, and burying it
/// under a generic wrapper is how tools become frustrating.
fn report(err: &anyhow::Error) {
    eprintln!("error: {err}");

    let mut source = err.source();
    while let Some(cause) = source {
        eprintln!("  caused by: {cause}");
        source = cause.source();
    }
}
