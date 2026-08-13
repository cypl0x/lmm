//! Machine capability discovery.
//!
//! Before a peer can be given work it has to say what it can do. `lmm` derives
//! that automatically rather than asking the user to write it down.
//!
//! The vocabulary is deliberately Nix's own. Derivations already declare what
//! they need via `requiredSystemFeatures`, and `nix.conf` already describes
//! what a machine offers via `system` / `extra-platforms` / `system-features`.
//! Reusing those means a derivation that says it needs `big-parallel` or `cuda`
//! is matched against peers with no translation layer in between — and a peer's
//! advertisement means exactly what it would mean in a `nix.conf` builders
//! line.

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// A Nix system double, e.g. `x86_64-linux`, `aarch64-darwin`.
pub type System = String;

/// Everything a machine advertises to the network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// The native system double this machine builds for.
    pub system: System,
    /// Additional systems it can build for, via emulation (binfmt/qemu) or
    /// Rosetta. Mirrors Nix's `extra-platforms`.
    pub extra_platforms: Vec<System>,
    /// Nix system features offered — `kvm`, `big-parallel`, `benchmark`, and
    /// any GPU features detected below. Matched against a derivation's
    /// `requiredSystemFeatures`.
    pub features: BTreeSet<String>,

    pub cpu: CpuInfo,
    pub memory: MemoryInfo,
    pub gpus: Vec<GpuInfo>,
    pub store: StoreInfo,

    /// Version of the local `nix` binary, if one is present.
    pub nix_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuInfo {
    /// Logical cores, i.e. what a build can actually run jobs on.
    pub logical_cores: usize,
    pub physical_cores: Option<usize>,
    pub model: String,
    pub arch: String,
    /// Nominal frequency in MHz, when the OS reports it.
    pub frequency_mhz: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryInfo {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

impl MemoryInfo {
    pub fn total_gib(&self) -> f64 {
        self.total_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
    }
    pub fn available_gib(&self) -> f64 {
        self.available_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
    }
}

/// A discovered accelerator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuInfo {
    pub vendor: GpuVendor,
    pub name: String,
    /// VRAM in bytes, when discoverable without a heavyweight query.
    pub memory_bytes: Option<u64>,
    /// Driver or runtime version.
    pub driver_version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Apple,
    Unknown,
}

impl GpuVendor {
    /// The Nix system feature a derivation would request to require this
    /// vendor's accelerator.
    pub fn nix_feature(self) -> Option<&'static str> {
        match self {
            GpuVendor::Nvidia => Some("cuda"),
            GpuVendor::Amd => Some("rocm"),
            GpuVendor::Apple => Some("metal"),
            // Intel GPUs are used through generic compute APIs rather than a
            // vendor runtime, so they get no dedicated feature.
            GpuVendor::Intel | GpuVendor::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreInfo {
    pub store_dir: String,
    /// Free space on the store's filesystem. A builder that is nearly full
    /// cannot usefully accept large jobs.
    pub free_bytes: Option<u64>,
}

impl Capabilities {
    /// Probe the local machine.
    ///
    /// Everything here is best-effort: a probe that fails degrades the
    /// advertisement rather than failing discovery outright, because a machine
    /// with an undetectable GPU is still a perfectly good CPU builder.
    pub fn detect() -> Self {
        let mut sys = sysinfo::System::new_all();
        sys.refresh_all();

        let cpu = detect_cpu(&sys);
        let memory = MemoryInfo {
            total_bytes: sys.total_memory(),
            available_bytes: sys.available_memory(),
        };
        let gpus = detect_gpus();
        let system = detect_system();
        let store = detect_store();

        let mut features = detect_base_features(&cpu, &memory);
        for gpu in &gpus {
            if let Some(f) = gpu.vendor.nix_feature() {
                features.insert(f.to_string());
            }
        }

        // Anything nix.conf already declares is authoritative: the operator has
        // stated it explicitly, and it may describe capabilities we cannot
        // probe for (a licensed toolchain, a hardware token, a fast link).
        let (conf_features, conf_platforms) = read_nix_conf_capabilities();
        features.extend(conf_features);

        let mut extra_platforms = detect_extra_platforms(&system);
        for p in conf_platforms {
            if p != system && !extra_platforms.contains(&p) {
                extra_platforms.push(p);
            }
        }
        extra_platforms.sort();
        extra_platforms.dedup();

        Self {
            system,
            extra_platforms,
            features,
            cpu,
            memory,
            gpus,
            store,
            nix_version: detect_nix_version(),
        }
    }

    /// Whether this machine can build for `system`, natively or emulated.
    pub fn supports_system(&self, system: &str) -> bool {
        self.system == system || self.extra_platforms.iter().any(|p| p == system)
    }

    /// Whether every requested Nix system feature is offered.
    pub fn supports_features(&self, required: &[String]) -> bool {
        required.iter().all(|f| self.features.contains(f))
    }

    /// Whether this machine can run the given derivation at all.
    ///
    /// This is the scheduling gate: it answers "is this peer eligible?", not
    /// "is this peer the best choice?".
    pub fn can_build(&self, drv: &lmm_nix::Derivation) -> bool {
        self.supports_system(&drv.platform)
            && self.supports_features(&drv.required_system_features())
    }

    /// A one-line human summary, for `lmm status` and peer lists.
    pub fn summary(&self) -> String {
        let mut s = format!(
            "{} · {} cores · {:.0} GiB",
            self.system,
            self.cpu.logical_cores,
            self.memory.total_gib()
        );
        if let Some(gpu) = self.gpus.first() {
            s.push_str(&format!(" · {}", gpu.name));
            if self.gpus.len() > 1 {
                s.push_str(&format!(" (+{})", self.gpus.len() - 1));
            }
        }
        s
    }

    /// Render as a `nix.conf` builders-line machine specification.
    ///
    /// This is the interop seam: the output can be pasted straight into a
    /// `--builders` argument or a machines file, so a peer discovered by `lmm`
    /// is usable by stock Nix.
    pub fn to_builder_spec(&self, uri: &str, max_jobs: usize, speed_factor: u32) -> String {
        let mut systems = vec![self.system.clone()];
        systems.extend(self.extra_platforms.iter().cloned());

        let features: Vec<_> = self.features.iter().cloned().collect();
        format!(
            "{} {} - {} {} {} -",
            uri,
            systems.join(","),
            max_jobs,
            speed_factor,
            if features.is_empty() {
                "-".to_string()
            } else {
                features.join(",")
            }
        )
    }
}

// -----------------------------------------------------------------------------
// Probes
// -----------------------------------------------------------------------------

fn detect_cpu(sys: &sysinfo::System) -> CpuInfo {
    let cpus = sys.cpus();
    let model = cpus
        .first()
        .map(|c| c.brand().trim().to_string())
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let frequency_mhz = cpus.first().map(|c| c.frequency()).filter(|f| *f > 0);

    CpuInfo {
        logical_cores: cpus.len().max(1),
        physical_cores: sysinfo::System::physical_core_count(),
        model,
        arch: std::env::consts::ARCH.to_string(),
        frequency_mhz,
    }
}

/// The Nix system double for the host.
fn detect_system() -> System {
    let arch = match std::env::consts::ARCH {
        // Nix spells 64-bit x86 `x86_64` and 64-bit ARM `aarch64`.
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        "arm" => "armv7l",
        "riscv64" => "riscv64",
        "powerpc64" => "powerpc64le",
        other => other,
    };
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "windows",
        "freebsd" => "freebsd",
        other => other,
    };
    format!("{arch}-{os}")
}

/// Systems this machine can build for beyond its native one.
fn detect_extra_platforms(native: &str) -> Vec<System> {
    let mut out = Vec::new();

    // x86_64 hosts run 32-bit x86 builds directly.
    if native == "x86_64-linux" {
        out.push("i686-linux".to_string());
    }

    // Apple Silicon runs x86_64 builds through Rosetta 2.
    if native == "aarch64-darwin" {
        out.push("x86_64-darwin".to_string());
    }

    #[cfg(target_os = "linux")]
    {
        // Registered binfmt_misc handlers let this kernel execute foreign
        // binaries transparently — which is exactly what a cross-architecture
        // Nix build needs.
        out.extend(detect_binfmt_platforms());
    }

    out.retain(|p| p != native);
    out.sort();
    out.dedup();
    out
}

#[cfg(target_os = "linux")]
fn detect_binfmt_platforms() -> Vec<System> {
    let dir = Path::new("/proc/sys/fs/binfmt_misc");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // NixOS registers handlers named after the target system double.
        let Some(system) = binfmt_name_to_system(&name) else {
            continue;
        };
        // A handler that exists but is disabled cannot run anything.
        if std::fs::read_to_string(entry.path())
            .map(|c| c.lines().next() == Some("enabled"))
            .unwrap_or(false)
        {
            out.push(system);
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn binfmt_name_to_system(name: &str) -> Option<System> {
    // NixOS names handlers after the Nix system double directly.
    if name.contains('-') && !name.starts_with("qemu-") {
        return Some(name.to_string());
    }
    // Debian/Fedora style: `qemu-aarch64`, `qemu-arm`, …
    let arch = name.strip_prefix("qemu-")?;
    Some(match arch {
        "aarch64" => "aarch64-linux".to_string(),
        "arm" => "armv7l-linux".to_string(),
        "x86_64" => "x86_64-linux".to_string(),
        "i386" => "i686-linux".to_string(),
        "riscv64" => "riscv64-linux".to_string(),
        _ => return None,
    })
}

/// Baseline Nix system features, independent of accelerators.
fn detect_base_features(cpu: &CpuInfo, memory: &MemoryInfo) -> BTreeSet<String> {
    let mut f = BTreeSet::new();

    // `big-parallel` marks a machine worth giving highly parallel builds
    // (Chromium, LLVM, the kernel). The thresholds mirror what people
    // conventionally set by hand in nix.conf.
    if cpu.logical_cores >= 8 && memory.total_gib() >= 8.0 {
        f.insert("big-parallel".to_string());
    }

    // `kvm` gates NixOS VM tests. Requires the device node *and* permission to
    // open it — a node we cannot open is worse than none, since advertising it
    // would attract jobs that then fail.
    #[cfg(target_os = "linux")]
    if Path::new("/dev/kvm").exists()
        && std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok()
    {
        f.insert("kvm".to_string());
        f.insert("nixos-test".to_string());
    }

    // Apple's Virtualization.framework is always present on modern macOS.
    #[cfg(target_os = "macos")]
    f.insert("apple-virt".to_string());

    f
}

fn detect_gpus() -> Vec<GpuInfo> {
    let mut gpus = Vec::new();

    #[cfg(target_os = "linux")]
    {
        gpus.extend(detect_nvidia_linux());
        gpus.extend(detect_amd_linux());
        gpus.extend(detect_intel_linux());
    }

    #[cfg(target_os = "macos")]
    {
        // Every Apple Silicon Mac has an integrated GPU exposed through Metal.
        if std::env::consts::ARCH == "aarch64" {
            gpus.push(GpuInfo {
                vendor: GpuVendor::Apple,
                name: "Apple Silicon GPU".to_string(),
                memory_bytes: None,
                driver_version: None,
            });
        }
    }

    gpus
}

#[cfg(target_os = "linux")]
fn detect_nvidia_linux() -> Vec<GpuInfo> {
    // The device node is the cheap, dependency-free signal that a usable
    // driver is loaded — far more reliable than looking for a binary.
    if !Path::new("/dev/nvidiactl").exists() {
        return Vec::new();
    }

    let driver_version = std::fs::read_to_string("/proc/driver/nvidia/version")
        .ok()
        .and_then(|s| {
            s.lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(7))
                .map(str::to_string)
        });

    // /proc gives us per-GPU model names without shelling out to nvidia-smi.
    let mut gpus = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc/driver/nvidia/gpus") {
        for entry in entries.flatten() {
            let info = entry.path().join("information");
            let name = std::fs::read_to_string(&info)
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find(|l| l.starts_with("Model:"))
                        .map(|l| l.trim_start_matches("Model:").trim().to_string())
                })
                .unwrap_or_else(|| "NVIDIA GPU".to_string());
            gpus.push(GpuInfo {
                vendor: GpuVendor::Nvidia,
                name,
                memory_bytes: None,
                driver_version: driver_version.clone(),
            });
        }
    }

    // Driver present but /proc layout unfamiliar: still report one device.
    if gpus.is_empty() {
        gpus.push(GpuInfo {
            vendor: GpuVendor::Nvidia,
            name: "NVIDIA GPU".to_string(),
            memory_bytes: None,
            driver_version,
        });
    }
    gpus
}

