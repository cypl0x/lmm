//! Command implementations.

use anyhow::{bail, Context, Result};
use lmm_core::{Capabilities, Config, Limits, Paths, Scheduler};
use lmm_net::{identity, AccessPolicy, Market, Node};

use crate::cli::{self, BuildArgs, BuildersArgs, ConfigAction, ConfigArgs, PeersArgs, ServeArgs};
use crate::nix;
use crate::ui::{self, format_bytes, Style, Table};

/// Shared context every command receives.
pub struct Ctx {
    pub config: Config,
    pub paths: Paths,
    pub style: Style,
    pub json: bool,
}

impl Ctx {
    pub fn load(config_override: Option<&std::path::Path>, json: bool) -> Result<Self> {
        let paths = Paths::resolve()?;
        let config = match config_override {
            Some(p) => Config::load_from(p)?,
            None => Config::load(&paths)?,
        };
        Ok(Self {
            config,
            paths,
            // JSON output must never contain escape codes.
            style: if json { Style::plain() } else { Style::detect() },
            json,
        })
    }
}

// -----------------------------------------------------------------------------
// status
// -----------------------------------------------------------------------------

pub async fn status(ctx: &Ctx) -> Result<()> {
    let caps = Capabilities::detect();
    let limits = ctx
        .config
        .serve
        .limits
        .clone()
        .unwrap_or_else(|| Limits::from_capabilities(&caps));

    if ctx.json {
        let out = serde_json::json!({
            "capabilities": caps,
            "limits": limits,
            "nix_available": nix::nix_available().await,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let s = &ctx.style;
    println!("{}", s.bold("This machine"));
    println!();

    let mut t = Table::keyvalue(*s);
    t.row(["System", &caps.system]);
    if !caps.extra_platforms.is_empty() {
        t.row(["Also builds", &caps.extra_platforms.join(", ")]);
    }
    t.row([
        "CPU",
        &format!(
            "{} · {} cores{}",
            caps.cpu.model,
            caps.cpu.logical_cores,
            caps.cpu
                .physical_cores
                .map(|p| format!(" ({p} physical)"))
                .unwrap_or_default()
        ),
    ]);
    t.row([
        "Memory",
        &format!(
            "{} total · {} available",
            format_bytes(caps.memory.total_bytes),
            format_bytes(caps.memory.available_bytes)
        ),
    ]);

    for (i, gpu) in caps.gpus.iter().enumerate() {
        t.row([
            if i == 0 { "GPU" } else { "" },
            &format!("{} ({:?})", gpu.name, gpu.vendor),
        ]);
    }

    if let Some(free) = caps.store.free_bytes {
        t.row([
            "Store",
            &format!("{} · {} free", caps.store.store_dir, format_bytes(free)),
        ]);
    }

    let features: Vec<_> = caps.features.iter().cloned().collect();
    t.row([
        "Features",
        &if features.is_empty() {
            s.dim("none")
        } else {
            features.join(", ")
        },
    ]);

    t.row([
        "Nix",
        &caps
            .nix_version
            .clone()
            .map(|v| v.to_string())
            .unwrap_or_else(|| s.red("not found on PATH")),
    ]);

    print!("{}", t.render());

    println!();
    println!("{}", s.bold("Offer when serving"));
    println!();

    let mut t = Table::keyvalue(*s);
    t.row(["Concurrent builds", &limits.max_jobs.to_string()]);
    t.row(["Cores per build", &limits.cores_per_job.to_string()]);
    t.row([
        "Reserve",
        &format!(
            "{} memory · {} disk",
            format_bytes(limits.min_free_memory_bytes),
            format_bytes(limits.min_free_disk_bytes)
        ),
    ]);
    print!("{}", t.render());

    if caps.nix_version.is_none() {
        println!();
        println!(
            "{} lmm needs nix on PATH to build anything.",
            s.yellow("warning:")
        );
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// id
// -----------------------------------------------------------------------------

pub async fn id(ctx: &Ctx) -> Result<()> {
    ctx.paths.ensure_dirs()?;
    let key = identity::load_or_create_secret_key(&ctx.paths.secret_key_file())?;
    let peer_id = key.public();

    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "peer_id": peer_id.to_string(),
                "short": identity::short_id(&peer_id),
                "key_file": ctx.paths.secret_key_file(),
            }))?
        );
        return Ok(());
    }

    let s = &ctx.style;
    println!("{}", s.bold("Node identity"));
    println!();
    println!("  {}", s.cyan(&peer_id.to_string()));
    println!();
    println!(
        "  {} {}",
        s.dim("short:"),
        identity::short_id(&peer_id)
    );
    println!(
        "  {} {}",
        s.dim("key:  "),
        ctx.paths.secret_key_file().display()
    );
    println!();
    println!(
        "{}",
        s.dim("Share the full id with peers who should be allowed to reach this machine.")
    );

    Ok(())
}

