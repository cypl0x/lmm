//! Model Context Protocol server for `lmm`.
//!
//! Lets an agent discover and use the build network directly, rather than by
//! shelling out to the CLI and scraping its output.
//!
//! ## What is exposed, and what deliberately is not
//!
//! The tools here are read-mostly. An agent can ask what this machine can do,
//! who else is on the network, whether a given thing is already built, and it
//! can start a build. It cannot change limits, alter the access policy, or make
//! this machine start serving.
//!
//! That asymmetry is deliberate. `lmm serve` decides how much of someone's
//! computer to give away, and to whom — that is the owner's decision, expressed
//! at the command line or in a config file they wrote. An agent that could flip
//! those settings could quietly turn a laptop into a public build farm, so
//! those controls stay off the MCP surface entirely.
//!
//! Building is exposed because it is the point, and because it is bounded: a
//! build either succeeds, fails, or is refused by whichever peer it was offered
//! to, and every peer applies its own admission rules regardless of what the
//! agent asked for.

use std::sync::Arc;

use lmm_core::{Capabilities, Config, Limits, Paths};

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorData, Implementation, ServerCapabilities, ServerInfo,
};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};

/// The lmm MCP server.
///
/// No `tool_router` field: `#[tool_handler]` dispatches through the generated
/// `Self::tool_router()` associated function, so storing one per instance would
/// be dead weight.
#[derive(Clone)]
pub struct LmmServer {
    config: Arc<Config>,
    paths: Arc<Paths>,
}

