//! The local Nix store, accessed through the `nix` binaries.
//!
//! `lmm` deliberately shells out rather than linking `libnixstore` or opening
//! the SQLite database directly. Both alternatives would couple us to Nix's
//! internals across versions, and the database in particular is explicitly not
//! a public interface — reading it behind the daemon's back also sidesteps its
//! locking.
//!
//! The CLI, by contrast, is a supported surface with stable `--json` output.

use std::process::Stdio;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::Command;

use crate::Error;
use crate::serve::PathInfo;
use crate::store_path::StorePath;

/// Query metadata for store paths, as `nix path-info --json` reports it.
///
/// This is the metadata a NAR does not carry — references, signatures, the
/// deriver — and it must travel alongside the archive for the receiving store
/// to record the dependency graph correctly.
pub async fn path_info(paths: &[StorePath]) -> Result<Vec<PathInfo>, Error> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }

    let out = Command::new("nix")
        .args([
            "path-info",
            "--json",
            "--extra-experimental-features",
            "nix-command",
        ])
        .args(paths.iter().map(|p| p.as_str()))
        .output()
        .await?;

    if !out.status.success() {
        return Err(Error::Store(format!(
            "nix path-info failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }

    let json: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| Error::Store(format!("parsing nix path-info output: {e}")))?;

    // Nix 2.19+ keys the object by store path; older versions return an array
    // whose entries carry a `path` field. Handle both.
    let entries: Vec<(String, &serde_json::Value)> = match &json {
        serde_json::Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v)).collect(),
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|i| {
                i.get("path")
                    .and_then(|p| p.as_str())
                    .map(|p| (p.to_string(), i))
            })
            .collect(),
        _ => return Err(Error::Store("unexpected nix path-info shape".into())),
    };

    let mut out_infos = Vec::with_capacity(entries.len());
    for (path, value) in entries {
        // A path nix does not know about appears with a null body.
        if value.is_null() {
            continue;
        }

        let references = value
            .get("references")
            .and_then(|r| r.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .filter_map(|s| StorePath::new(s).ok())
                    .collect()
            })
            .unwrap_or_default();

        out_infos.push(PathInfo {
            path: StorePath::new(path)?,
            deriver: value
                .get("deriver")
                .and_then(|d| d.as_str())
                .and_then(|d| StorePath::new(d).ok()),
            nar_hash: value
                .get("narHash")
                .and_then(|h| h.as_str())
                .unwrap_or_default()
                .to_string(),
            references,
            nar_size: value.get("narSize").and_then(|s| s.as_u64()).unwrap_or(0),
            sigs: value
                .get("signatures")
                .and_then(|s| s.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            ca: value
                .get("ca")
                .and_then(|c| c.as_str())
                .filter(|c| !c.is_empty())
                .map(str::to_string),
        });
    }

    Ok(out_infos)
}