// -----------------------------------------------------------------------------
// serve
// -----------------------------------------------------------------------------

pub async fn serve(ctx: &Ctx, args: &ServeArgs) -> Result<()> {
    if !nix::nix_available().await {
        bail!("nix is not on PATH; lmm serve needs it to run builds");
    }

    let mut caps = Capabilities::detect();
    // Features the operator asserts but which cannot be probed for.
    caps.features
        .extend(args.features.iter().cloned());
    caps.features
        .extend(ctx.config.serve.extra_features.iter().cloned());

    let limits = build_limits(ctx, args, &caps)?;
    let policy = AccessPolicy {
        allow: merged(&ctx.config.serve.allow_peers, &args.allow),
        deny: merged(&ctx.config.serve.deny_peers, &args.deny),
    };

    ctx.paths.ensure_dirs()?;
    let key = identity::load_or_create_secret_key(&ctx.paths.secret_key_file())?;
    let peer_id = key.public();

    let scheduler = Scheduler::new(caps.clone(), limits.clone());
    if args.paused {
        scheduler.pause();
    }

    let node = Node::spawn(key, scheduler.clone(), policy.clone())
        .await
        .context("starting the lmm node")?;

    let s = &ctx.style;
    println!("{}", s.bold("lmm serve"));
    println!();
    println!("  {}  {}", s.dim("identity"), s.cyan(&peer_id.to_string()));
    println!("  {}  {}", s.dim("offering"), caps.summary());
    println!(
        "  {}  {} concurrent · {} cores each",
        s.dim("capacity"),
        limits.max_jobs,
        limits.cores_per_job
    );

    if !policy.allow.is_empty() {
        println!(
            "  {}  {} peer(s) allowed",
            s.dim("access  "),
            policy.allow.len()
        );
    }
    if !policy.deny.is_empty() {
        println!(
            "  {}  {} peer(s) denied",
            s.dim("access  "),
            policy.deny.len()
        );
    }

    if args.paused {
        println!();
        println!("  {}", s.yellow("paused — not accepting jobs"));
    }

    println!();
    println!("{}", s.dim("Waiting for the network…"));
    node.wait_online().await;
    println!("{}", s.green("Online. Ready for work."));
    println!();
    println!("{}", s.dim("Press Ctrl-C to stop."));

    // Join the market and announce ourselves. A server advertises on the local
    // network too, so clients on the same LAN find it without configuration.
    let bootstrap = gather_bootstrap(ctx, &node, std::time::Duration::from_secs(3)).await;

    let discovery = lmm_net::discovery::Discovery::join(
        node.gossip(),
        &ctx.config.network.network,
        bootstrap,
        peer_id.to_string(),
    )
    .await
    .context("joining the market")?;

    // Keep the advertisement fresh so peers do not expire us, and so the live
    // slot count stays accurate — that is what lets clients route around a
    // machine that is already busy rather than queueing behind it.
    let refresher = {
        let scheduler = scheduler.clone();
        let caps = caps.clone();
        let peer_id = peer_id.to_string();
        let label = hostname();
        let total = limits.max_jobs;
        tokio::spawn(async move {
            // Refresh well inside the advertisement TTL, so one dropped
            // message cannot make us vanish from the network.
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                let ad = lmm_net::Advertisement::new(
                    peer_id.clone(),
                    label.clone(),
                    caps.clone(),
                    total.saturating_sub(scheduler.running()),
                    total,
                    !scheduler.is_paused(),
                );
                if let Err(e) = discovery.announce(&ad).await {
                    tracing::warn!(error = %e, "failed to announce");
                }
                tick.tick().await;
            }
        })
    };

    tokio::signal::ctrl_c().await.ok();
    refresher.abort();

    println!();
    println!("{}", s.dim("Shutting down…"));
    node.shutdown().await?;

    let stats = scheduler.stats();
    println!(
        "{}",
        s.dim(&format!(
            "Served {} build(s), {} failed.",
            stats.completed, stats.failed
        ))
    );

    Ok(())
}