#[cfg(target_os = "linux")]
fn detect_amd_linux() -> Vec<GpuInfo> {
    // /dev/kfd is the ROCm compute interface; without it a Radeon is a display
    // adapter as far as build workloads are concerned.
    if !Path::new("/dev/kfd").exists() {
        return Vec::new();
    }
    vec![GpuInfo {
        vendor: GpuVendor::Amd,
        name: read_drm_marketing_name(GpuVendor::Amd).unwrap_or_else(|| "AMD GPU".to_string()),
        memory_bytes: None,
        driver_version: None,
    }]
}

#[cfg(target_os = "linux")]
fn detect_intel_linux() -> Vec<GpuInfo> {
    read_drm_marketing_name(GpuVendor::Intel).map_or_else(Vec::new, |name| {
        vec![GpuInfo {
            vendor: GpuVendor::Intel,
            name,
            memory_bytes: None,
            driver_version: None,
        }]
    })
}

/// Read a GPU's name from sysfs by matching its PCI vendor ID.
#[cfg(target_os = "linux")]
fn read_drm_marketing_name(vendor: GpuVendor) -> Option<String> {
    let want = match vendor {
        GpuVendor::Amd => "0x1002",
        GpuVendor::Intel => "0x8086",
        GpuVendor::Nvidia => "0x10de",
        _ => return None,
    };

    for entry in std::fs::read_dir("/sys/class/drm").ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // Only real cards, not their connector sub-nodes (`card0-DP-1`).
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let dev = entry.path().join("device");
        let id = std::fs::read_to_string(dev.join("vendor")).ok()?;
        if id.trim() != want {
            continue;
        }
        let label = match vendor {
            GpuVendor::Amd => "AMD GPU",
            GpuVendor::Intel => "Intel GPU",
            GpuVendor::Nvidia => "NVIDIA GPU",
            _ => "GPU",
        };
        let device_id = std::fs::read_to_string(dev.join("device"))
            .ok()
            .map(|s| s.trim().to_string());
        return Some(match device_id {
            Some(d) => format!("{label} [{d}]"),
            None => label.to_string(),
        });
    }
    None
}