/// The transitive closure of `paths`.
pub async fn closure(paths: &[StorePath], include_outputs: bool) -> Result<Vec<StorePath>, Error> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }

    let mut cmd = Command::new("nix-store");
    cmd.arg("--query").arg("--requisites");
    if include_outputs {
        cmd.arg("--include-outputs");
    }
    cmd.args(paths.iter().map(|p| p.as_str()));

    let out = cmd.output().await?;
    if !out.status.success() {
        return Err(Error::Store(format!(
            "closure query failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }

    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(StorePath::new)
        .collect()
}

/// Which of `paths` are present and valid in the local store.
pub async fn valid_paths(paths: &[StorePath]) -> Result<Vec<StorePath>, Error> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }

    // `--check-validity --print-invalid` inverts the question, which is the
    // only way to ask it without the command failing on the first bad path.
    let out = Command::new("nix-store")
        .arg("--check-validity")
        .arg("--print-invalid")
        .args(paths.iter().map(|p| p.as_str()))
        .output()
        .await?;

    let invalid: std::collections::HashSet<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    Ok(paths
        .iter()
        .filter(|p| !invalid.contains(p.as_str()))
        .cloned()
        .collect())
}

/// Stream a store path's NAR into `sink`.
///
/// Uses `nix-store --dump`, which produces exactly the canonical NAR the rest
/// of this crate parses.
pub async fn dump_path<W>(path: &StorePath, sink: &mut W) -> Result<u64, Error>
where
    W: AsyncWrite + Unpin + Send,
{
    let mut child = Command::new("nix-store")
        .arg("--dump")
        .arg(path.as_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdout = child.stdout.take().expect("stdout was piped");
    let copied = tokio::io::copy(&mut stdout, sink).await?;

    let status = child.wait().await?;
    if !status.success() {
        return Err(Error::Store(format!("nix-store --dump {path} failed")));
    }
    Ok(copied)
}

/// Import a NAR stream produced by `nix-store --export` into the local store.
pub async fn import_from<R>(source: &mut R) -> Result<(), Error>
where
    R: AsyncRead + Unpin + Send,
{
    let mut child = Command::new("nix-store")
        .arg("--import")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()?;

    let mut stdin = child.stdin.take().expect("stdin was piped");
    tokio::io::copy(source, &mut stdin).await?;
    // Signal end of input, or nix-store waits forever.
    drop(stdin);

    let status = child.wait().await?;
    if !status.success() {
        return Err(Error::Store("nix-store --import failed".into()));
    }
    Ok(())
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

    /// Instantiate a trivial derivation and realise it, returning its output.
    ///
    /// Building something rather than picking an arbitrary existing store path
    /// keeps these tests independent of what happens to be installed.
    async fn build_fixture() -> Option<StorePath> {
        if !nix_available().await {
            return None;
        }

        let out = Command::new("nix-build")
            .args(["--no-out-link", "--expr"])
            .arg(
                r#"derivation {
                     name = "lmm-store-fixture";
                     system = builtins.currentSystem;
                     builder = "/bin/sh";
                     args = [ "-c" "mkdir -p $out/bin; echo hi > $out/bin/greet" ];
                   }"#,
            )
            .output()
            .await
            .ok()?;

        if !out.status.success() {
            eprintln!(
                "fixture build failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            return None;
        }

        StorePath::new(String::from_utf8(out.stdout).ok()?.trim()).ok()
    }

    #[tokio::test]
    async fn path_info_reports_real_metadata() {
        let Some(path) = build_fixture().await else {
            eprintln!("skipping: no nix");
            return;
        };

        let infos = path_info(std::slice::from_ref(&path)).await.unwrap();
        assert_eq!(infos.len(), 1);

        let info = &infos[0];
        assert_eq!(info.path, path);
        // A NAR hash and size are what the receiving store verifies against.
        assert!(
            info.nar_hash.starts_with("sha256"),
            "unexpected nar hash: {}",
            info.nar_hash
        );
        assert!(info.nar_size > 0);
        // Our fixture was built here, so nix knows its deriver.
        assert!(info.deriver.is_some());
    }

    #[tokio::test]
    async fn dump_produces_a_nar_we_can_parse() {
        let Some(path) = build_fixture().await else {
            eprintln!("skipping: no nix");
            return;
        };

        // The NAR nix dumps must be one our own codec understands — this is the
        // exact handoff that happens when shipping a path to a peer.
        let mut buf = Vec::new();
        let n = dump_path(&path, &mut buf).await.unwrap();
        assert_eq!(n as usize, buf.len());

        let mut cur = std::io::Cursor::new(&buf);
        let node = crate::nar::read_nar(&mut cur).await.unwrap();

        match node {
            crate::nar::Node::Directory { entries } => {
                assert!(entries.contains_key("bin"), "expected bin/ in fixture");
            }
            other => panic!("expected a directory, got {other:?}"),
        }

        // And the size must match what path-info advertised.
        let info = &path_info(&[path]).await.unwrap()[0];
        assert_eq!(info.nar_size, n, "narSize disagrees with the dumped bytes");
    }

    #[tokio::test]
    async fn valid_paths_distinguishes_present_from_absent() {
        let Some(real) = build_fixture().await else {
            eprintln!("skipping: no nix");
            return;
        };

        // A syntactically valid path that cannot exist.
        let fake = StorePath::new("/nix/store/00000000000000000000000000000000-nope").unwrap();

        let valid = valid_paths(&[real.clone(), fake.clone()]).await.unwrap();
        assert!(valid.contains(&real), "real path should be valid");
        assert!(!valid.contains(&fake), "fake path should not be valid");
    }

    #[tokio::test]
    async fn closure_includes_the_path_itself() {
        let Some(path) = build_fixture().await else {
            eprintln!("skipping: no nix");
            return;
        };

        let closure = closure(std::slice::from_ref(&path), false).await.unwrap();
        assert!(closure.contains(&path));
    }

    #[tokio::test]
    async fn empty_input_is_handled_without_invoking_nix() {
        // Guards against shelling out with no arguments, which would make nix
        // read stdin or error confusingly.
        assert!(path_info(&[]).await.unwrap().is_empty());
        assert!(closure(&[], false).await.unwrap().is_empty());
        assert!(valid_paths(&[]).await.unwrap().is_empty());
    }
}