/// Resolve limits from config, then CLI overrides.
fn build_limits(ctx: &Ctx, args: &ServeArgs, caps: &Capabilities) -> Result<Limits> {
    let mut limits = ctx
        .config
        .serve
        .limits
        .clone()
        .unwrap_or_else(|| Limits::from_capabilities(caps));

    if let Some(n) = args.max_jobs {
        if n == 0 {
            bail!("--max-jobs must be at least 1");
        }
        limits.max_jobs = n;
    }
    if let Some(n) = args.cores {
        limits.cores_per_job = n;
    }
    if let Some(v) = &args.min_free_memory {
        limits.min_free_memory_bytes = cli::parse_size(v).map_err(|e| anyhow::anyhow!(e))?;
    }
    if let Some(v) = &args.min_free_disk {
        limits.min_free_disk_bytes = cli::parse_size(v).map_err(|e| anyhow::anyhow!(e))?;
    }
    if let Some(v) = &args.max_build_time {
        limits.max_build_duration = Some(cli::parse_duration(v).map_err(|e| anyhow::anyhow!(e))?);
    }

    Ok(limits)
}

fn merged(config: &[String], args: &[String]) -> Vec<String> {
    let mut out = config.to_vec();
    out.extend(args.iter().cloned());
    out.sort();
    out.dedup();
    out
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

// -----------------------------------------------------------------------------
// peers
// -----------------------------------------------------------------------------

pub async fn peers(ctx: &Ctx, args: &PeersArgs) -> Result<()> {
    let timeout = cli::parse_duration(&args.timeout).map_err(|e| anyhow::anyhow!(e))?;
    // Ask for a large number so the wait runs the full timeout and collects
    // as many peers as announce in that window.
    let (node, found) = discover(ctx, timeout, usize::MAX).await?;
    let _ = node.shutdown().await;

    let mut peers = found;
    if !args.all {
        peers.retain(|p| p.accepting);
    }

    if let Some(system) = &args.system {
        peers.retain(|p| p.capabilities.supports_system(system));
    }
    if !args.features.is_empty() {
        peers.retain(|p| p.capabilities.supports_features(&args.features));
    }

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&peers)?);
        return Ok(());
    }

    let s = &ctx.style;
    if peers.is_empty() {
        println!("{}", s.dim("No peers found."));
        println!();
        println!(
            "{}",
            s.dim("Peers announce themselves while running `lmm serve`.")
        );
        return Ok(());
    }

    let mut t = Table::new(*s, ["PEER", "LABEL", "SYSTEM", "CAPACITY", "FEATURES", "SEEN"]);
    for p in &peers {
        let capacity = if !p.accepting {
            s.yellow("paused")
        } else if p.free_slots == 0 {
            s.yellow(&format!("0/{}", p.total_slots))
        } else {
            s.green(&format!("{}/{}", p.free_slots, p.total_slots))
        };

        let features: Vec<_> = p.capabilities.features.iter().cloned().collect();
        t.row([
            p.peer_id.chars().take(8).collect::<String>(),
            p.label.clone(),
            p.capabilities.system.clone(),
            capacity,
            if features.is_empty() {
                "-".to_string()
            } else {
                features.join(",")
            },
            ui::format_age(p.age()),
        ]);
    }

    print!("{}", t.render());
    Ok(())
}