fn detect_store() -> StoreInfo {
    let store_dir = lmm_nix::store_path::store_dir();
    StoreInfo {
        free_bytes: free_space(Path::new(&store_dir)),
        store_dir,
    }
}

/// Free space on the filesystem holding `path`.
///
/// Uses `libc`'s `statvfs` rather than a hand-rolled binding: the struct layout
/// differs across Unices (`fsblkcnt_t` is 32-bit on macOS, 64-bit on Linux), and
/// getting it wrong yields a plausible-looking wrong number rather than an
/// error.
#[cfg(unix)]
fn free_space(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c = CString::new(path.as_os_str().as_bytes()).ok()?;

    // SAFETY: `c` is a valid NUL-terminated path that outlives the call, and
    // `stat` is a correctly sized, zeroed buffer that statvfs fully initialises
    // on success. Its contents are only read when the call returns 0.
    let stat = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut stat) != 0 {
            return None;
        }
        stat
    };

    // Blocks available to unprivileged users, times the fragment size.
    //
    // The casts are widening on every supported platform (these fields are
    // u32 on macOS and u64 on Linux), so `as` is exact here rather than
    // lossy — but it must stay a cast, since try_from would be a no-op on one
    // platform and clippy rejects it.
    let avail = stat.f_bavail as u64;
    let frsize = stat.f_frsize as u64;
    Some(avail.saturating_mul(frsize))
}

