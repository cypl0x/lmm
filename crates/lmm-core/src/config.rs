//! Persistent configuration and identity.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::scheduler::Limits;

/// On-disk configuration.
///
/// Every field has a working default, because `lmm` is meant to do something
/// sensible on a machine that has never been configured.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub serve: ServeConfig,
    pub build: BuildConfig,
    pub network: NetworkConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServeConfig {
    /// Start serving automatically when a UI shell launches.
    pub autostart: bool,
    /// Resource limits. `None` means derive them from the machine.
    pub limits: Option<Limits>,
    /// Only accept jobs from these peers. Empty means accept from anyone the
    /// trust policy allows.
    pub allow_peers: Vec<String>,
    /// Never accept jobs from these peers, overriding `allow_peers`.
    pub deny_peers: Vec<String>,
    /// Advertise these extra Nix system features beyond what was detected.
    ///
    /// Useful for capabilities that cannot be probed — a licensed toolchain, a
    /// hardware token, a fast uplink.
    pub extra_features: Vec<String>,
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            autostart: false,
            limits: None,
            allow_peers: Vec::new(),
            deny_peers: Vec::new(),
            extra_features: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BuildConfig {
    /// Try substituters before dispatching to a peer.
    ///
    /// On by default: fetching a prebuilt path from cache.nixos.org is almost
    /// always faster than having someone rebuild it, and it costs the network
    /// nothing.
    pub prefer_substitutes: bool,
    /// Also build locally, rather than only offloading.
    pub allow_local: bool,
    /// Peers to try before general discovery.
    pub preferred_peers: Vec<String>,
    /// Extra binary caches consulted for build inputs.
    pub substituters: Vec<String>,
    /// How long to wait for a peer to accept a job before trying another.
    #[serde(with = "humantime_serde")]
    pub dispatch_timeout: std::time::Duration,
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            prefer_substitutes: true,
            allow_local: true,
            preferred_peers: Vec::new(),
            substituters: Vec::new(),
            dispatch_timeout: std::time::Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    /// Named network to join. Peers only discover others in the same one,
    /// which is what makes a private team network possible without extra
    /// infrastructure.
    pub network: String,
    /// Additional bootstrap peers, as iroh node tickets.
    pub bootstrap: Vec<String>,
    /// Listen port. Zero picks one automatically.
    pub port: u16,
    /// Use iroh's public relays for NAT traversal.
    pub relay: bool,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            network: "public".to_string(),
            bootstrap: Vec::new(),
            port: 0,
            relay: true,
        }
    }
}

/// Where `lmm` keeps its files.
#[derive(Debug, Clone)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl Paths {
    /// Resolve platform-appropriate directories.
    ///
    /// Honours `LMM_HOME`, which keeps tests and throwaway nodes off the real
    /// user profile.
    pub fn resolve() -> anyhow::Result<Self> {
        if let Ok(home) = std::env::var("LMM_HOME") {
            let root = PathBuf::from(home);
            return Ok(Self {
                config_dir: root.join("config"),
                data_dir: root.join("data"),
                cache_dir: root.join("cache"),
            });
        }

        let dirs = directories::ProjectDirs::from("net", "lmm", "lmm")
            .ok_or_else(|| anyhow::anyhow!("cannot determine platform config directories"))?;

        Ok(Self {
            config_dir: dirs.config_dir().to_path_buf(),
            data_dir: dirs.data_dir().to_path_buf(),
            cache_dir: dirs.cache_dir().to_path_buf(),
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.json")
    }

    /// The node's long-lived secret key, which is its identity on the network.
    pub fn secret_key_file(&self) -> PathBuf {
        self.data_dir.join("node.key")
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.config_dir)?;
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(&self.cache_dir)?;
        Ok(())
    }
}

impl Config {
    /// Load configuration, falling back to defaults when absent.
    pub fn load(paths: &Paths) -> anyhow::Result<Self> {
        let file = paths.config_file();
        if !file.exists() {
            return Ok(Self::default());
        }
        Self::load_from(&file)
    }

    pub fn load_from(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
        serde_json::from_str(&text)
            .map_err(|e| anyhow::anyhow!("parsing {}: {e}", path.display()))
    }

    /// Write configuration atomically.
    ///
    /// Via a temporary file and rename, so an interrupted write cannot leave a
    /// half-truncated config that fails to parse on next start.
    pub fn save(&self, paths: &Paths) -> anyhow::Result<()> {
        paths.ensure_dirs()?;
        let target = paths.config_file();
        let tmp = target.with_extension("json.tmp");

        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, &target)?;
        Ok(())
    }
}

/// `humantime` bridge so durations are written as `30s` rather than a struct.
mod humantime_serde {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&humantime::format_duration(*d).to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let s = String::deserialize(d)?;
        humantime::parse_duration(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_usable_without_any_config_file() {
        let c = Config::default();
        assert_eq!(c.network.network, "public");
        assert!(c.build.prefer_substitutes);
        assert!(c.build.allow_local);
        assert!(!c.serve.autostart);
    }

    #[test]
    fn round_trips_through_json_with_readable_durations() {
        let c = Config::default();
        let json = serde_json::to_string_pretty(&c).unwrap();

        // Durations must be human-readable in the file people edit by hand.
        assert!(json.contains("\"30s\""), "durations not humanised:\n{json}");

        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.build.dispatch_timeout, c.build.dispatch_timeout);
        assert_eq!(back.network.network, c.network.network);
    }

    #[test]
    fn partial_config_files_fill_in_defaults() {
        // Someone hand-editing the file should be able to set one key without
        // having to spell out the whole structure.
        let partial = r#"{ "network": { "network": "team-a" } }"#;
        let c: Config = serde_json::from_str(partial).unwrap();

        assert_eq!(c.network.network, "team-a");
        // Untouched fields keep their defaults rather than becoming zero.
        assert!(c.network.relay);
        assert!(c.build.prefer_substitutes);
    }

    #[test]
    fn saves_and_loads_through_a_real_directory() {
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("LMM_HOME", tmp.path());

        let paths = Paths::resolve().unwrap();
        assert!(paths.config_dir.starts_with(tmp.path()));

        // Loading before anything is written yields defaults, not an error.
        let loaded = Config::load(&paths).unwrap();
        assert_eq!(loaded.network.network, "public");

        let mut c = Config::default();
        c.network.network = "team-b".into();
        c.serve.autostart = true;
        c.save(&paths).unwrap();

        let back = Config::load(&paths).unwrap();
        assert_eq!(back.network.network, "team-b");
        assert!(back.serve.autostart);

        // The atomic-write temp file must not be left behind.
        assert!(!paths.config_file().with_extension("json.tmp").exists());

        std::env::remove_var("LMM_HOME");
    }

    #[test]
    fn malformed_config_reports_the_offending_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        std::fs::write(&path, "{ not json").unwrap();

        let err = Config::load_from(&path).unwrap_err().to_string();
        assert!(err.contains("config.json"), "unhelpful error: {err}");
    }
}