/// Join the network and gather advertisements for up to `timeout`.
///
/// Returns the node alongside the peers so the caller can reuse the same
/// endpoint to dispatch a build — binding a second one would waste a NAT
/// traversal and give the peer a different identity to authorise.
///
/// Discovery is best-effort throughout: a machine with no network gets an
/// empty list promptly rather than an error, so `lmm peers` never hangs and
/// `lmm build` still falls back to building locally.
async fn discover(
    ctx: &Ctx,
    timeout: std::time::Duration,
    want_peers: usize,
) -> Result<(Node, Vec<lmm_net::Advertisement>)> {
    ctx.paths.ensure_dirs()?;
    let key = identity::load_or_create_secret_key(&ctx.paths.secret_key_file())?;
    let peer_id = key.public().to_string();

    let caps = Capabilities::detect();
    let scheduler = Scheduler::new(caps.clone(), Limits::from_capabilities(&caps));
    let node = Node::spawn(key, scheduler, AccessPolicy::default())
        .await
        .context("starting the local node")?;

    let bootstrap = gather_bootstrap(ctx, &node, timeout).await;

    let discovery = match lmm_net::discovery::Discovery::join(
        node.gossip(),
        &ctx.config.network.network,
        bootstrap,
        peer_id,
    )
    .await
    {
        Ok(d) => d,
        Err(e) => {
            tracing::debug!(error = %e, "could not join the gossip network");
            return Ok((node, Vec::new()));
        }
    };

    let peers = discovery.wait_for_peers(want_peers, timeout).await;
    Ok((node, peers))
}

/// Collect peers to seed gossip with: configured bootstrap ids, plus anything
/// found on the local network.
///
/// Gossip cannot bootstrap itself, so without this a machine with no
/// hand-written bootstrap id would never find anyone. mDNS makes the common
/// case — a few machines on the same network — work with no configuration.
async fn gather_bootstrap(
    ctx: &Ctx,
    node: &Node,
    timeout: std::time::Duration,
) -> Vec<lmm_net::EndpointId> {
    let mut bootstrap: Vec<_> = ctx
        .config
        .network
        .bootstrap
        .iter()
        .filter_map(|s| match identity::parse_peer_id(s) {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::warn!(peer = %s, error = %e, "ignoring malformed bootstrap peer");
                None
            }
        })
        .collect();

    match lmm_net::discovery::LocalDiscovery::start(
        node.endpoint(),
        &ctx.config.network.network,
    ) {
        Ok(local) => {
            // Spend at most half the budget looking locally, leaving the rest
            // for gossip itself to converge.
            let budget = timeout / 2;
            for id in local.peers(8, budget).await {
                if id != node.peer_id() && !bootstrap.contains(&id) {
                    bootstrap.push(id);
                }
            }
        }
        Err(e) => {
            // A machine with mDNS blocked is still perfectly usable with
            // configured bootstrap peers.
            tracing::debug!(error = %e, "local network discovery unavailable");
        }
    }

    bootstrap
}

/// Build a market view from a list of advertisements, for filtering and ranking.
fn market_of(own_id: &str, peers: &[lmm_net::Advertisement]) -> Market {
    let market = Market::new(own_id.to_string());
    market.absorb(peers);
    market
}

// -----------------------------------------------------------------------------
// builders
// -----------------------------------------------------------------------------

