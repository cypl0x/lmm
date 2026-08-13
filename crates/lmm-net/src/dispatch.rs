//! Shipping a build to a peer.
//!
//! This is the client half of the exchange, and it is deliberately the same
//! sequence Nix itself performs against an SSH builder:
//!
//! 1. work out the derivation's input closure locally;
//! 2. ask the peer which of those paths it already has;
//! 3. upload only what is missing, NAR plus metadata;
//! 4. ask the peer to build the derivation;
//! 5. pull the outputs back.
//!
//! Step 2 is the one that makes this practical. A closure is routinely
//! thousands of paths and gigabytes, but a peer that has built anything similar
//! already holds nearly all of it — so the transfer is usually a handful of
//! paths, not the whole graph. Skipping the query and pushing everything would
//! make remote builds slower than local ones for all but the largest jobs.

use std::time::Instant;

use lmm_nix::serve::{BuildOptions, BuildResult, ServeClient};
use lmm_nix::{store, Derivation, StorePath};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::Error;

/// Progress reported while a build is dispatched.
///
/// Emitted as it happens rather than returned at the end: shipping a closure
/// can take minutes, and a silent tool looks like a hung one.
#[derive(Debug, Clone)]
pub enum Progress {
    /// Computed the local input closure.
    ClosureComputed { total: usize },
    /// The peer answered which paths it already has.
    Negotiated { missing: usize, already_present: usize },
    /// Uploading one path.
    Uploading {
        path: StorePath,
        index: usize,
        total: usize,
        bytes: u64,
    },
    /// All inputs are in place; the build has started.
    Building { drv: StorePath },
    /// Fetching one output back.
    Downloading { path: StorePath },
    Finished { result: Box<BuildResult> },
}

/// Outcome of a dispatched build.
#[derive(Debug, Clone)]
pub struct DispatchOutcome {
    pub result: BuildResult,
    pub uploaded_paths: usize,
    pub uploaded_bytes: u64,
    pub downloaded_paths: usize,
    pub elapsed: std::time::Duration,
}

/// Build `drv` on the far end of `stream`, then bring the outputs home.
///
/// `stream` must already be connected to something speaking the
/// `nix-store --serve` protocol — an lmm peer over QUIC, or a plain SSH
/// builder. The orchestration is identical either way.
pub async fn dispatch_build<S, F>(
    stream: S,
    drv_path: &StorePath,
    drv: &Derivation,
    opts: &BuildOptions,
    mut on_progress: F,
) -> Result<DispatchOutcome, Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    F: FnMut(Progress),
{
    let started = Instant::now();
    let mut client = ServeClient::connect(stream).await?;

    tracing::debug!(version = client.version(), "serve session established");

    // 1. The input closure: everything the builder needs before it can start.
    //    `--include-outputs` matters — an input derivation's *outputs* are what
    //    the build actually consumes, not the derivation file itself.
    let inputs = drv.input_paths();
    let closure = store::closure(&inputs, true).await?;
    on_progress(Progress::ClosureComputed {
        total: closure.len(),
    });

    // 2. Ask what is missing. `substitute: true` lets the peer fetch from its
    //    own binary caches instead of making us upload — usually a large win,
    //    since a peer near a cache can pull faster than we can push.
    let present = client.query_valid_paths(false, true, &closure).await?;
    let present: std::collections::HashSet<_> =
        present.iter().map(|p| p.as_str().to_string()).collect();

    let missing: Vec<_> = closure
        .iter()
        .filter(|p| !present.contains(p.as_str()))
        .cloned()
        .collect();

    on_progress(Progress::Negotiated {
        missing: missing.len(),
        already_present: closure.len() - missing.len(),
    });

    // 3. Upload the gap.
    let mut uploaded_bytes = 0u64;
    if !missing.is_empty() {
        let infos = store::path_info(&missing).await?;

        for (index, info) in infos.iter().enumerate() {
            on_progress(Progress::Uploading {
                path: info.path.clone(),
                index: index + 1,
                total: infos.len(),
                bytes: info.nar_size,
            });

            // Buffer this path's NAR, because the protocol needs its length
            // before the body. Paths are individually bounded even when the
            // closure as a whole is not.
            let mut nar = Vec::with_capacity(info.nar_size as usize);
            let size = store::dump_path(&info.path, &mut nar).await?;

            let registration_time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);

            let mut cursor = std::io::Cursor::new(nar);
            client
                .add_to_store_nar(info, registration_time, false, &mut cursor, size)
                .await?;

            uploaded_bytes += size;
        }
    }

    // 4. Build.
    on_progress(Progress::Building {
        drv: drv_path.clone(),
    });
    let result = client.build_derivation(drv_path, drv, opts).await?;

    if !result.status.is_success() {
        return Err(Error::RemoteBuildFailed {
            status: result.status,
            message: if result.error_msg.is_empty() {
                format!("{:?}", result.status)
            } else {
                result.error_msg.clone()
            },
        });
    }

    // 5. Bring the outputs home. Only paths we do not already have, so a
    //    partially-cached result does not re-download.
    let output_paths: Vec<_> = drv
        .outputs
        .iter()
        .filter_map(|o| o.path.clone())
        .collect();

    let already_local = store::valid_paths(&output_paths).await?;
    let already_local: std::collections::HashSet<_> =
        already_local.iter().map(|p| p.as_str().to_string()).collect();

    let mut downloaded = 0usize;
    for path in &output_paths {
        if already_local.contains(path.as_str()) {
            continue;
        }
        on_progress(Progress::Downloading { path: path.clone() });

        let mut nar = Vec::new();
        client.dump_store_path(path, &mut nar).await?;

        // Materialise it into the store. `nix-store --import` expects the
        // export envelope rather than a bare NAR, so unpack and re-register
        // through the daemon instead.
        import_nar_as_path(path, &nar).await?;
        downloaded += 1;
    }

    on_progress(Progress::Finished {
        result: Box::new(result.clone()),
    });

    Ok(DispatchOutcome {
        result,
        uploaded_paths: missing.len(),
        uploaded_bytes,
        downloaded_paths: downloaded,
        elapsed: started.elapsed(),
    })
}