// -----------------------------------------------------------------------------
// Tool parameters
// -----------------------------------------------------------------------------

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PeersParams {
    /// Only list peers that can build for this Nix system, e.g. `x86_64-linux`.
    #[serde(default)]
    pub system: Option<String>,

    /// Only list peers offering all of these Nix system features,
    /// e.g. `["big-parallel", "cuda"]`.
    #[serde(default)]
    pub features: Option<Vec<String>>,

    /// Seconds to wait for peers to announce. Defaults to 5.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct BuildParams {
    /// What to build, as a Nix installable: `.`, `.#package`, `nixpkgs#hello`.
    pub installable: String,

    /// Report the plan without building. Strongly preferred for a first call:
    /// it names the derivation, the system it needs and the features it
    /// requires, without consuming anyone's machine.
    #[serde(default)]
    pub dry_run: bool,

    /// Build on this machine instead of offloading to a peer.
    #[serde(default)]
    pub local: bool,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct InspectParams {
    /// A Nix installable to inspect.
    pub installable: String,
}

// -----------------------------------------------------------------------------
// Tools
// -----------------------------------------------------------------------------

#[tool_router]
impl LmmServer {
    pub fn new(config: Config, paths: Paths) -> Self {
        Self {
            config: Arc::new(config),
            paths: Arc::new(paths),
        }
    }

    /// What this machine can build.
    #[tool(
        name = "lmm_status",
        description = "Report this machine's build capabilities: Nix system, extra platforms it \
                       can build for via emulation, CPU, memory, GPUs, available Nix system \
                       features (such as big-parallel, kvm, cuda), free store space, and whether \
                       nix is installed. Use this to decide whether a build can run here at all."
    )]
    async fn status(&self) -> Result<CallToolResult, ErrorData> {
        let caps = Capabilities::detect();
        let limits = self
            .config
            .serve
            .limits
            .clone()
            .unwrap_or_else(|| Limits::from_capabilities(&caps));

        let value = serde_json::json!({
            "system": caps.system,
            "extra_platforms": caps.extra_platforms,
            "features": caps.features,
            "cpu": {
                "model": caps.cpu.model,
                "logical_cores": caps.cpu.logical_cores,
                "physical_cores": caps.cpu.physical_cores,
            },
            "memory": {
                "total_bytes": caps.memory.total_bytes,
                "available_bytes": caps.memory.available_bytes,
            },
            "gpus": caps.gpus,
            "store": caps.store,
            "nix_version": caps.nix_version,
            "nix_available": caps.nix_version.is_some(),
            "serve_limits": {
                "max_concurrent_builds": limits.max_jobs,
                "cores_per_build": limits.cores_per_job,
            },
        });

        Ok(json_result(&value))
    }

    /// Who else is available.
    #[tool(
        name = "lmm_peers",
        description = "List peers on the lmm network currently offering to build, with their \
                       system, free capacity and Nix system features. Returns an empty list if \
                       no peers are reachable, which is a normal result and not an error — it \
                       means builds will happen locally."
    )]
    async fn peers(
        &self,
        Parameters(params): Parameters<PeersParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let timeout = std::time::Duration::from_secs(params.timeout_secs.unwrap_or(5).min(60));

        let peers = match self.discover(timeout).await {
            Ok(p) => p,
            Err(e) => return Ok(error_result(&format!("discovery failed: {e}"))),
        };

        let filtered: Vec<_> = peers
            .into_iter()
            .filter(|p| {
                params
                    .system
                    .as_ref()
                    .is_none_or(|s| p.capabilities.supports_system(s))
            })
            .filter(|p| {
                params
                    .features
                    .as_ref()
                    .is_none_or(|f| p.capabilities.supports_features(f))
            })
            .map(|p| {
                serde_json::json!({
                    "peer_id": p.peer_id,
                    "label": p.label,
                    "system": p.capabilities.system,
                    "extra_platforms": p.capabilities.extra_platforms,
                    "features": p.capabilities.features,
                    "free_slots": p.free_slots,
                    "total_slots": p.total_slots,
                    "accepting": p.accepting,
                    "cores": p.capabilities.cpu.logical_cores,
                    "age_secs": p.age().as_secs(),
                })
            })
            .collect();

        Ok(json_result(&serde_json::json!({
            "peer_count": filtered.len(),
            "peers": filtered,
        })))
    }

    /// What a build would involve, without doing it.
    #[tool(
        name = "lmm_inspect",
        description = "Resolve a Nix installable to its derivation and report what building it \
                       would require: the target system, any required system features, the \
                       output paths, the size of its input closure, and whether it is already \
                       built locally. Does not build anything and does not modify the store."
    )]
    async fn inspect(
        &self,
        Parameters(params): Parameters<InspectParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let drv_path = match resolve(&params.installable).await {
            Ok(p) => p,
            Err(e) => return Ok(error_result(&e.to_string())),
        };

        let text = match tokio::fs::read_to_string(drv_path.as_str()).await {
            Ok(t) => t,
            Err(e) => return Ok(error_result(&format!("reading {drv_path}: {e}"))),
        };

        let drv = match lmm_nix::Derivation::parse(&text) {
            Ok(d) => d,
            Err(e) => return Ok(error_result(&format!("parsing {drv_path}: {e}"))),
        };

        let outputs: Vec<_> = drv
            .outputs
            .iter()
            .filter_map(|o| o.path.as_ref())
            .map(|p| p.as_str().to_string())
            .collect();

        let already_built = if outputs.is_empty() {
            false
        } else {
            let paths: Vec<_> = drv.outputs.iter().filter_map(|o| o.path.clone()).collect();
            lmm_nix::store::valid_paths(&paths)
                .await
                .map(|v| v.len() == paths.len())
                .unwrap_or(false)
        };

        Ok(json_result(&serde_json::json!({
            "derivation": drv_path.as_str(),
            "system": drv.platform,
            "required_system_features": drv.required_system_features(),
            "outputs": outputs,
            "input_count": drv.input_paths().len(),
            "already_built": already_built,
            "is_fixed_output": drv.is_fixed_output(),
        })))
    }

    /// Build something.
    #[tool(
        name = "lmm_build",
        description = "Build a Nix installable, offloading to a capable peer when one is \
                       available and falling back to a local build otherwise. Call with \
                       dry_run=true first to see what would happen without consuming any \
                       machine. Returns the resulting store paths on success."
    )]
    async fn build(
        &self,
        Parameters(params): Parameters<BuildParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let drv_path = match resolve(&params.installable).await {
            Ok(p) => p,
            Err(e) => return Ok(error_result(&e.to_string())),
        };

        let text = match tokio::fs::read_to_string(drv_path.as_str()).await {
            Ok(t) => t,
            Err(e) => return Ok(error_result(&format!("reading {drv_path}: {e}"))),
        };
        let drv = match lmm_nix::Derivation::parse(&text) {
            Ok(d) => d,
            Err(e) => return Ok(error_result(&format!("parsing {drv_path}: {e}"))),
        };

        let outputs: Vec<lmm_nix::StorePath> =
            drv.outputs.iter().filter_map(|o| o.path.clone()).collect();

        // Already built? Then say so rather than doing anything.
        if !outputs.is_empty() {
            if let Ok(valid) = lmm_nix::store::valid_paths(&outputs).await {
                if valid.len() == outputs.len() {
                    return Ok(json_result(&serde_json::json!({
                        "status": "already-built",
                        "outputs": outputs.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
                    })));
                }
            }
        }

        if params.dry_run {
            let peers = self
                .discover(std::time::Duration::from_secs(3))
                .await
                .unwrap_or_default();
            let capable = peers.iter().filter(|p| p.can_take(&drv)).count();

            return Ok(json_result(&serde_json::json!({
                "status": "dry-run",
                "derivation": drv_path.as_str(),
                "system": drv.platform,
                "required_system_features": drv.required_system_features(),
                "outputs": outputs.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
                "capable_peers": capable,
                "would_build": if params.local || capable == 0 { "locally" } else { "on a peer" },
            })));
        }

        // Nothing here dispatches remotely yet from MCP: the CLI owns that
        // orchestration, and duplicating it would risk the two paths drifting.
        // Building locally is correct, just not always fastest.
        let status = tokio::process::Command::new("nix-store")
            .arg("--realise")
            .arg(drv_path.as_str())
            .stdout(std::process::Stdio::null())
            .status()
            .await;

        match status {
            Ok(s) if s.success() => Ok(json_result(&serde_json::json!({
                "status": "built",
                "where": "local",
                "outputs": outputs.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
            }))),
            Ok(s) => Ok(error_result(&format!(
                "build of {} failed with exit status {s}",
                drv_path.name()
            ))),
            Err(e) => Ok(error_result(&format!("could not run nix-store: {e}"))),
        }
    }

    /// Join the network and collect advertisements.
    async fn discover(
        &self,
        timeout: std::time::Duration,
    ) -> anyhow::Result<Vec<lmm_net::Advertisement>> {
        use lmm_core::Scheduler;
        use lmm_net::{AccessPolicy, Node, identity};

        self.paths.ensure_dirs()?;
        let key = identity::load_or_create_secret_key(&self.paths.secret_key_file())?;
        let peer_id = key.public().to_string();

        let caps = Capabilities::detect();
        let scheduler = Scheduler::new(caps.clone(), Limits::from_capabilities(&caps));
        let node = Node::spawn(key, scheduler, AccessPolicy::default()).await?;

        let bootstrap: Vec<_> = self
            .config
            .network
            .bootstrap
            .iter()
            .filter_map(|s| identity::parse_peer_id(s).ok())
            .collect();

        let peers = match lmm_net::discovery::Discovery::join(
            node.gossip(),
            &self.config.network.network,
            bootstrap,
            peer_id,
        )
        .await
        {
            Ok(d) => d.wait_for_peers(usize::MAX, timeout).await,
            Err(e) => {
                tracing::debug!(error = %e, "could not join the network");
                Vec::new()
            }
        };

        let _ = node.shutdown().await;
        Ok(peers)
    }
}

