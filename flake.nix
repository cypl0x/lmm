{
  description = "lmm — lend my machine: a decentralized P2P build network that extends Nix";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    systems.url = "github:nix-systems/default";

    flake-utils = {
      url = "github:numtide/flake-utils";
      inputs.systems.follows = "systems";
    };

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    crane.url = "github:ipetkov/crane";

    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      rust-overlay,
      crane,
      treefmt-nix,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };

        inherit (pkgs) lib;

        # ---------------------------------------------------------------------
        # Toolchain
        #
        # A single pinned toolchain drives dev shells, checks and packages so
        # that `nix build` and `cargo build` inside `nix develop` agree.
        # ---------------------------------------------------------------------
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [
            "rust-src"
            "rust-analyzer"
            "clippy"
            "rustfmt"
          ];
          targets = lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            "x86_64-unknown-linux-gnu"
            "aarch64-unknown-linux-gnu"
            "x86_64-pc-windows-gnu"
          ];
        };

        craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;

        # Keep NAR/derivation test fixtures in the build sandbox alongside the
        # usual Rust sources.
        src = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            (craneLib.fileset.commonCargoSources ./.)
            (lib.fileset.maybeMissing ./crates/lmm-nix/tests/fixtures)
            (lib.fileset.maybeMissing ./crates/lmm-tui/assets)
          ];
        };

        # ---------------------------------------------------------------------
        # Platform-specific build inputs
        # ---------------------------------------------------------------------
        linuxDeps = lib.optionals pkgs.stdenv.hostPlatform.isLinux (
          with pkgs;
          [
            # GPU capability probing (CUDA / ROCm / Vulkan detection at runtime)
            libdrm
            udev
            # gpui / wayland + x11
            vulkan-loader
            wayland
            libxkbcommon
            libx11
            libxcursor
            libxi
            libxrandr
            fontconfig
            freetype
            openssl
          ]
        );

        darwinDeps = lib.optionals pkgs.stdenv.hostPlatform.isDarwin (
          with pkgs;
          [
            libiconv
          ]
        );

        commonArgs = {
          inherit src;
          strictDeps = true;

          nativeBuildInputs = with pkgs; [
            pkg-config
            protobuf
          ];

          buildInputs = linuxDeps ++ darwinDeps;

          # Reproducibility: no vendored build clocks, no network.
          SOURCE_DATE_EPOCH = "0";
          PROTOC = "${pkgs.protobuf}/bin/protoc";
        };

        cargoArtifacts = craneLib.buildDepsOnly (commonArgs // { pname = "lmm-deps"; });

        # ---------------------------------------------------------------------
        # Packages
        # ---------------------------------------------------------------------
        lmm = craneLib.buildPackage (
          commonArgs
          // {
            inherit cargoArtifacts;
            pname = "lmm";
            # The GUI shell pulls gpui, which is heavy and platform-gated; it is
            # built as a separate output so `nix run` stays fast.
            cargoExtraArgs = "--locked --bin lmm --package lmm-cli";
            doCheck = false;

            nativeBuildInputs = commonArgs.nativeBuildInputs ++ [ pkgs.makeWrapper ];

            postInstall = ''
              wrapProgram $out/bin/lmm \
                --suffix PATH : ${lib.makeBinPath [ pkgs.nix ]}
            '';

            meta = {
              description = "Lend my machine — P2P distributed Nix builds";
              homepage = "https://github.com/wolfhard/lmm";
              license = lib.licenses.mit;
              mainProgram = "lmm";
              platforms = lib.platforms.unix ++ lib.platforms.windows;
            };
          }
        );

        treefmt = treefmt-nix.lib.evalModule pkgs {
          projectRootFile = "flake.nix";
          programs.nixfmt.enable = true;
          programs.rustfmt = {
            enable = true;
            package = rustToolchain;
          };
          programs.taplo.enable = true;
        };
      in
      {
        packages = {
          default = lmm;
          inherit lmm;
        };

        apps.default = flake-utils.lib.mkApp { drv = lmm; };

        checks = {
          inherit lmm;

          clippy = craneLib.cargoClippy (
            commonArgs
            // {
              inherit cargoArtifacts;
              pname = "lmm-clippy";
              cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            }
          );

          test = craneLib.cargoNextest (
            commonArgs
            // {
              inherit cargoArtifacts;
              pname = "lmm-test";
              partitions = 1;
              partitionType = "count";
            }
          );

          fmt = treefmt.config.build.check self;
        };

        formatter = treefmt.config.build.wrapper;

        devShells.default = craneLib.devShell {
          checks = self.checks.${system};

          packages =
            (with pkgs; [
              cargo-nextest
              cargo-watch
              cargo-deny
              nixfmt-rfc-style
              nix-output-monitor
              just
            ])
            ++ commonArgs.nativeBuildInputs
            ++ commonArgs.buildInputs;

          LD_LIBRARY_PATH = lib.makeLibraryPath linuxDeps;
          PROTOC = "${pkgs.protobuf}/bin/protoc";
          RUST_BACKTRACE = "1";
        };
      }
    );
}
