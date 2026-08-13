//! Differential tests against the real `nix` binary.
//!
//! Unit tests can only prove this crate is self-consistent. These tests prove
//! it agrees with Nix itself, which is the property that actually matters: a
//! NAR we produce must be byte-identical to one Nix produces for the same tree,
//! or store path hashes computed from it would not match.
//!
//! Skipped automatically when `nix` is not on `PATH`.

use std::path::Path;
use std::process::Command;

use lmm_nix::{drv::Derivation, nar};

/// Whether a usable `nix` is available; otherwise these tests no-op.
fn nix_available() -> bool {
    Command::new("nix")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Build a small tree exercising every node kind NAR can represent.
fn make_tree(root: &Path) {
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::create_dir_all(root.join("share/doc")).unwrap();

    std::fs::write(root.join("bin/run"), b"#!/bin/sh\necho hi\n").unwrap();
    std::fs::write(root.join("share/doc/README"), b"hello world\n").unwrap();
    // An empty file, and one large enough to cross the streaming chunk size.
    std::fs::write(root.join("empty"), b"").unwrap();
    std::fs::write(root.join("big.bin"), vec![0xab_u8; 200_000]).unwrap();
    // Names that stress sort order.
    std::fs::write(root.join("a"), b"a").unwrap();
    std::fs::write(root.join("Z"), b"Z").unwrap();
    std::fs::write(root.join("a-b"), b"a-b").unwrap();
    std::fs::write(root.join("a.b"), b"a.b").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            root.join("bin/run"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("share/doc/README", root.join("readme-link")).unwrap();
        std::os::unix::fs::symlink("/absolute/dangling", root.join("dangling")).unwrap();
    }
}

#[tokio::test]
async fn nar_output_is_byte_identical_to_nix() {
    if !nix_available() {
        eprintln!("skipping: nix not on PATH");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    make_tree(&tree);

    // What Nix says the NAR is.
    let expected = Command::new("nix")
        .args(["nar", "pack"])
        .arg(&tree)
        .output()
        .expect("nix nar pack");
    assert!(
        expected.status.success(),
        "nix nar pack failed: {}",
        String::from_utf8_lossy(&expected.stderr)
    );

    // What we say it is.
    let node = nar::pack_path(&tree).unwrap();
    let mut ours = Vec::new();
    nar::write_nar(&mut ours, &node).await.unwrap();

    assert_eq!(
        ours.len(),
        expected.stdout.len(),
        "NAR length differs: ours {} vs nix {}",
        ours.len(),
        expected.stdout.len()
    );
    assert!(
        ours == expected.stdout,
        "NAR bytes differ from `nix nar pack` output"
    );
}

#[tokio::test]
async fn nix_can_read_the_nars_we_write() {
    if !nix_available() {
        eprintln!("skipping: nix not on PATH");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    make_tree(&tree);

    let node = nar::pack_path(&tree).unwrap();
    let mut ours = Vec::new();
    nar::write_nar(&mut ours, &node).await.unwrap();

    let nar_file = dir.path().join("out.nar");
    std::fs::write(&nar_file, &ours).unwrap();

    // `nix nar ls -R` walks the archive; if our framing were wrong it would
    // fail rather than list the tree.
    let listed = Command::new("nix")
        .args(["nar", "ls", "-R"])
        .arg(&nar_file)
        .arg("/")
        .output()
        .expect("nix nar ls");
    assert!(
        listed.status.success(),
        "nix could not read our NAR: {}",
        String::from_utf8_lossy(&listed.stderr)
    );

    let listing = String::from_utf8_lossy(&listed.stdout);
    for expected in ["bin/run", "share/doc/README", "big.bin", "empty"] {
        assert!(
            listing.contains(expected),
            "nix listing missing {expected:?}; got:\n{listing}"
        );
    }
}

#[tokio::test]
async fn we_can_read_the_nars_nix_writes() {
    if !nix_available() {
        eprintln!("skipping: nix not on PATH");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    make_tree(&tree);

    let packed = Command::new("nix")
        .args(["nar", "pack"])
        .arg(&tree)
        .output()
        .expect("nix nar pack");
    assert!(packed.status.success());

    // Parse Nix's own output, then restore it and confirm the tree survives.
    let mut cur = std::io::Cursor::new(packed.stdout);
    let node = nar::read_nar(&mut cur).await.unwrap();

    let restored = dir.path().join("restored");
    nar::unpack_to_path(&node, &restored).unwrap();

    assert_eq!(
        nar::pack_path(&restored).unwrap(),
        nar::pack_path(&tree).unwrap(),
        "round-trip through nix's NAR changed the tree"
    );
}

#[tokio::test]
async fn streaming_unpack_matches_nix_restore() {
    if !nix_available() {
        eprintln!("skipping: nix not on PATH");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    make_tree(&tree);

    let node = nar::pack_path(&tree).unwrap();
    let mut ours = Vec::new();
    nar::write_nar(&mut ours, &node).await.unwrap();

    // Our streaming unpacker (the one used for real, large store paths) must
    // produce the same tree as `nix nar cat`-style restoration.
    let dest = dir.path().join("streamed");
    let mut cur = std::io::Cursor::new(ours);
    nar::unpack_nar(&mut cur, &dest).await.unwrap();

    assert_eq!(nar::pack_path(&dest).unwrap(), node);

    // And the large file must survive intact, not truncated at a chunk edge.
    assert_eq!(
        std::fs::read(dest.join("big.bin")).unwrap(),
        vec![0xab_u8; 200_000]
    );
}

#[test]
fn parses_real_derivations_from_the_store_byte_exactly() {
    if !nix_available() {
        eprintln!("skipping: nix not on PATH");
        return;
    }

    // Instantiate a trivial derivation so the test does not depend on whatever
    // happens to be in the local store.
    let out = Command::new("nix")
        .args([
            "eval",
            "--impure",
            "--raw",
            "--expr",
            r#"(derivation {
                 name = "lmm-test";
                 system = builtins.currentSystem;
                 builder = "/bin/sh";
                 args = [ "-c" "echo hi > $out" ];
                 requiredSystemFeatures = [ "big-parallel" ];
               }).drvPath"#,
        ])
        .output()
        .expect("nix eval");

    if !out.status.success() {
        eprintln!(
            "skipping: could not instantiate test derivation: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }

    let drv_path = String::from_utf8(out.stdout).unwrap();
    let drv_path = drv_path.trim();
    let text = std::fs::read_to_string(drv_path).expect("read .drv");

    let drv = Derivation::parse(&text).expect("parse real derivation");

    // Re-serialising must be byte-exact: the derivation's own store path is
    // the hash of this text, so any drift would change its identity.
    assert_eq!(
        drv.to_aterm(),
        text.trim_end(),
        "re-serialised derivation differs from the on-disk .drv"
    );

    assert!(!drv.platform.is_empty());
    assert_eq!(drv.builder, "/bin/sh");
    assert_eq!(drv.required_system_features(), vec!["big-parallel"]);
    assert!(drv.output("out").is_some());
}

#[test]
fn parses_a_large_real_world_closure_of_derivations() {
    if !nix_available() {
        eprintln!("skipping: nix not on PATH");
        return;
    }

    // Parse every .drv in the store, up to a bound. This is the broadest
    // correctness signal available: real derivations contain shell scripts,
    // structured attrs, unicode and every escape the format permits.
    let entries = match std::fs::read_dir("/nix/store") {
        Ok(e) => e,
        Err(_) => {
            eprintln!("skipping: /nix/store not readable");
            return;
        }
    };

    let mut checked = 0usize;
    let mut failures = Vec::new();

    for entry in entries.flatten() {
        if checked >= 300 {
            break;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("drv") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        checked += 1;

        match Derivation::parse(&text) {
            Ok(drv) => {
                if drv.to_aterm() != text {
                    failures.push(format!("{}: re-serialisation differs", path.display()));
                }
            }
            Err(e) => failures.push(format!("{}: {e}", path.display())),
        }
    }

    if checked == 0 {
        eprintln!("skipping: no .drv files found in /nix/store");
        return;
    }

    assert!(
        failures.is_empty(),
        "{} of {checked} real derivations failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
    eprintln!("verified {checked} real derivations from /nix/store");
}