pub async fn builders(ctx: &Ctx, args: &BuildersArgs) -> Result<()> {
    let timeout = cli::parse_duration(&args.timeout).map_err(|e| anyhow::anyhow!(e))?;
    let (node, peers) = discover(ctx, timeout, usize::MAX).await?;
    let _ = node.shutdown().await;

    let mut out = String::new();
    out.push_str("# Generated by `lmm builders`.\n");
    out.push_str("# Pass to nix with:  nix build --builders \"@/path/to/this/file\"\n");
    out.push_str("#\n");
    out.push_str("# Fields: uri system(s) ssh-key max-jobs speed features mandatory-features\n\n");

    for p in &peers {
        if !p.accepting {
            continue;
        }
        // Speed factor is nix's relative-performance hint; core count is the
        // best proxy available without benchmarking every peer.
        let speed = (p.capabilities.cpu.logical_cores / 4).max(1) as u32;
        out.push_str(&p.capabilities.to_builder_spec(
            &format!("ssh-ng://lmm-{}", &p.peer_id[..16.min(p.peer_id.len())]),
            p.total_slots,
            speed,
        ));
        out.push('\n');
    }

    if peers.is_empty() {
        out.push_str("# (no peers discovered)\n");
    }

    match &args.output {
        Some(path) => {
            std::fs::write(path, &out)
                .with_context(|| format!("writing {}", path.display()))?;
            if !ctx.json {
                println!("Wrote {} builder(s) to {}", peers.len(), path.display());
            }
        }
        None => print!("{out}"),
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// build
// -----------------------------------------------------------------------------

pub async fn build(ctx: &Ctx, args: &BuildArgs) -> Result<()> {
    if !nix::nix_available().await {
        bail!("nix is not on PATH; lmm needs it to evaluate and build");
    }

    let s = &ctx.style;

    // Resolve the installable. A bare `.` only makes sense inside a flake, so
    // check for one and say something useful if it is missing.
    if args.installable == "." && nix::find_flake(&std::env::current_dir()?).is_none() {
        bail!(
            "no flake.nix here or in any parent directory\n\
             \n\
             Run lmm inside a flake, or name what to build:\n    \
             lmm nixpkgs#hello"
        );
    }

    if !ctx.json {
        println!("{} {}", s.dim("evaluating"), args.installable);
    }

    let drv_path = nix::derivation_path_of(&args.installable).await?;
    let drv = nix::read_derivation(&drv_path).await?;

    // Already built? Then there is nothing to schedule anywhere.
    if nix::outputs_already_valid(&drv).await {
        if ctx.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": "already-built",
                    "derivation": drv_path.as_str(),
                    "outputs": output_paths(&drv),
                }))?
            );
        } else {
            println!("{}", s.green("Already built."));
            for p in output_paths(&drv) {
                println!("  {p}");
            }
        }
        return Ok(());
    }

    let features = drv.required_system_features();

    // A dry run reports the plan and changes nothing. This must come before
    // the substituter check, which is itself a side effect: it can populate
    // the local store.
    if args.dry_run {
        if ctx.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": "dry-run",
                    "derivation": drv_path.as_str(),
                    "system": drv.platform,
                    "required_features": features,
                    "outputs": output_paths(&drv),
                    "input_closure_size": drv.input_paths().len(),
                }))?
            );
        } else {
            println!();
            println!("{}", s.bold("Build plan"));
            println!();
            let mut t = Table::keyvalue(*s);
            t.row(["Derivation", drv_path.as_str()]);
            t.row(["System", &drv.platform]);
            if !features.is_empty() {
                t.row(["Requires", &features.join(", ")]);
            }
            t.row(["Inputs", &drv.input_paths().len().to_string()]);
            t.row([
                "Would build",
                if args.local { "locally" } else { "on a peer" },
            ]);
            print!("{}", t.render());
        }
        return Ok(());
    }

    // Try substituters before involving any peer. Pulling a prebuilt artefact
    // from a cache beats making someone rebuild it and costs the network
    // nothing, so it runs first unless explicitly disabled.
    if ctx.config.build.prefer_substitutes && !args.no_substitute && !args.local {
        if !ctx.json {
            println!("{}", s.dim("checking substituters"));
        }
        if nix::try_substitute(std::slice::from_ref(&drv_path))
            .await
            .unwrap_or(false)
            && nix::outputs_already_valid(&drv).await
        {
            if !ctx.json {
                println!("{}", s.green("Substituted from cache."));
            }
            report_success(ctx, &drv, "substituter");
            return Ok(());
        }
    }

    // Local build was explicitly requested.
    if args.local {
        if !ctx.json {
            println!("{} locally", s.dim("building"));
        }
        nix::build_locally(&drv_path).await?;
        report_success(ctx, &drv, "local");
        return Ok(());
    }

    // Look for a peer that can take it. One node serves both discovery and
    // dispatch: binding a second endpoint would waste a NAT traversal and
    // present the peer with a different identity to authorise.
    let timeout = ctx.config.build.dispatch_timeout;
    let (node, found) = discover(ctx, timeout.min(std::time::Duration::from_secs(5)), 1).await?;

    let own_id = node.peer_id().to_string();
    let candidates = market_of(&own_id, &found).candidates_for(&drv);

    if candidates.is_empty() {
        let _ = node.shutdown().await;
        if args.remote_only {
            bail!(
                "no peer can build {} for {}{}",
                drv_path.name(),
                drv.platform,
                if features.is_empty() {
                    String::new()
                } else {
                    format!(" with features {}", features.join(", "))
                }
            );
        }

        if !ctx.json {
            println!(
                "{}",
                s.dim("no suitable peer available — building locally")
            );
        }
        nix::build_locally(&drv_path).await?;
        report_success(ctx, &drv, "local");
        return Ok(());
    }

    // Dispatch to candidates in rank order. A transient failure on one peer
    // falls through to the next rather than sinking the build — that
    // resilience is most of the point of having a network of them.
    let mut last_error = None;
    for candidate in &candidates {
        if let Some(want) = &args.peer {
            if !candidate.peer_id.starts_with(want.as_str()) {
                continue;
            }
        }

        if !ctx.json {
            println!(
                "{} {} ({})",
                s.dim("dispatching to"),
                s.cyan(&candidate.label),
                &candidate.peer_id[..8.min(candidate.peer_id.len())]
            );
        }

        match dispatch_to(ctx, &node, candidate, &drv_path, &drv, timeout).await {
            Ok(outcome) => {
                let _ = node.shutdown().await;
                if !ctx.json {
                    println!(
                        "{} in {} ({} uploaded, {} fetched)",
                        s.green("Built"),
                        ui::format_duration(outcome.elapsed),
                        format_bytes(outcome.uploaded_bytes),
                        outcome.downloaded_paths
                    );
                }
                report_success(ctx, &drv, &candidate.label);
                return Ok(());
            }
            Err(e) => {
                if !ctx.json {
                    println!("  {} {e}", s.yellow("failed:"));
                }
                last_error = Some(e);
            }
        }
    }

    let _ = node.shutdown().await;

    if args.remote_only {
        match last_error {
            Some(e) => return Err(e.context("every candidate peer failed")),
            None => bail!(
                "no peer matched --peer {:?}",
                args.peer.as_deref().unwrap_or("")
            ),
        }
    }

    if !ctx.json {
        println!("{}", s.dim("falling back to a local build"));
    }
    nix::build_locally(&drv_path).await?;
    report_success(ctx, &drv, "local");
    Ok(())
}