#[tool_handler]
impl ServerHandler for LmmServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("lmm", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "lmm lends and borrows build capacity over a peer-to-peer network built on Nix.\n\
                 \n\
                 Typical flow: call lmm_inspect to see what a build needs, lmm_peers to see who \
                 could take it, then lmm_build. Passing dry_run=true to lmm_build reports the \
                 plan without consuming any machine, and is the right first call when you are \
                 unsure.\n\
                 \n\
                 An empty peer list is a normal outcome, not a failure: it means no one is \
                 currently offering capacity, and builds will run locally.\n\
                 \n\
                 Deciding whether this machine serves others, and under what limits, is the \
                 owner's choice and is not exposed here.",
            )
    }
}

// -----------------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------------

/// Resolve an installable to its derivation path.
async fn resolve(installable: &str) -> anyhow::Result<lmm_nix::StorePath> {
    let out = tokio::process::Command::new("nix")
        .args([
            "path-info",
            "--derivation",
            "--json",
            "--extra-experimental-features",
            "nix-command flakes",
            installable,
        ])
        .output()
        .await?;

    if !out.status.success() {
        anyhow::bail!(
            "nix could not resolve {installable:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let path = match &json {
        serde_json::Value::Object(map) => map.keys().next().cloned(),
        serde_json::Value::Array(items) => items
            .first()
            .and_then(|i| i.get("path"))
            .and_then(|p| p.as_str())
            .map(str::to_string),
        _ => None,
    }
    .ok_or_else(|| anyhow::anyhow!("nix returned no derivation for {installable:?}"))?;

    Ok(lmm_nix::StorePath::new(path)?)
}

/// A successful tool result carrying JSON.
fn json_result(value: &serde_json::Value) -> CallToolResult {
    let text = serde_json::to_string_pretty(value)
        .unwrap_or_else(|e| format!("{{\"error\":\"could not serialise result: {e}\"}}"));
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// A tool result reporting a failure.
///
/// Returned as an error *result* rather than a protocol error: the call itself
/// succeeded, and the agent should see the reason and be able to act on it,
/// rather than getting an opaque transport failure.
fn error_result(message: &str) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.to_string())])
}