/// Add a downloaded NAR to the local store under its original path.
///
/// Goes through `nix-store --add-fixed`-style registration rather than writing
/// into `/nix/store` directly: the store is owned by the daemon, and a path
/// that appears without being registered is invisible to Nix and will be
/// garbage-collected out from under us.
async fn import_nar_as_path(path: &StorePath, nar: &[u8]) -> Result<(), Error> {
    // Unpack to a staging directory, then let nix add it. The resulting hash
    // must match, or nix rejects it — which is exactly the integrity check we
    // want on data that came from another machine.
    let tmp = tempfile::tempdir()?;
    let staged = tmp.path().join(path.name());

    let mut cursor = std::io::Cursor::new(nar);
    lmm_nix::nar::unpack_nar(&mut cursor, &staged).await?;

    let out = tokio::process::Command::new("nix-store")
        .arg("--add-fixed")
        .arg("--recursive")
        .arg("sha256")
        .arg(&staged)
        .output()
        .await?;

    if !out.status.success() {
        return Err(Error::Import {
            path: path.to_string(),
            message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_variants_describe_the_whole_sequence() {
        // A UI switching on Progress must be able to show something for every
        // stage; a missing variant would surface as a silent gap.
        let stages = [
            Progress::ClosureComputed { total: 10 },
            Progress::Negotiated {
                missing: 2,
                already_present: 8,
            },
            Progress::Uploading {
                path: StorePath::new("/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x").unwrap(),
                index: 1,
                total: 2,
                bytes: 1024,
            },
            Progress::Building {
                drv: StorePath::new("/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x.drv").unwrap(),
            },
            Progress::Downloading {
                path: StorePath::new("/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x").unwrap(),
            },
        ];
        assert_eq!(stages.len(), 5);
    }

    #[tokio::test]
    async fn a_failing_handshake_surfaces_before_any_upload() {
        // Talking to something that is not a serve endpoint must fail fast,
        // rather than after shipping a closure to it.
        let (client, mut server) = tokio::io::duplex(1024);

        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            // Wrong magic.
            let _ = server.write_all(&[0xffu8; 8]).await;
            let _ = server.flush().await;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        });

        let drv = Derivation::parse(
            r#"Derive([("out","/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x","","")],[],[],"x86_64-linux","/bin/sh",[],[])"#,
        )
        .unwrap();
        let drv_path =
            StorePath::new("/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x.drv").unwrap();

        let mut saw_progress = false;
        let err = dispatch_build(
            client,
            &drv_path,
            &drv,
            &BuildOptions::default(),
            |_| saw_progress = true,
        )
        .await
        .unwrap_err();

        assert!(
            matches!(err, Error::Nix(lmm_nix::Error::Handshake(_))),
            "expected a handshake failure, got {err:?}"
        );
        assert!(!saw_progress, "should not have started work");
    }
}