#[cfg(not(unix))]
fn free_space(_path: &Path) -> Option<u64> {
    // Windows would need GetDiskFreeSpaceEx; absence just means the field is
    // unreported, which callers already handle.
    None
}

fn detect_nix_version() -> Option<String> {
    let out = std::process::Command::new("nix")
        .arg("--version")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    // "nix (Nix) 2.34.8" -> "2.34.8"
    String::from_utf8(out.stdout)
        .ok()?
        .split_whitespace()
        .last()
        .map(str::to_string)
}

/// Read `system-features` and `extra-platforms` from the effective Nix config.
///
/// Asking `nix` itself rather than parsing `/etc/nix/nix.conf` picks up the
/// full resolution order — system config, user config, environment overrides —
/// which is what actually governs local builds.
fn read_nix_conf_capabilities() -> (BTreeSet<String>, Vec<System>) {
    let mut features = BTreeSet::new();
    let mut platforms = Vec::new();

    let Ok(out) = std::process::Command::new("nix")
        .args(["config", "show"])
        .output()
    else {
        return (features, platforms);
    };
    if !out.status.success() {
        return (features, platforms);
    }
    let Ok(text) = String::from_utf8(out.stdout) else {
        return (features, platforms);
    };

    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "system-features" => {
                features.extend(value.split_whitespace().map(str::to_string));
            }
            "extra-platforms" => {
                platforms.extend(value.split_whitespace().map(str::to_string));
            }
            _ => {}
        }
    }
    (features, platforms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_produces_a_coherent_picture_of_this_machine() {
        let caps = Capabilities::detect();

        // Whatever machine runs this, these must hold.
        assert!(caps.cpu.logical_cores >= 1);
        assert!(caps.memory.total_bytes > 0);
        assert!(caps.system.contains('-'), "system: {}", caps.system);
        assert!(caps.supports_system(&caps.system));
        assert!(!caps.store.store_dir.is_empty());

        // A machine never lists its native system as an extra platform.
        assert!(!caps.extra_platforms.contains(&caps.system));

        eprintln!("detected: {}", caps.summary());
        eprintln!("  features: {:?}", caps.features);
        eprintln!("  extra platforms: {:?}", caps.extra_platforms);
    }

    #[test]
    fn system_double_matches_the_host() {
        let s = detect_system();
        if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
            assert_eq!(s, "x86_64-linux");
        }
        if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
            assert_eq!(s, "aarch64-darwin");
        }
    }

    fn caps_with(system: &str, features: &[&str]) -> Capabilities {
        Capabilities {
            system: system.to_string(),
            extra_platforms: vec!["i686-linux".to_string()],
            features: features.iter().map(|s| s.to_string()).collect(),
            cpu: CpuInfo {
                logical_cores: 16,
                physical_cores: Some(8),
                model: "Test CPU".into(),
                arch: "x86_64".into(),
                frequency_mhz: Some(3600),
            },
            memory: MemoryInfo {
                total_bytes: 32 << 30,
                available_bytes: 16 << 30,
            },
            gpus: vec![],
            store: StoreInfo {
                store_dir: "/nix/store".into(),
                free_bytes: Some(100 << 30),
            },
            nix_version: Some("2.34.8".into()),
        }
    }

    #[test]
    fn matches_derivations_against_system_and_features() {
        let caps = caps_with("x86_64-linux", &["big-parallel", "kvm"]);

        let drv = |platform: &str, feats: &str| {
            let env = if feats.is_empty() {
                String::new()
            } else {
                format!(r#"("requiredSystemFeatures","{feats}")"#)
            };
            lmm_nix::Derivation::parse(&format!(
                r#"Derive([("out","/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x","","")],[],[],"{platform}","/bin/sh",[],[{env}])"#
            ))
            .unwrap()
        };

        assert!(caps.can_build(&drv("x86_64-linux", "")));
        assert!(caps.can_build(&drv("x86_64-linux", "big-parallel")));
        // Emulated platform is still buildable.
        assert!(caps.can_build(&drv("i686-linux", "")));

        // Wrong architecture entirely.
        assert!(!caps.can_build(&drv("aarch64-darwin", "")));
        // Right architecture, missing feature.
        assert!(!caps.can_build(&drv("x86_64-linux", "cuda")));
        // One of several features missing is still a mismatch.
        assert!(!caps.can_build(&drv("x86_64-linux", "big-parallel cuda")));
    }

    #[test]
    fn renders_a_nix_builders_line() {
        let caps = caps_with("x86_64-linux", &["big-parallel", "kvm"]);
        let spec = caps.to_builder_spec("ssh-ng://lmm-peer", 4, 2);

        // Field order is fixed by nix.conf: uri systems key maxJobs speed
        // features mandatoryFeatures.
        let fields: Vec<_> = spec.split_whitespace().collect();
        assert_eq!(fields[0], "ssh-ng://lmm-peer");
        assert_eq!(fields[1], "x86_64-linux,i686-linux");
        assert_eq!(fields[2], "-");
        assert_eq!(fields[3], "4");
        assert_eq!(fields[4], "2");
        assert_eq!(fields[5], "big-parallel,kvm");
    }

    #[test]
    fn builder_spec_handles_a_featureless_machine() {
        let caps = caps_with("aarch64-linux", &[]);
        let spec = caps.to_builder_spec("ssh://box", 1, 1);
        // An empty feature set must render as "-", not as an empty field that
        // would shift every column after it.
        assert!(spec.ends_with("- -"), "spec: {spec}");
    }

    #[test]
    fn gpu_vendors_map_to_nix_features() {
        assert_eq!(GpuVendor::Nvidia.nix_feature(), Some("cuda"));
        assert_eq!(GpuVendor::Amd.nix_feature(), Some("rocm"));
        assert_eq!(GpuVendor::Apple.nix_feature(), Some("metal"));
        assert_eq!(GpuVendor::Intel.nix_feature(), None);
    }

    #[test]
    fn capabilities_round_trip_through_json() {
        // Capabilities travel over the wire as part of peer announcements.
        let caps = Capabilities::detect();
        let json = serde_json::to_string(&caps).unwrap();
        let back: Capabilities = serde_json::from_str(&json).unwrap();
        assert_eq!(back, caps);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn binfmt_handler_names_map_to_system_doubles() {
        assert_eq!(
            binfmt_name_to_system("qemu-aarch64"),
            Some("aarch64-linux".to_string())
        );
        assert_eq!(
            binfmt_name_to_system("aarch64-linux"),
            Some("aarch64-linux".to_string())
        );
        assert_eq!(binfmt_name_to_system("qemu-nonsense"), None);
        assert_eq!(binfmt_name_to_system("status"), None);
    }

    #[test]
    fn free_space_reports_something_plausible_for_the_store() {
        // Guards the hand-rolled statvfs binding: a wrong struct layout would
        // produce a garbage number rather than an error.
        if let Some(free) = free_space(Path::new("/nix/store")) {
            let tib = free as f64 / (1024.0 * 1024.0 * 1024.0 * 1024.0);
            assert!(tib < 10_000.0, "implausible free space: {tib} TiB");
        }
    }
}