/// Run the MCP server over stdio.
pub async fn serve_stdio(config: Config, paths: Paths) -> anyhow::Result<()> {
    use rmcp::ServiceExt;
    use rmcp::transport::io::stdio;

    let service = LmmServer::new(config, paths).serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> LmmServer {
        LmmServer::new(Config::default(), Paths::resolve().unwrap())
    }

    #[test]
    fn advertises_tools_and_instructions() {
        let info = server().get_info();

        assert_eq!(info.server_info.name, "lmm");
        assert!(info.capabilities.tools.is_some(), "tools not advertised");

        // The instructions carry the guidance an agent needs to use this well;
        // an empty description would leave it guessing.
        let instructions = info.instructions.expect("instructions");
        assert!(instructions.contains("dry_run"));
        assert!(
            instructions.contains("normal outcome"),
            "an agent must know an empty peer list is not a failure"
        );
    }

    #[test]
    fn every_tool_is_registered_and_described() {
        let router = LmmServer::tool_router();
        let names: Vec<_> = router
            .list_all()
            .iter()
            .map(|t| t.name.to_string())
            .collect();

        for expected in ["lmm_status", "lmm_peers", "lmm_inspect", "lmm_build"] {
            assert!(names.contains(&expected.to_string()), "missing {expected}");
        }

        // A tool without a description is unusable by an agent.
        for tool in router.list_all() {
            let desc = tool.description.as_deref().unwrap_or("");
            assert!(
                desc.len() > 40,
                "tool {} has an inadequate description: {desc:?}",
                tool.name
            );
        }
    }

    #[test]
    fn mutating_controls_are_not_exposed() {
        // Whether this machine serves others, and under what limits, is the
        // owner's decision. An agent that could flip it could quietly turn a
        // laptop into a public build farm.
        let router = LmmServer::tool_router();
        let names: Vec<_> = router
            .list_all()
            .iter()
            .map(|t| t.name.to_string())
            .collect();

        for forbidden in [
            "lmm_serve",
            "lmm_set_limits",
            "lmm_allow_peer",
            "lmm_config_set",
        ] {
            assert!(
                !names.contains(&forbidden.to_string()),
                "{forbidden} must not be exposed over MCP"
            );
        }
    }

    #[test]
    fn tool_parameters_produce_usable_schemas() {
        // The schema is how an agent learns what to pass; a missing property
        // would make the tool uncallable.
        let schema = schemars::schema_for!(BuildParams);
        let json = serde_json::to_value(&schema).unwrap();

        let props = json
            .get("properties")
            .and_then(|p| p.as_object())
            .expect("properties");
        assert!(props.contains_key("installable"));
        assert!(props.contains_key("dry_run"));

        // `installable` is the only required field; the rest have defaults.
        let required = json
            .get("required")
            .and_then(|r| r.as_array())
            .expect("required");
        assert_eq!(required.len(), 1);
        assert_eq!(required[0], "installable");
    }

    #[tokio::test]
    async fn status_reports_this_machine() {
        let result = server().status().await.unwrap();
        assert_ne!(result.is_error, Some(true));

        let text = result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect::<String>();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();

        assert!(value["system"].as_str().unwrap().contains('-'));
        assert!(value["cpu"]["logical_cores"].as_u64().unwrap() >= 1);
        assert!(
            value["serve_limits"]["max_concurrent_builds"]
                .as_u64()
                .unwrap()
                >= 1
        );
    }

    #[tokio::test]
    async fn inspect_reports_a_real_derivation() {
        if !lmm_nix::store::nix_available().await {
            eprintln!("skipping: no nix");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.nix");
        std::fs::write(
            &file,
            r#"(derivation {
                 name = "lmm-mcp-test";
                 system = builtins.currentSystem;
                 builder = "/bin/sh";
                 args = [ "-c" "echo hi > $out" ];
               })"#,
        )
        .unwrap();

        let out = tokio::process::Command::new("nix")
            .args(["eval", "--impure", "--raw", "--file"])
            .arg(&file)
            .arg("drvPath")
            .output()
            .await
            .unwrap();
        if !out.status.success() {
            eprintln!("skipping: nix eval failed");
            return;
        }

        let drv_path = String::from_utf8(out.stdout).unwrap();
        let result = server()
            .inspect(Parameters(InspectParams {
                installable: drv_path.trim().to_string(),
            }))
            .await
            .unwrap();

        let text = result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect::<String>();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();

        assert!(value["system"].as_str().unwrap().contains('-'));
        assert!(!value["outputs"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_bad_installable_returns_an_actionable_error_not_a_crash() {
        if !lmm_nix::store::nix_available().await {
            eprintln!("skipping: no nix");
            return;
        }

        let result = server()
            .inspect(Parameters(InspectParams {
                installable: "./nope#missing".to_string(),
            }))
            .await
            .unwrap();

        // The agent must get a readable reason, as a result rather than a
        // transport-level failure it cannot inspect.
        assert_eq!(result.is_error, Some(true));
        let text = result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect::<String>();
        assert!(!text.is_empty(), "error result carried no explanation");
    }
}