/// Connect to one peer and run the build there.
async fn dispatch_to(
    ctx: &Ctx,
    node: &Node,
    candidate: &lmm_net::Advertisement,
    drv_path: &lmm_nix::StorePath,
    drv: &lmm_nix::Derivation,
    timeout: std::time::Duration,
) -> Result<lmm_net::dispatch::DispatchOutcome> {
    let peer_id = identity::parse_peer_id(&candidate.peer_id)?;

    let (send, recv) = tokio::time::timeout(timeout, node.connect_build(peer_id))
        .await
        .map_err(|_| anyhow::anyhow!("timed out connecting to {}", candidate.label))??;

    // The serve protocol wants one bidirectional stream; iroh hands them out
    // as a separate pair, so join them back together.
    let stream = tokio::io::join(recv, send);

    let quiet = ctx.json;
    let s = ctx.style;
    lmm_net::dispatch::dispatch_build(
        stream,
        drv_path,
        drv,
        &lmm_nix::serve::BuildOptions::default(),
        |progress| {
            if quiet {
                return;
            }
            use lmm_net::dispatch::Progress;
            match progress {
                Progress::Negotiated {
                    missing,
                    already_present,
                } => {
                    println!(
                        "  {} {missing} to send, {already_present} already there",
                        s.dim("closure:")
                    );
                }
                Progress::Uploading {
                    index,
                    total,
                    bytes,
                    ref path,
                } => {
                    println!(
                        "  {} [{index}/{total}] {} ({})",
                        s.dim("sending "),
                        path.name(),
                        format_bytes(bytes)
                    );
                }
                Progress::Building { .. } => {
                    println!("  {}", s.dim("building…"));
                }
                Progress::Downloading { ref path } => {
                    println!("  {} {}", s.dim("fetching"), path.name());
                }
                _ => {}
            }
        },
    )
    .await
    .map_err(Into::into)
}

