//! Driving the local `nix` binary.
//!
//! `lmm` evaluates nothing itself. Flake resolution, overlays, `follows`,
//! registries and the whole evaluation semantics are Nix's job, and
//! reimplementing any of it would guarantee subtle divergence from what a plain
//! `nix build` would have produced.
//!
//! So the flow is: ask `nix` what a flake reference means, get a `.drv` path
//! back, and from there work in terms of derivations — which are unambiguous,
//! self-contained, and exactly what a remote builder needs.

use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use lmm_nix::{Derivation, StorePath};
use tokio::process::Command;

/// Resolve an installable (`.`, `.#foo`, `nixpkgs#hello`) to its derivation.
///
/// Uses `--json` output so the result is parsed rather than scraped, and so a
/// nix version that changes its human-readable formatting does not break us.
pub async fn derivation_path_of(installable: &str) -> Result<StorePath> {
    let out = Command::new("nix")
        .args([
            "path-info",
            "--derivation",
            "--json",
            "--extra-experimental-features",
            "nix-command flakes",
            installable,
        ])
        .output()
        .await
        .context("running `nix path-info --derivation`")?;

    if !out.status.success() {
        bail!(
            "nix could not resolve {installable:?}:\n{}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let text = String::from_utf8(out.stdout).context("nix produced non-UTF-8 output")?;
    let json: serde_json::Value =
        serde_json::from_str(&text).context("parsing `nix path-info --json` output")?;

    // Nix 2.19+ returns an object keyed by path; older versions an array of
    // objects with a `path` field. Accept both so lmm is not pinned to one.
    let path = match &json {
        serde_json::Value::Object(map) => map.keys().next().cloned(),
        serde_json::Value::Array(items) => items
            .first()
            .and_then(|i| i.get("path"))
            .and_then(|p| p.as_str())
            .map(str::to_string),
        _ => None,
    };

    let path = path.with_context(|| format!("nix returned no derivation for {installable:?}"))?;
    StorePath::new(path).context("nix returned a malformed store path")
}

/// Read and parse a derivation from the local store.
pub async fn read_derivation(drv_path: &StorePath) -> Result<Derivation> {
    let text = tokio::fs::read_to_string(drv_path.as_str())
        .await
        .with_context(|| format!("reading {drv_path}"))?;
    Derivation::parse(&text).with_context(|| format!("parsing {drv_path}"))
}

/// Whether every output of a derivation is already built locally.
///
/// Checked before dispatching anywhere: the fastest remote build is the one
/// that never happens.
pub async fn outputs_already_valid(drv: &Derivation) -> bool {
    let paths: Vec<_> = drv
        .outputs
        .iter()
        .filter_map(|o| o.path.as_ref())
        .map(|p| p.as_str())
        .collect();

    if paths.is_empty() {
        return false;
    }

    Command::new("nix-store")
        .arg("--check-validity")
        .args(&paths)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Try to fetch a path from configured substituters, without building it.
///
/// `--max-jobs 0` is what makes this substitution-*only*: it forbids nix from
/// running any builder locally, so the command succeeds exactly when every
/// requested path could be fetched from a cache, and fails otherwise.
///
/// Without that flag `--realise` would happily perform the entire build here,
/// which would silently defeat the point — the whole reason to check
/// substituters first is to avoid building at all, locally or remotely.
pub async fn try_substitute(paths: &[StorePath]) -> Result<bool> {
    if paths.is_empty() {
        return Ok(true);
    }

    let status = Command::new("nix-store")
        .arg("--realise")
        .arg("--max-jobs")
        .arg("0")
        .args(paths.iter().map(|p| p.as_str()))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .context("running `nix-store --realise --max-jobs 0`")?;

    Ok(status.success())
}

/// Build a derivation with the local Nix.
///
/// Used for the local-fallback path and for inputs that must be realised here
/// before they can be shipped.
pub async fn build_locally(drv_path: &StorePath) -> Result<()> {
    let status = Command::new("nix-store")
        .arg("--realise")
        .arg(drv_path.as_str())
        .status()
        .await
        .context("running `nix-store --realise`")?;

    if !status.success() {
        bail!("local build of {drv_path} failed");
    }
    Ok(())
}

/// Locate a `flake.nix` at or above `dir`.
///
/// Walking upward is what lets a bare `lmm` work from anywhere inside a
/// project, the same way `git` does.
pub fn find_flake(dir: &Path) -> Option<std::path::PathBuf> {
    let mut current = Some(dir);
    while let Some(d) = current {
        let candidate = d.join("flake.nix");
        if candidate.is_file() {
            return Some(d.to_path_buf());
        }
        current = d.parent();
    }
    None
}

/// Whether a usable `nix` is on `PATH`.
pub async fn nix_available() -> bool {
    Command::new("nix")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_flake_by_walking_upward() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("flake.nix"), "{}").unwrap();

        let nested = root.join("crates/deep/src");
        std::fs::create_dir_all(&nested).unwrap();

        // Running lmm from anywhere inside a project should find its flake.
        assert_eq!(find_flake(&nested).as_deref(), Some(root));
        assert_eq!(find_flake(root).as_deref(), Some(root));
    }

    #[test]
    fn reports_no_flake_when_there_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();

        // A tempdir under /tmp has no flake above it.
        assert!(find_flake(&nested).is_none());
    }

    #[test]
    fn a_directory_named_flake_nix_does_not_count() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("flake.nix")).unwrap();
        assert!(find_flake(dir.path()).is_none());
    }

    #[tokio::test]
    async fn resolves_a_real_installable_to_a_derivation() {
        if !nix_available().await {
            eprintln!("skipping: nix not on PATH");
            return;
        }

        // Resolve a trivial expression rather than depending on the local
        // store's contents or on network access to nixpkgs.
        let dir = tempfile::tempdir().unwrap();
        let drv_file = dir.path().join("test.nix");
        std::fs::write(
            &drv_file,
            r#"(derivation {
                 name = "lmm-cli-test";
                 system = builtins.currentSystem;
                 builder = "/bin/sh";
                 args = [ "-c" "echo hi > $out" ];
               })"#,
        )
        .unwrap();

        let out = tokio::process::Command::new("nix")
            .args(["eval", "--impure", "--raw", "--file"])
            .arg(&drv_file)
            .arg("drvPath")
            .output()
            .await
            .unwrap();

        if !out.status.success() {
            eprintln!("skipping: nix eval failed");
            return;
        }

        let drv_path = StorePath::new(String::from_utf8(out.stdout).unwrap().trim()).unwrap();
        assert!(drv_path.is_derivation());

        // The parser from lmm-nix must handle what nix just wrote.
        let drv = read_derivation(&drv_path).await.unwrap();
        assert_eq!(drv.builder, "/bin/sh");
        assert!(drv.output("out").is_some());

        // And the store layer must agree the derivation exists.
        let closure = lmm_nix::store::closure(std::slice::from_ref(&drv_path), false)
            .await
            .unwrap();
        assert!(
            closure.contains(&drv_path),
            "closure should contain the derivation itself"
        );
    }

    #[tokio::test]
    async fn a_bad_installable_reports_nix_stderr() {
        if !nix_available().await {
            eprintln!("skipping: nix not on PATH");
            return;
        }

        let err = derivation_path_of("./definitely-not-a-flake#nothing")
            .await
            .unwrap_err()
            .to_string();

        // The user needs nix's own diagnosis, not a generic wrapper message.
        assert!(
            err.contains("definitely-not-a-flake"),
            "error should name the installable: {err}"
        );
    }
}