fn output_paths(drv: &lmm_nix::Derivation) -> Vec<String> {
    drv.outputs
        .iter()
        .filter_map(|o| o.path.as_ref())
        .map(|p| p.as_str().to_string())
        .collect()
}

fn report_success(ctx: &Ctx, drv: &lmm_nix::Derivation, where_: &str) {
    if ctx.json {
        let _ = serde_json::to_string_pretty(&serde_json::json!({
            "status": "built",
            "where": where_,
            "outputs": output_paths(drv),
        }))
        .map(|j| println!("{j}"));
        return;
    }
    println!("{}", ctx.style.green("Built."));
    for p in output_paths(drv) {
        println!("  {p}");
    }
}

// -----------------------------------------------------------------------------
// config
// -----------------------------------------------------------------------------

pub async fn config(ctx: &Ctx, args: &ConfigArgs) -> Result<()> {
    match &args.action {
        ConfigAction::Show => {
            println!("{}", serde_json::to_string_pretty(&ctx.config)?);
        }
        ConfigAction::Path => {
            println!("{}", ctx.paths.config_file().display());
        }
        ConfigAction::Init { force } => {
            let path = ctx.paths.config_file();
            if path.exists() && !force {
                bail!(
                    "{} already exists; pass --force to overwrite",
                    path.display()
                );
            }
            Config::default().save(&ctx.paths)?;
            println!("Wrote {}", path.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merging_peer_lists_deduplicates() {
        let merged = merged(
            &["a".to_string(), "b".to_string()],
            &["b".to_string(), "c".to_string()],
        );
        assert_eq!(merged, vec!["a", "b", "c"]);
    }

    #[test]
    fn hostname_always_returns_something() {
        // Used as a peer's display label; an empty one would render badly.
        assert!(!hostname().is_empty());
    }

    #[test]
    fn zero_max_jobs_is_rejected() {
        // A machine offering zero slots should not be serving at all; silently
        // accepting it would advertise capacity that can never be used.
        let caps = Capabilities::detect();
        let ctx = Ctx {
            config: Config::default(),
            paths: Paths::resolve().unwrap(),
            style: Style::plain(),
            json: false,
        };
        let args = ServeArgs {
            max_jobs: Some(0),
            cores: None,
            min_free_memory: None,
            min_free_disk: None,
            max_build_time: None,
            allow: vec![],
            deny: vec![],
            features: vec![],
            network: None,
            paused: false,
        };
        assert!(build_limits(&ctx, &args, &caps).is_err());
    }

    #[test]
    fn cli_overrides_take_precedence_over_config() {
        let caps = Capabilities::detect();
        let ctx = Ctx {
            config: Config::default(),
            paths: Paths::resolve().unwrap(),
            style: Style::plain(),
            json: false,
        };
        let args = ServeArgs {
            max_jobs: Some(3),
            cores: Some(2),
            min_free_memory: Some("4G".into()),
            min_free_disk: Some("50G".into()),
            max_build_time: Some("90m".into()),
            allow: vec![],
            deny: vec![],
            features: vec![],
            network: None,
            paused: false,
        };

        let limits = build_limits(&ctx, &args, &caps).unwrap();
        assert_eq!(limits.max_jobs, 3);
        assert_eq!(limits.cores_per_job, 2);
        assert_eq!(limits.min_free_memory_bytes, 4u64 << 30);
        assert_eq!(limits.min_free_disk_bytes, 50u64 << 30);
        assert_eq!(
            limits.max_build_duration,
            Some(std::time::Duration::from_secs(90 * 60))
        );
    }
}
